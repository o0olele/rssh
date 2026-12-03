use async_channel::TryRecvError;
use gpui_kit::{App, Keystroke, Window};
use rssh_acp::{AcpSessionState, ModelOption, SessionModelCatalog};
use rssh_config::{ConfigStore, ThemeChoice};

use super::{attach_terminal, press, run_in_test_process, with_window};
use crate::session_manager::PaneSession;

#[test]
fn agent_drawer_shortcut_is_consumed_with_terminal_focus() {
    run_in_test_process(
        concat!(
            module_path!(),
            "::agent_drawer_shortcut_is_consumed_with_terminal_focus"
        ),
        || {
            with_window(|app, window, cx| {
                let (session, receive_write) =
                    PaneSession::connected_for_test(&app.read(cx).settings);
                let terminal = attach_terminal(app, session, window, cx);
                for theme in [ThemeChoice::ObsidianSlate, ThemeChoice::PorcelainMist] {
                    if app.read(cx).settings.theme != theme {
                        app.update(cx, |app, cx| app.toggle_theme(cx));
                    }
                    assert!(terminal.read(cx).has_keyboard_focus(window));
                    assert!(!app.read(cx).agent.open);

                    press(window, cx, "ctrl-shift-a");
                    assert!(app.read(cx).agent.open);
                    assert_eq!(receive_write(), Err(TryRecvError::Empty));

                    terminal.update(cx, |view, cx| view.focus(window, cx));
                    assert!(terminal.read(cx).has_keyboard_focus(window));
                    press(window, cx, "ctrl-shift-a");
                    assert!(!app.read(cx).agent.open);
                    assert_eq!(receive_write(), Err(TryRecvError::Empty));
                    assert!(terminal.read(cx).has_keyboard_focus(window));

                    press(window, cx, "ctrl-a");
                    assert_eq!(receive_write().unwrap(), b"\x01");
                }
            });
        },
    );
}

fn run_switch_model_command(window: &mut Window, cx: &mut App) {
    press(window, cx, "ctrl-k");
    window.refresh();
    window.draw(cx).clear(cx);
    window.dispatch_keystroke(
        Keystroke {
            key: "s".into(),
            key_char: Some("Switch Agent Model".into()),
            modifiers: Default::default(),
        },
        cx,
    );
    press(window, cx, "enter");
}

fn model_catalog() -> SessionModelCatalog {
    SessionModelCatalog {
        config_id: "model".into(),
        current_value: "provider/fast".into(),
        options: vec![ModelOption {
            value: "provider/fast".into(),
            label: "Fast model".into(),
            group: Some("Test provider".into()),
            description: None,
        }],
    }
}

#[test]
fn palette_switch_model_opens_drawer_and_checks_model_availability() {
    run_in_test_process(
        concat!(
            module_path!(),
            "::palette_switch_model_opens_drawer_and_checks_model_availability"
        ),
        || {
            with_window(|app, window, cx| {
                run_switch_model_command(window, cx);
                assert!(app.read(cx).palette.is_none());
                assert!(app.read(cx).agent.open);
                assert!(!app.read(cx).agent_drawer_ui.agent_model_picker_open);
                assert!(app.read(cx).toast.is_some());

                app.update(cx, |app, cx| {
                    app.agent.state = AcpSessionState::Ready;
                    app.agent.model_catalog = Some(model_catalog());
                    app.open_agent_profile_picker(window, cx);
                });

                for theme in [ThemeChoice::ObsidianSlate, ThemeChoice::PorcelainMist] {
                    if app.read(cx).settings.theme != theme {
                        app.update(cx, |app, cx| app.toggle_theme(cx));
                    }
                    run_switch_model_command(window, cx);
                    assert!(app.read(cx).palette.is_none());
                    assert!(app.read(cx).agent_drawer_ui.agent_model_picker_open);
                    press(window, cx, "escape");
                    assert!(!app.read(cx).agent_drawer_ui.agent_model_picker_open);
                }

                app.update(cx, |app, cx| {
                    app.agent.state = AcpSessionState::Running;
                    app.toast = None;
                    cx.notify();
                });
                run_switch_model_command(window, cx);
                assert!(!app.read(cx).agent_drawer_ui.agent_model_picker_open);
                assert!(app.read(cx).toast.is_some());

                app.update(cx, |app, cx| {
                    let current = app.agent_profile().unwrap().id;
                    let other = app
                        .agent_profiles
                        .iter()
                        .find(|p| p.id != current)
                        .unwrap()
                        .id;
                    app.select_agent_profile(other, window, cx);
                    assert_eq!(app.agent_profile().unwrap().id, other);
                    assert!(app.agent.model_catalog.is_none());
                });
            });
        },
    );
}

#[test]
fn settings_saves_and_clears_the_profile_default_model() {
    run_in_test_process(
        concat!(
            module_path!(),
            "::settings_saves_and_clears_the_profile_default_model"
        ),
        || {
            with_window(|app, window, cx| {
                let directory = tempfile::tempdir().unwrap();
                let store = ConfigStore::with_dir(directory.path().to_path_buf());
                let id = app.read(cx).agent_profile().unwrap().id;
                let runtime_catalog = model_catalog();
                app.update(cx, |app, cx| {
                    app.store = Some(store.clone());
                    app.agent.profile_id = Some(id);
                    app.agent.state = AcpSessionState::Ready;
                    app.agent.model_catalog = Some(runtime_catalog.clone());
                    app.open_agent_settings(window, cx);
                });

                let model = r#"["provider","reasoning"]"#;
                let padded = format!("  {model}  ");
                for (input, saved) in [(padded.as_str(), Some(model)), ("   ", None)] {
                    let field = app.read(cx).agent_default_model_input_for_test().unwrap();
                    field.update(cx, |field, cx| field.set_value(input, window, cx));
                    app.update(cx, |app, cx| app.save_agent_profile_for_test(window, cx));

                    let profiles = store.load_agents().unwrap();
                    let profile = profiles.iter().find(|profile| profile.id == id).unwrap();
                    assert_eq!(profile.default_model.as_deref(), saved);
                    let field = app.read(cx).agent_default_model_input_for_test().unwrap();
                    assert_eq!(field.read(cx).value().as_str(), saved.unwrap_or_default());
                    assert_eq!(
                        app.read(cx).agent.model_catalog.as_ref(),
                        Some(&runtime_catalog)
                    );
                }
            });
        },
    );
}

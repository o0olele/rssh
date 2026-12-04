use gpui_kit::MouseButton;
use rssh_acp::{AcpSessionState, ModelOption, SessionModelCatalog};
use rssh_config::{AgentAdapterKind, AgentIsolationMode, AgentProfile, ThemeChoice};
use windows::Win32::UI::Accessibility::{UIA_ButtonControlTypeId, UIA_TabItemControlTypeId};

use super::{run_window, server};

#[test]
fn isolation_popup_switches_modes_and_moves_the_local_tools_warning() {
    const WARNING: &str = "This adapter can run built-in local tools outside RSSH approval.";
    const START_STRICT: &str = "Start Strict Remote";
    const UNLOCK_HYBRID: &str = "Unlock Hybrid";
    const BROWSE: &str = "Browse…";
    run_window(
        concat!(
            module_path!(),
            "::isolation_popup_switches_modes_and_moves_the_local_tools_warning"
        ),
        async |ui| {
            let server = server::Server::start(1);
            let pane = ui.start(server.profile("Agent isolation target"));
            ui.connected(pane).await;
            ui.update(|view, _, cx| {
                view.update(cx, |app, cx| {
                    let profile = AgentProfile::new("Test agent", AgentAdapterKind::Custom, "");
                    app.agent.profile_id = Some(profile.id);
                    app.agent_profiles.push(profile);
                    app.agent.open = true;
                    app.settings.agent_default_isolation_mode = AgentIsolationMode::StrictRemote;
                    cx.notify();
                });
            });

            let trigger = ui.control("Strict").await;
            let header_warning = ui.control(WARNING).await;
            ui.click_control(&trigger, MouseButton::Left);
            let strict = ui.control("Strict Remote").await;
            let hybrid = ui.control("Hybrid").await;
            assert_eq!(strict.kind, UIA_TabItemControlTypeId);
            assert_eq!(hybrid.kind, UIA_TabItemControlTypeId);
            let start = ui.control(START_STRICT).await;
            assert_eq!(start.kind, UIA_ButtonControlTypeId);
            assert!(start.enabled);
            ui.controls(
                "only the warning inside the Strict Remote card",
                |controls| {
                    let mut warnings = controls.iter().filter(|control| control.name == WARNING);
                    warnings.next().is_some_and(|warning| warning.y > strict.y)
                        && warnings.next().is_none()
                },
            )
            .await;
            ui.hidden(BROWSE).await;

            ui.click_control(&hybrid, MouseButton::Left);
            let unlock = ui.control(UNLOCK_HYBRID).await;
            assert_eq!(unlock.kind, UIA_ButtonControlTypeId);
            assert!(unlock.enabled);
            ui.control(BROWSE).await;
            ui.hidden(START_STRICT).await;
            ui.hidden(WARNING).await;
            ui.click_control(&unlock, MouseButton::Left);
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert_eq!(app.agent.isolation, AgentIsolationMode::StrictRemote);
                assert_eq!(
                    app.toast.as_ref().map(|toast| toast.message.as_str()),
                    Some("Enter an absolute local directory to unlock Hybrid")
                );
            });

            let strict = ui.control("Strict Remote").await;
            ui.click_control(&strict, MouseButton::Left);
            ui.control(START_STRICT).await;
            ui.hidden(UNLOCK_HYBRID).await;
            ui.hidden(BROWSE).await;
            let cancel = ui.control("Cancel").await;
            ui.click_control(&cancel, MouseButton::Left);
            ui.hidden(START_STRICT).await;
            let restored = ui.control(WARNING).await;
            assert_eq!(restored.y, header_warning.y);
        },
    );
}

#[test]
fn agent_drawer_popups_close_on_escape() {
    run_window(
        concat!(module_path!(), "::agent_drawer_popups_close_on_escape"),
        async |ui| {
            let server = server::Server::start(1);
            let pane = ui.start(server.profile("Agent drawer target"));
            ui.connected(pane).await;

            let profile = ui.update(|view, _, cx| {
                view.update(cx, |app, cx| {
                    app.agent.open = true;
                    app.agent.state = AcpSessionState::Ready;
                    app.agent.model_catalog = Some(SessionModelCatalog {
                        config_id: "model".into(),
                        current_value: "fast".into(),
                        options: vec![ModelOption {
                            value: "fast".into(),
                            label: "Fast model".into(),
                            group: Some("Test provider".into()),
                            description: None,
                        }],
                    });
                    app.settings.agent_default_isolation_mode = AgentIsolationMode::Hybrid;
                    cx.notify();
                    app.agent_profile().unwrap().name.clone()
                })
            });
            let profile_option = format!("{profile} (selected)");

            for (width, theme) in [
                (360., ThemeChoice::ObsidianSlate),
                (280., ThemeChoice::PorcelainMist),
            ] {
                ui.update(|view, _, cx| {
                    view.update(cx, |app, cx| {
                        app.settings.agent_drawer_width = width;
                        if app.settings.theme != theme {
                            app.toggle_theme(cx);
                        }
                        cx.notify();
                    })
                });
                let selection = ui.control("Attach terminal selection").await;
                let viewport = ui.control("Attach visible viewport").await;
                let recent = ui.control("Attach recent 100 lines").await;
                let send = ui.control("Send").await;
                assert!(selection.x < viewport.x && viewport.x < recent.x && recent.x < send.x);
                for control in [viewport, recent, send] {
                    assert!(
                        (selection.y - control.y).abs() <= 1.,
                        "{control:?} shares the composer row"
                    );
                }
                for (trigger, option) in [
                    (profile.as_str(), profile_option.as_str()),
                    ("Fast model", "Fast model (selected)"),
                    ("Strict", "Unlock Hybrid"),
                ] {
                    let control = ui.control(trigger).await;
                    assert!(control.enabled, "{trigger} popup trigger is enabled");
                    ui.click_control(&control, MouseButton::Left);
                    ui.control(option).await;

                    ui.key("escape");
                    ui.hidden(option).await;
                    ui.update(|view, _, cx| {
                        assert!(view.read(cx).agent.open);
                        assert_eq!(view.read(cx).agent.state, AcpSessionState::Ready);
                    });
                }
            }
        },
    );
}

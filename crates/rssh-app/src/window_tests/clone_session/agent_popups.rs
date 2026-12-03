use gpui_kit::MouseButton;
use rssh_acp::{AcpSessionState, ModelOption, SessionModelCatalog};
use rssh_config::{AgentIsolationMode, ThemeChoice};

use super::{run_window, server};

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

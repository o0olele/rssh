use rssh_acp::{AcpSessionState, ApprovalRequest, ApprovalScope, SessionBinding, TargetBinding};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, UIA_ButtonControlTypeId,
};

use super::{MouseButton, PaneSession, ThemeChoice, attach_terminal, run_window, server};
use crate::agent_session::{AgentEntry, ApprovalStatus};

#[test]
fn background_upload_keeps_terminal_interrupt_local_and_links_to_source() {
    use rssh_zmodem::{TransferDirection, TransferId, TransferProgress, TransferStatus};
    run_window(
        concat!(
            module_path!(),
            "::background_upload_keeps_terminal_interrupt_local_and_links_to_source"
        ),
        async |ui| {
            let (sender, cancelled, receive) = ui.update(|view, window, cx| {
                let (mut upload, _) = PaneSession::connected_for_test(&view.read(cx).settings);
                let cancelled = upload.begin_transfer_for_test();
                upload.transfer = Some(TransferProgress {
                    id: TransferId::new(),
                    direction: TransferDirection::Upload,
                    file_name: "release.tar.gz".into(),
                    file_index: 1,
                    total_files: Some(1),
                    bytes_transferred: 40,
                    file_total_bytes: Some(100),
                    throughput_bps: 1.,
                    eta_secs: Some(60),
                    status: TransferStatus::InProgress,
                    saved_paths: vec![],
                });
                attach_terminal(view, upload, window, cx);
                let sender = view.read(cx).active_pane().unwrap();
                let (other, receive) = PaneSession::connected_for_test(&view.read(cx).settings);
                attach_terminal(view, other, window, cx);
                (sender, cancelled, receive)
            });
            ui.key("ctrl-c");
            assert_eq!(receive().unwrap(), b"\x03");
            ui.key("escape");
            assert_eq!(receive().unwrap(), b"\x1b");
            assert!(!cancelled.is_cancelled());
            ui.key("ctrl-shift-a");
            ui.hidden("Transfer in Test session · 1").await;
            let footer = ui.control("Show transfer in Test session · 1").await;
            ui.click_control(&footer, MouseButton::Left);
            assert_eq!(ui.active(), sender);
            let hud = ui.control("Transfer in Test session · 1").await;
            let composer = ui.control("Attach terminal selection").await;
            assert!(hud.x < composer.x);
            ui.key("ctrl-c");
            assert!(cancelled.is_cancelled());
        },
    );
}

#[test]
fn palette_scrolls_past_nine_results_and_resets_after_filtering() {
    use gpui_kit::{PlatformInput, ScrollDelta, ScrollEvent, point, px};
    run_window(
        concat!(
            module_path!(),
            "::palette_scrolls_past_nine_results_and_resets_after_filtering"
        ),
        async |ui| {
            let mut hosts = Vec::new();
            for n in 0..12 {
                hosts.push(ui.fixture(rssh_config::SessionProfile::new(
                    format!("Cluster-{n:02}"),
                    "example",
                    "ops",
                )));
            }
            ui.key("ctrl-k");
            let first = ui.control("Switch to Cluster-00").await;
            let position = ui.position(&first);
            ui.update(|_, window, cx| {
                window.dispatch_event(
                    PlatformInput::Scroll(ScrollEvent {
                        position,
                        delta: ScrollDelta::Pixels(point(px(0.), px(-160.))),
                        ..Default::default()
                    }),
                    cx,
                );
            });
            ui.control("Switch to Cluster-11").await;
            ui.hidden("Switch to Cluster-00").await;
            ui.key("escape");
            ui.key("ctrl-k");
            for _ in 0..10 {
                ui.key("down");
            }
            ui.control("Switch to Cluster-10").await;
            ui.key("enter");
            assert_eq!(ui.active(), hosts[10]);
            ui.key("ctrl-k");
            ui.key("up");
            ui.control("Manage Agents").await;
            ui.type_text("cluster-02");
            ui.control("Switch to Cluster-02").await;
            ui.key("enter");
            assert_eq!(ui.active(), hosts[2]);
        },
    );
}

#[test]
fn agent_target_and_palette_return_to_bound_split() {
    run_window(
        concat!(
            module_path!(),
            "::agent_target_and_palette_return_to_bound_split"
        ),
        async |ui| {
            let server = server::Server::start(4);
            let original = ui.start(server.profile("API"));
            ui.connected(original).await;
            ui.update(|view, _, cx| {
                view.update(cx, |app, cx| {
                    let target = app.active_agent_target().unwrap();
                    let terminal = app.panes[&original].session.terminal.lock().clone();
                    app.agent.bind_for_test(target, terminal);
                    cx.notify();
                })
            });
            ui.key("ctrl-shift-d");
            let split = ui.active();
            ui.connected(split).await;
            ui.control("API · 2").await;
            let jump = ui.control("Go to pane").await;
            ui.click_control(&jump, MouseButton::Left);
            assert_eq!(ui.active(), original);
            ui.hidden("Go to pane").await;
            ui.key("ctrl-k");
            ui.control("Switch to API · 1").await;
            ui.control("Switch to API · 2").await;
            ui.key("down");
            ui.key("enter");
            assert_eq!(ui.active(), split);
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert_eq!(app.agent.target().unwrap().pane_id, original.0);
                assert_eq!(app.agent.state, AcpSessionState::Ready);
            });
            ui.key("ctrl-w");
            ui.hidden("Go to pane").await;
            ui.control("API").await;
        },
    );
}

#[test]
fn adaptive_rail_restores_preferences_and_preserves_terminal_space() {
    use gpui_kit::{px, size};
    run_window(
        concat!(
            module_path!(),
            "::adaptive_rail_restores_preferences_and_preserves_terminal_space"
        ),
        async |ui| {
            let terminal = ui.update(|view, window, cx| {
                let (session, _) = PaneSession::connected_for_test(&view.read(cx).settings);
                let engine = session.terminal.clone();
                attach_terminal(view, session, window, cx);
                engine
            });
            ui.control("Search sessions").await;
            ui.key("ctrl-shift-a");
            ui.hidden("Search sessions").await;
            let wide = terminal.lock().grid_size().0;
            assert!(wide >= 80);
            ui.key("ctrl-b");
            ui.control("Search sessions").await;
            assert_eq!(terminal.lock().grid_size().0, wide);
            ui.key("escape");
            ui.hidden("Search sessions").await;
            ui.update(|view, window, cx| {
                view.read(cx)
                    .agent_drawer_ui
                    .timeline_focus
                    .clone()
                    .focus(window, cx);
            });
            ui.key("ctrl-b");
            ui.key("escape");
            ui.update(|view, window, cx| {
                assert!(
                    view.read(cx)
                        .agent_drawer_ui
                        .timeline_focus
                        .is_focused(window)
                );
            });
            ui.update(|_, window, _| window.resize(size(px(1520.), px(720.))));
            ui.control("Search sessions").await;
            ui.update(|_, window, _| window.resize(size(px(650.), px(420.))));
            ui.hidden("Search sessions").await;
            assert!(terminal.lock().grid_size().0 > 30);
            ui.update(|_, window, _| window.resize(size(px(1100.), px(720.))));
            ui.key("ctrl-shift-a");
            ui.control("Search sessions").await;
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert!(app.settings.sidebar_visible);
                assert_eq!(app.settings.sidebar_width, 248.);
                assert_eq!(app.settings.agent_drawer_width, 360.);
            });
        },
    );
}

#[test]
fn rail_drag_finishes_before_switching_to_float() {
    use gpui_kit::{MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput, point, px, size};
    run_window(
        concat!(
            module_path!(),
            "::rail_drag_finishes_before_switching_to_float"
        ),
        async |ui| {
            // Place the threshold 32 px from the initial rail width, independent
            // of the actual font chosen by Windows.
            ui.update(|view, window, cx| {
                let settings = view.read(cx).settings.clone();
                let required = rssh_terminal::TerminalElement::width_for_columns(
                    80,
                    &settings.terminal_font_family,
                    px(settings.terminal_font_size),
                    settings.terminal_ligatures,
                    window,
                    cx,
                );
                window.resize(size(required + px(280.), px(720.)));
            });
            ui.control("Search sessions").await;
            ui.update(|_, window, cx| {
                let start = point(px(246.), px(180.));
                let end = point(px(310.), start.y);
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position: start,
                        ..Default::default()
                    }),
                    cx,
                );
                window.dispatch_event(
                    PlatformInput::MouseDown(MouseDownEvent {
                        position: start,
                        button: MouseButton::Left,
                        click_count: 1,
                        ..Default::default()
                    }),
                    cx,
                );
                for dx in [8., 48., 64.] {
                    window.dispatch_event(
                        PlatformInput::MouseMove(MouseMoveEvent {
                            position: point(start.x + px(dx), start.y),
                            pressed_button: Some(MouseButton::Left),
                            ..Default::default()
                        }),
                        cx,
                    );
                    window.draw(cx).clear(cx);
                }
                window.dispatch_event(
                    PlatformInput::MouseUp(MouseUpEvent {
                        position: end,
                        button: MouseButton::Left,
                        click_count: 1,
                        ..Default::default()
                    }),
                    cx,
                );
            });
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert!(app.shell.rail_drag_start.is_none());
                assert!((app.settings.sidebar_width - 312.).abs() < 1.);
            });
            ui.hidden("Search sessions").await;
            ui.key("ctrl-b");
            ui.control("Search sessions").await;
        },
    );
}

#[test]
fn tab_context_menu_escape_preserves_agent_search_and_transfer() {
    run_window(
        concat!(
            module_path!(),
            "::tab_context_menu_escape_preserves_agent_search_and_transfer"
        ),
        async |ui| {
            let (terminal, transfer) = ui.update(|view, window, cx| {
                let (session, _) = PaneSession::connected_for_test(&view.read(cx).settings);
                let transfer = session.begin_transfer_for_test();
                (attach_terminal(view, session, window, cx), transfer)
            });
            ui.key("ctrl-shift-a");
            ui.key("ctrl-f");
            ui.update(|view, _, cx| {
                view.update(cx, |app, cx| {
                    app.agent.state = AcpSessionState::Starting;
                    assert!(app.agent.open);
                    cx.notify();
                });
            });
            for theme in [ThemeChoice::ObsidianSlate, ThemeChoice::PorcelainMist] {
                ui.update(|view, _, cx| {
                    view.update(cx, |app, cx| {
                        if app.settings.theme != theme {
                            app.toggle_theme(cx);
                        }
                    });
                });
                ui.tab_menu("Test session").await;
                ui.key("escape");
                ui.hidden("Clone Session").await;
                ui.update(|view, window, cx| {
                    assert_eq!(view.read(cx).agent.state, AcpSessionState::Starting);
                    assert!(!terminal.read(cx).has_keyboard_focus(window));
                });
                assert!(!transfer.is_cancelled());
            }

            ui.key("escape");
            ui.update(|view, window, cx| {
                assert_eq!(view.read(cx).agent.state, AcpSessionState::Starting);
                assert!(terminal.read(cx).has_keyboard_focus(window));
                view.read(cx)
                    .agent_drawer_ui
                    .timeline_focus
                    .clone()
                    .focus(window, cx);
            });
            ui.key("escape");
            ui.update(|view, window, cx| {
                assert_eq!(view.read(cx).agent.state, AcpSessionState::Closed);
                terminal.update(cx, |pane, cx| pane.focus(window, cx));
            });
            assert!(!transfer.is_cancelled());
            ui.key("escape");
            assert!(transfer.is_cancelled());

            ui.tab_menu("Test session").await;
            ui.key("down");
            ui.key("enter");
            ui.hidden("Clone Session").await;
            ui.update(|view, _, cx| assert!(view.read(cx).tabs.is_empty()));
        },
    );
}

#[test]
fn titlebar_agent_button_toggles_and_prioritizes_pending_approvals() {
    const BUTTON: &str = "Toggle Agent Drawer";
    const RUNNING: &str = "Agent running";
    run_window(
        concat!(
            module_path!(),
            "::titlebar_agent_button_toggles_and_prioritizes_pending_approvals"
        ),
        async |ui| {
            let button = ui.control(BUTTON).await;
            assert_eq!(button.kind, UIA_ButtonControlTypeId);
            assert_eq!(button.expanded, Some(ExpandCollapseState_Collapsed));
            ui.hidden(RUNNING).await;
            ui.click_control(&button, MouseButton::Left);
            ui.update(|view, _, cx| assert!(view.read(cx).agent.open));
            let button = ui.control(BUTTON).await;
            assert_eq!(button.expanded, Some(ExpandCollapseState_Expanded));
            ui.click_control(&button, MouseButton::Left);
            ui.update(|view, _, cx| assert!(!view.read(cx).agent.open));

            for state in [AcpSessionState::Starting, AcpSessionState::Running] {
                ui.update(|view, _, cx| {
                    view.update(cx, |app, cx| {
                        app.agent.state = state;
                        cx.notify();
                    });
                });
                ui.control(RUNNING).await;
            }

            ui.update(|view, _, cx| {
                view.update(cx, |app, cx| {
                    let binding = SessionBinding {
                        target: TargetBinding {
                            pane_id: 1,
                            generation: 1,
                            ssh_session_id: "terminal".into(),
                            host_label: "localhost".into(),
                            host: "localhost".into(),
                            port: 22,
                            username: "user".into(),
                        },
                        agent_session_id: "agent".into(),
                    };
                    for request_id in 1..=3 {
                        app.agent.entries.push(AgentEntry::Approval {
                            request: ApprovalRequest {
                                request_id,
                                binding: binding.clone(),
                                scope: ApprovalScope::Local,
                                tool_name: "test".into(),
                                description: "Fixture approval".into(),
                            },
                            status: if request_id == 3 {
                                ApprovalStatus::Expired
                            } else {
                                ApprovalStatus::Pending
                            },
                        });
                    }
                    cx.notify();
                });
            });
            ui.control("2 pending approvals").await;
            ui.hidden(RUNNING).await;
            assert_eq!(
                ui.control(BUTTON).await.expanded,
                Some(ExpandCollapseState_Collapsed)
            );
        },
    );
}

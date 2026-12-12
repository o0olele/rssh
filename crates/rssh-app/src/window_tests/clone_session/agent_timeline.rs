use async_channel::TryRecvError;
use gpui_kit::{
    App, ClipboardItem, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PlatformInput, base::TextSelection, point, px,
};
use rssh_acp::{SessionBinding, TargetBinding};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded,
};

use super::{TestWindow, attach_terminal, run_window, server};
use crate::{
    agent_session::{AgentEntry, AgentSession, StageStatus},
    session_manager::{PaneSession, SessionEvent},
    window_tests::clipboard_station,
};

#[test]
fn agent_diagnostics_stay_hidden_until_activity_or_disconnect() {
    run_window(
        concat!(
            module_path!(),
            "::agent_diagnostics_stay_hidden_until_activity_or_disconnect"
        ),
        async |ui| {
            let server = server::Server::start(1);
            ui.update(|view, window, cx| {
                view.update(cx, |app, cx| app.toggle_agent_drawer(window, cx))
            });
            let pane = ui.start(server.profile("Agent diagnostics"));
            ui.connected(pane).await;
            ui.hidden("Diagnostics").await;

            let activities: [fn(&mut AgentSession); 3] = [
                |agent| {
                    agent
                        .entries
                        .push(AgentEntry::Message("Agent activity".into()));
                },
                |agent| agent.stderr.push_str("Mock stderr"),
                |agent| agent.errors.push("Mock error".into()),
            ];
            for inject in activities {
                ui.update(|view, _, cx| {
                    view.update(cx, |app, cx| {
                        inject(&mut app.agent);
                        cx.notify();
                    })
                });
                let button = ui.control("Diagnostics").await;
                assert_eq!(button.expanded, Some(ExpandCollapseState_Collapsed));
                ui.update(|view, _, cx| {
                    view.update(cx, |app, cx| {
                        app.agent.entries.clear();
                        app.agent.stderr.clear();
                        app.agent.errors.clear();
                        cx.notify();
                    })
                });
                ui.hidden("Diagnostics").await;
            }

            ui.update(|view, window, cx| {
                view.update(cx, |app, cx| {
                    let generation = app.panes[&pane].generation;
                    app.session_event(
                        pane,
                        generation,
                        SessionEvent::Disconnected("Fixture transport closed".into()),
                        window,
                        cx,
                    );
                })
            });
            let button = ui.control("Diagnostics").await;
            assert_eq!(button.expanded, Some(ExpandCollapseState_Collapsed));
            ui.hidden("Copy transport diagnostics").await;
            ui.click_control(&button, MouseButton::Left);
            assert_eq!(
                ui.control("Diagnostics").await.expanded,
                Some(ExpandCollapseState_Expanded)
            );
            ui.control("Copy transport diagnostics").await;
        },
    );
}

#[test]
fn agent_timeline_copies_text_without_sending_input_or_cancelling_transfer() {
    const MESSAGE: &str = "Check the status";
    const COMMAND: &str = "printf 'ready'";
    const MARKER: &str = "Timeline clipboard marker";

    run_window(
        concat!(
            module_path!(),
            "::agent_timeline_copies_text_without_sending_input_or_cancelling_transfer"
        ),
        async |ui| {
            let (terminal, receive_write) = ui.update(|view, window, cx| {
                let (session, receive_write) =
                    PaneSession::connected_for_test(&view.read(cx).settings);
                let terminal = attach_terminal(view, session, window, cx);
                view.update(cx, |app, cx| {
                    let pane = app.active_pane().unwrap();
                    app.agent.entries.extend([
                        AgentEntry::User {
                            text: MESSAGE.into(),
                            contexts: Vec::new(),
                        },
                        AgentEntry::Staged {
                            command: COMMAND.into(),
                            reason: None,
                            binding: SessionBinding {
                                target: TargetBinding {
                                    pane_id: pane.0,
                                    generation: app.panes[&pane].generation,
                                    ssh_session_id: "terminal".into(),
                                    host_label: "localhost".into(),
                                    host: "localhost".into(),
                                    port: 22,
                                    username: "user".into(),
                                },
                                agent_session_id: "agent".into(),
                            },
                            status: StageStatus::Pending,
                        },
                    ]);
                    app.toggle_agent_drawer(window, cx);
                });
                (terminal, receive_write)
            });
            let message_copy = ui.control("Copy message").await;
            let command_copy = ui.control("Copy command").await;

            clipboard_station::with_clipboard(|| {
                for (button, expected) in [(&message_copy, MESSAGE), (&command_copy, COMMAND)] {
                    ui.click_control(button, MouseButton::Left);
                    ui.update(|_, _, cx| assert_clipboard(cx, expected));
                }

                drag_message(&ui);
                ui.update(|view, window, cx| {
                    assert!(
                        view.read(cx)
                            .agent_drawer_ui
                            .timeline_focus
                            .is_focused(window)
                    );
                    assert!(!terminal.read(cx).has_keyboard_focus(window));
                    assert_eq!(TextSelection::selected_text(window, cx), MESSAGE);
                });
                let assert_copy = |key| {
                    ui.update(|_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(MARKER.into()))
                    });
                    ui.key(key);
                    ui.update(|_, _, cx| assert_clipboard(cx, MESSAGE));
                    assert_eq!(receive_write(), Err(TryRecvError::Empty), "{key}");
                };
                assert_copy("ctrl-c");
                assert_copy("ctrl-shift-c");

                let transfer = ui.update(|view, _, cx| {
                    let app = view.read(cx);
                    app.panes[&app.active_pane().unwrap()]
                        .session
                        .begin_transfer_for_test()
                });
                for key in ["ctrl-c", "ctrl-shift-c"] {
                    assert_copy(key);
                    assert!(!transfer.is_cancelled(), "{key}");
                }

                ui.update(|_, window, cx| {
                    terminal.update(cx, |terminal, cx| terminal.focus(window, cx))
                });
                ui.key("ctrl-c");
                assert!(transfer.is_cancelled());
            });
        },
    );
}

fn assert_clipboard(cx: &App, expected: &str) {
    let actual = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(actual.as_deref(), Some(expected));
}

fn drag_message(ui: &TestWindow) {
    ui.update(|view, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
        let message = view
            .read(cx)
            .agent_drawer_ui
            .timeline_entry_bounds_for_test(0);
        let y = message.center().y;
        let modifiers = Modifiers::default();
        // Locate the text from the rendered card so the drag starts at the first character.
        let start = (0..40)
            .map(|offset| point(message.left() + px(offset as f32), y))
            .find(|&position| {
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: None,
                        modifiers,
                    }),
                    cx,
                );
                TextSelection::is_selectable_at(position, window, cx)
            })
            .expect("Agent message body accepts text selection");
        let end = point(message.center().x, y);
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: start,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseMove(MouseMoveEvent {
                position: end,
                pressed_button: Some(MouseButton::Left),
                modifiers,
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position: end,
                modifiers,
                click_count: 1,
            }),
            cx,
        );
        window.draw(cx).clear(cx);
    });
}

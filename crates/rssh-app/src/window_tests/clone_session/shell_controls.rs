use rssh_acp::{AcpSessionState, ApprovalRequest, ApprovalScope, SessionBinding, TargetBinding};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, UIA_ButtonControlTypeId,
};

use super::{MouseButton, PaneSession, ThemeChoice, attach_terminal, run_window};
use crate::agent_session::{AgentEntry, ApprovalStatus};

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
            ui.update(|view, _, cx| {
                assert_eq!(view.read(cx).agent.state, AcpSessionState::Closed);
            });
            ui.key("escape");
            ui.update(|_, window, cx| {
                assert!(terminal.read(cx).has_keyboard_focus(window));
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

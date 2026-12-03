use gpui_kit::{App, ClipboardItem, Focusable as _, Window};
use rssh_ssh::{KeyboardInteractiveChallenge, KeyboardInteractivePrompt};
use tokio::sync::oneshot;

use super::{attach_terminal, press, with_clipboard_window};
use crate::{dialogs::Modal, session_manager::PaneSession};

const CLIPBOARD_MARKER: &str = "RSSH clipboard test marker";

fn write_clipboard(cx: &App, text: &str) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
}

fn assert_clipboard(cx: &App, expected: &str, field: &str) {
    let actual = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(actual.as_deref(), Some(expected), "{field}");
}

fn check_edit_shortcuts(window: &mut Window, cx: &mut App, field: &str, text: &str) {
    write_clipboard(cx, text);
    press(window, cx, "ctrl-a");
    press(window, cx, "ctrl-v");

    write_clipboard(cx, CLIPBOARD_MARKER);
    press(window, cx, "ctrl-a");
    press(window, cx, "ctrl-c");
    assert_clipboard(cx, text, field);

    write_clipboard(cx, CLIPBOARD_MARKER);
    press(window, cx, "ctrl-x");
    assert_clipboard(cx, text, field);

    write_clipboard(cx, CLIPBOARD_MARKER);
    press(window, cx, "ctrl-a");
    press(window, cx, "ctrl-c");
    assert_clipboard(cx, CLIPBOARD_MARKER, field);
}

#[test]
fn quick_connect_and_session_editor_use_windows_clipboard_shortcuts() {
    with_clipboard_window(
        concat!(
            module_path!(),
            "::quick_connect_and_session_editor_use_windows_clipboard_shortcuts"
        ),
        |app, window, cx| {
            let quick_focus = app.read(cx).shell.quick.read(cx).focus_handle(cx);
            assert!(quick_focus.is_focused(window));
            check_edit_shortcuts(window, cx, "Launchpad Quick Connect", "user@主机");

            app.update(cx, |app, cx| app.edit_session(None, window, cx));
            assert!(matches!(app.read(cx).modal, Some(Modal::Edit(_))));
            check_edit_shortcuts(window, cx, "session editor name", "测试 session");
        },
    );
}

#[test]
fn search_sessions_and_quick_connect_dialog_keep_clipboard_shortcuts_during_transfer() {
    with_clipboard_window(
        concat!(
            module_path!(),
            "::search_sessions_and_quick_connect_dialog_keep_clipboard_shortcuts_during_transfer"
        ),
        |app, window, cx| {
            let (session, _) = PaneSession::connected_for_test(&app.read(cx).settings);
            let transfer = session.begin_transfer_for_test();
            attach_terminal(app, session, window, cx);

            let rail_focus = app.read(cx).shell.rail_search_focus(cx);
            rail_focus.focus(window, cx);
            assert!(rail_focus.is_focused(window));
            check_edit_shortcuts(window, cx, "Search sessions", "主机 search");
            assert!(!transfer.is_cancelled());

            press(window, cx, "ctrl-shift-t");
            assert!(matches!(app.read(cx).modal, Some(Modal::Quick(_))));
            check_edit_shortcuts(window, cx, "Quick Connect dialog", "user@另一台主机");
            assert!(!transfer.is_cancelled());

            press(window, cx, "escape");
            press(window, cx, "ctrl-c");
            assert!(transfer.is_cancelled());
        },
    );
}

#[test]
fn keyboard_interactive_dialog_pastes_otp_and_copies_echoed_fields() {
    with_clipboard_window(
        concat!(
            module_path!(),
            "::keyboard_interactive_dialog_pastes_otp_and_copies_echoed_fields"
        ),
        |app, window, cx| {
            let (session, _) = PaneSession::connected_for_test(&app.read(cx).settings);
            attach_terminal(app, session, window, cx);

            let (responder, mut response) = oneshot::channel();
            app.update(cx, |app, cx| {
                let pane = app.active_pane().expect("keyboard-interactive session");
                app.prompt_keyboard(
                    pane,
                    app.panes[&pane].generation,
                    KeyboardInteractiveChallenge {
                        name: "Two-factor authentication".into(),
                        instructions: String::new(),
                        prompts: vec![
                            KeyboardInteractivePrompt {
                                prompt: "Verification code".into(),
                                echo: false,
                            },
                            KeyboardInteractivePrompt {
                                prompt: "Account".into(),
                                echo: true,
                            },
                        ],
                        responder,
                    },
                    window,
                    cx,
                );
            });

            let otp = "180294";
            write_clipboard(cx, otp);
            press(window, cx, "ctrl-v");
            write_clipboard(cx, CLIPBOARD_MARKER);
            press(window, cx, "ctrl-a");
            press(window, cx, "ctrl-c");
            press(window, cx, "ctrl-x");
            assert_clipboard(cx, CLIPBOARD_MARKER, "masked OTP");

            let Some(Modal::Keyboard { fields, .. }) = &app.read(cx).modal else {
                panic!("keyboard-interactive dialog is open");
            };
            let echoed_focus = fields[1].read(cx).focus_handle(cx);
            echoed_focus.focus(window, cx);
            check_edit_shortcuts(window, cx, "echoed keyboard-interactive field", "账户 test");

            press(window, cx, "enter");
            assert_eq!(response.try_recv().unwrap(), [otp, ""]);
        },
    );
}

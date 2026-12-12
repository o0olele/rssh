use async_channel::TryRecvError;
use gpui_kit::{
    App, AppContext as _, Bounds, ClipboardItem, Focusable as _, KeyDownEvent, Keystroke,
    Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput,
    Point, QuitMode, Window, WindowBounds, WindowOptions, point, px, size,
};
use rssh_config::{AppSettings, SessionProfile};

use super::TerminalPane;
use crate::{
    AppPane, AppView, AuthMaterial,
    layout::{PaneId, WorkspaceTab},
    session_manager::PaneSession,
    window_tests::{attach_terminal, run_in_test_process, with_clipboard_window},
};

fn press(window: &mut Window, cx: &mut App, key: &str) {
    window.refresh();
    window.draw(cx).clear(cx);
    window.dispatch_keystroke(
        Keystroke::parse_with_os(key, cx.platform_info().os).unwrap(),
        cx,
    );
}

#[test]
fn terminal_tab_and_backtab_send_pty_input_and_keep_focus() {
    run_in_test_process(
        concat!(
            module_path!(),
            "::terminal_tab_and_backtab_send_pty_input_and_keep_focus"
        ),
        check_terminal_tab_and_backtab,
    );
}

fn check_terminal_tab_and_backtab() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .with_quit_mode(QuitMode::Explicit)
        .run(|cx| {
            let settings = AppSettings::default();
            crate::init_ui(settings.theme, cx);
            let (session, receive_write) = PaneSession::connected_for_test(&settings);
            let options = WindowOptions {
                show: false,
                focus: false,
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1100.), px(720.)),
                    cx,
                ))),
                ..Default::default()
            };
            let (handle, app) = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| AppView::new(None, settings, vec![], vec![], vec![], window, cx))
            })
            .expect("open RSSH test window");
            handle
                .update(cx, |_, window, cx| {
                    let rail_focus = app.read(cx).shell.rail_search_focus(cx);
                    let quick_focus = app.read(cx).shell.quick.read(cx).focus_handle(cx);
                    assert_eq!(window.focused(cx), Some(quick_focus.clone()));
                    press(window, cx, "tab");
                    assert_eq!(window.focused(cx), Some(rail_focus.clone()));
                    press(window, cx, "shift-tab");
                    assert_eq!(window.focused(cx), Some(quick_focus));

                    let terminal_focus = app.update(cx, |app, cx| {
                        let generation = app.next_id();
                        let id = PaneId(generation);
                        let view = cx.new(|cx| {
                            TerminalPane::new(session.terminal.lock().clone(), session.input(), cx)
                        });
                        let focus = view.read(cx).focus.clone();
                        app.panes.insert(
                            id,
                            AppPane {
                                instance: 1,
                                profile: SessionProfile::new("Test session", "localhost", "user"),
                                auth: AuthMaterial::KeyboardInteractive,
                                generation,
                                session,
                                view,
                            },
                        );
                        app.tabs.push(WorkspaceTab::new(id));
                        app.active_tab = Some(0);
                        app.focus_workspace(window, cx);
                        cx.notify();
                        focus
                    });
                    assert_eq!(window.focused(cx), Some(terminal_focus.clone()));
                    for (key, expected) in [
                        ("tab", b"\t".as_slice()),
                        ("shift-tab", b"\x1b[Z"),
                        ("escape", b"\x1b"),
                        ("space", b" "),
                        ("enter", b"\r"),
                        ("up", b"\x1b[A"),
                        ("ctrl-a", b"\x01"),
                        ("ctrl-c", b"\x03"),
                        ("ctrl-e", b"\x05"),
                        ("ctrl-shift-i", b"\x09"),
                        ("ctrl-u", b"\x15"),
                    ] {
                        press(window, cx, key);
                        assert!(rail_focus.is_rendered(window));
                        assert_eq!(window.focused(cx), Some(terminal_focus.clone()), "{key}");
                        assert!(!rail_focus.is_focused(window), "{key}");
                        assert_eq!(receive_write().as_deref(), Ok(expected), "{key}");
                        assert_eq!(receive_write(), Err(TryRecvError::Empty), "{key}");
                    }
                    window.remove_window();
                })
                .unwrap();
            cx.quit();
        });
}

fn mouse_down(button: MouseButton, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    window.dispatch_event(
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        }),
        cx,
    );
}

fn mouse_up(button: MouseButton, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    window.dispatch_event(
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            position,
            modifiers: Modifiers::default(),
            click_count: 1,
        }),
        cx,
    );
}

fn drag(start: Point<Pixels>, end: Point<Pixels>, window: &mut Window, cx: &mut App) {
    mouse_down(MouseButton::Left, start, window, cx);
    window.dispatch_event(
        PlatformInput::MouseMove(MouseMoveEvent {
            position: end,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        }),
        cx,
    );
    mouse_up(MouseButton::Left, end, window, cx);
}

fn assert_clipboard(cx: &App, expected: &str) {
    let actual = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(actual.as_deref(), Some(expected));
}

#[test]
fn terminal_canvas_copies_viewport_and_scrollback_selection() {
    with_clipboard_window(
        concat!(
            module_path!(),
            "::terminal_canvas_copies_viewport_and_scrollback_selection"
        ),
        |app, window, cx| {
            let (session, receive_write) = PaneSession::connected_for_test(&app.read(cx).settings);
            let pane = attach_terminal(app, session, window, cx);
            window.refresh();
            window.draw(cx).clear(cx);
            let pane = pane.read(cx);
            let terminal = pane.terminal.clone();
            let metrics = pane.metrics.lock().unwrap();
            let cell = |col: f32| {
                point(
                    metrics.origin_x + metrics.cell_width * (col + 0.5),
                    metrics.origin_y + metrics.line_height * 0.5,
                )
            };
            assert!(metrics.origin_x > px(0.) && metrics.origin_y > px(0.));
            terminal.advance_bytes("top 中文".as_bytes());
            drag(cell(0.), cell(7.), window, cx);
            assert_eq!(terminal.selected_text().as_deref(), Some("top 中文"));
            press(window, cx, "ctrl-shift-c");
            assert_clipboard(cx, "top 中文");

            terminal.advance_bytes("\x1bchistory 中文\r\n".as_bytes());
            for _ in 0..metrics.rows {
                terminal.advance_bytes(b"live\r\n");
            }
            terminal.scroll_lines(metrics.rows as i32);
            assert!(terminal.snapshot().display_offset > 0);
            drag(cell(11.), cell(0.), window, cx);
            assert_eq!(terminal.selected_text().as_deref(), Some("history 中文"));
            press(window, cx, "ctrl-shift-c");
            assert_clipboard(cx, "history 中文");

            cx.write_to_clipboard(ClipboardItem::new_string("marker".into()));
            press(window, cx, "ctrl-insert");
            assert_clipboard(cx, "history 中文");

            cx.write_to_clipboard(ClipboardItem::new_string("marker".into()));
            terminal.advance_bytes(b"\x1b[?1000h");
            mouse_down(MouseButton::Right, cell(2.), window, cx);
            mouse_up(MouseButton::Right, cell(2.), window, cx);
            assert_clipboard(cx, "marker");
            assert_eq!(terminal.selected_text().as_deref(), Some("history 中文"));

            terminal.advance_bytes(b"\x1b[?1000l");
            mouse_down(MouseButton::Right, cell(2.), window, cx);
            mouse_up(MouseButton::Right, cell(2.), window, cx);
            assert_clipboard(cx, "history 中文");
            assert_eq!(terminal.selected_text(), None);

            drag(cell(25.), cell(27.), window, cx);
            assert_eq!(terminal.selected_text(), None);
            press(window, cx, "ctrl-shift-c");
            assert_clipboard(cx, "history 中文");
            assert_eq!(receive_write(), Err(TryRecvError::Empty));
        },
    );
}

#[test]
fn terminal_canvas_pastes_utf8_and_multiline_bytes_into_pty_queue() {
    with_clipboard_window(
        concat!(
            module_path!(),
            "::terminal_canvas_pastes_utf8_and_multiline_bytes_into_pty_queue"
        ),
        |app, window, cx| {
            let (session, receive_write) = PaneSession::connected_for_test(&app.read(cx).settings);
            let pane = attach_terminal(app, session, window, cx);
            window.refresh();
            window.draw(cx).clear(cx);
            let pane = pane.read(cx);
            let terminal = pane.terminal.clone();
            let metrics = pane.metrics.lock().unwrap();
            let position = point(metrics.origin_x + px(2.), metrics.origin_y + px(2.));

            cx.write_to_clipboard(ClipboardItem::new_string("hello\r\n中文\nlast\r".into()));
            assert_clipboard(cx, "hello\n中文\nlast\r");
            for (mode, expected) in [
                (b"\x1b[?2004l", "hello\r中文\rlast\r"),
                (b"\x1b[?2004h", "\x1b[200~hello\r中文\rlast\r\x1b[201~"),
            ] {
                terminal.advance_bytes(mode);
                for key in ["ctrl-shift-v", "shift-insert"] {
                    press(window, cx, key);
                    assert_eq!(receive_write().as_deref(), Ok(expected.as_bytes()), "{key}");
                    assert_eq!(receive_write(), Err(TryRecvError::Empty), "{key}");
                }

                // Also cover a platform event with an uppercase key and a printable key_char.
                window.dispatch_event(
                    PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: Keystroke {
                            modifiers: Modifiers {
                                control: true,
                                shift: true,
                                ..Default::default()
                            },
                            key: "V".into(),
                            key_char: Some("V".into()),
                        },
                        is_held: false,
                        prefer_character_input: true,
                    }),
                    cx,
                );
                assert_eq!(receive_write().as_deref(), Ok(expected.as_bytes()));
                assert_eq!(receive_write(), Err(TryRecvError::Empty));

                assert_eq!(terminal.selected_text(), None);
                mouse_down(MouseButton::Right, position, window, cx);
                mouse_up(MouseButton::Right, position, window, cx);
                assert_eq!(receive_write().as_deref(), Ok(expected.as_bytes()));
                assert_eq!(receive_write(), Err(TryRecvError::Empty));
            }
            terminal.advance_bytes(b"\x1b[?1000h");
            mouse_down(MouseButton::Right, position, window, cx);
            mouse_up(MouseButton::Right, position, window, cx);
            assert_eq!(receive_write(), Err(TryRecvError::Empty));

            press(window, cx, "ctrl-c");
            assert_eq!(receive_write().as_deref(), Ok(b"\x03".as_slice()));
            assert_eq!(receive_write(), Err(TryRecvError::Empty));
        },
    );
}

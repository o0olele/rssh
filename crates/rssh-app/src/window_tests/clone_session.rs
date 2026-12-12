mod agent_popups;
mod agent_timeline;
mod server;
mod shell_controls;

use std::{
    cell::RefCell,
    future::{Future, poll_fn},
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    rc::Rc,
    task::Poll,
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, Entity, Keystroke, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput, Point,
    QuitMode, Window, WindowBounds, WindowOptions, point, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use rssh_config::{AppSettings, ConfigStore, SessionProfile, ThemeChoice};
use rssh_ssh::{ConnectionPhase, HostKeyDecision};
use windows::Win32::{
    Foundation::HWND,
    System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    },
    UI::Accessibility::{
        CUIAutomation, ExpandCollapseState, IUIAutomation, IUIAutomationExpandCollapsePattern,
        TreeScope_Descendants, UIA_CONTROLTYPE_ID, UIA_ExpandCollapsePatternId,
        UIA_MenuItemControlTypeId,
    },
};
use windows_sys::Win32::{Foundation::POINT, Graphics::Gdi::ScreenToClient};

use super::{attach_terminal, press, run_in_test_process};
use crate::{
    AppView, AuthMaterial, Placement,
    dialogs::Modal,
    layout::{PaneId, SplitAxis, SplitNode},
    session_manager::{PaneSession, runtime},
};

const WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(16);

struct TestWindow {
    view: Entity<AppView>,
    handle: AnyWindowHandle,
    cx: AsyncApp,
}

impl TestWindow {
    fn update<T>(&self, callback: impl FnOnce(&Entity<AppView>, &mut Window, &mut App) -> T) -> T {
        self.cx.update(|cx| {
            self.handle
                .update(cx, |_, window, cx| callback(&self.view, window, cx))
                .expect("update RSSH window")
        })
    }

    fn key(&self, key: &str) {
        self.update(|_, window, cx| press(window, cx, key));
    }

    fn type_text(&self, text: &str) {
        self.update(|_, window, cx| {
            for ch in text.chars() {
                let text = ch.to_string();
                let mut key = Keystroke::parse_with_os(
                    if ch == ' ' { "space" } else { &text },
                    cx.platform_info().os,
                )
                .unwrap();
                key.key_char = Some(text);
                window.dispatch_keystroke(key, cx);
            }
        });
    }

    fn start(&self, profile: SessionProfile) -> PaneId {
        self.update(|view, window, cx| {
            view.update(cx, |app, cx| {
                app.profiles.push(profile.clone());
                app.start_connection(
                    profile,
                    AuthMaterial::Password(server::PASSWORD.into()),
                    Placement::Tab,
                    window,
                    cx,
                );
                app.active_pane().unwrap()
            })
        })
    }

    async fn wait(&self, message: &str, mut ready: impl FnMut(&AppView) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            if self.update(|view, window, cx| {
                if matches!(view.read(cx).modal, Some(Modal::HostKey { .. })) {
                    view.update(cx, |app, cx| {
                        let Some(Modal::HostKey { challenge, .. }) = app.modal.take() else {
                            unreachable!();
                        };
                        challenge
                            .responder
                            .send(HostKeyDecision::AcceptOnce)
                            .unwrap();
                        app.focus_workspace(window, cx);
                        cx.notify();
                    });
                }
                ready(view.read(cx))
            }) {
                return;
            }
            assert!(Instant::now() < deadline, "{message}");
            self.cx.background_executor().timer(POLL).await;
        }
    }

    async fn connected(&self, pane: PaneId) {
        self.wait("pane should finish SSH setup", |app| {
            let session = &app.panes[&pane].session;
            assert_ne!(
                session.phase,
                ConnectionPhase::Disconnected,
                "{:?}",
                session.last_error
            );
            session.phase == ConnectionPhase::Connected
        })
        .await;
    }

    fn active(&self) -> PaneId {
        self.update(|view, _, cx| view.read(cx).active_pane().unwrap())
    }

    fn fixture(&self, profile: SessionProfile) -> PaneId {
        self.update(|view, window, cx| {
            let (session, _) = PaneSession::connected_for_test(&view.read(cx).settings);
            attach_terminal(view, session, window, cx);
            view.update(cx, |app, cx| {
                let id = app.active_pane().unwrap();
                let pane = app.panes.get_mut(&id).unwrap();
                pane.profile = profile;
                pane.auth = AuthMaterial::Password(server::PASSWORD.into());
                pane.session.phase = ConnectionPhase::Disconnected;
                cx.notify();
                id
            })
        })
    }

    async fn automation(&self) -> Vec<Control> {
        let hwnd = self.update(|_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            let handle = HasWindowHandle::window_handle(window).unwrap();
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                panic!("expected a Win32 window");
            };
            handle.hwnd.get()
        });
        runtime()
            .spawn_blocking(move || accessible_controls(hwnd))
            .await
            .expect("query UI Automation on its MTA thread")
    }

    async fn controls(
        &self,
        expected: &str,
        condition: impl Fn(&[Control]) -> bool,
    ) -> Vec<Control> {
        let deadline = Instant::now() + WAIT;
        loop {
            let controls = self.automation().await;
            if condition(&controls) {
                return controls;
            }
            assert!(
                Instant::now() < deadline,
                "waiting for {expected}, found {controls:?}"
            );
            self.cx.background_executor().timer(POLL).await;
        }
    }

    async fn control(&self, name: &str) -> Control {
        self.controls(name, |controls| {
            controls.iter().any(|control| control.name == name)
        })
        .await
        .into_iter()
        .find(|control| control.name == name)
        .unwrap()
    }

    async fn hidden(&self, name: &str) {
        self.controls(&format!("{name} to close"), |controls| {
            controls.iter().all(|control| control.name != name)
        })
        .await;
    }

    fn click(&self, position: Point<Pixels>, button: MouseButton) {
        self.update(|_, window, cx| {
            let modifiers = Modifiers::default();
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers,
                }),
                cx,
            );
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    button,
                    position,
                    modifiers,
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    button,
                    position,
                    modifiers,
                    click_count: 1,
                }),
                cx,
            );
        });
    }

    fn position(&self, control: &Control) -> Point<Pixels> {
        self.update(|_, window, _| {
            point(
                px(control.x / window.scale_factor()),
                px(control.y / window.scale_factor()),
            )
        })
    }

    fn click_control(&self, control: &Control, button: MouseButton) {
        self.click(self.position(control), button);
    }

    fn move_pointer(&self, position: Point<Pixels>) {
        self.update(|_, window, cx| {
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }),
                cx,
            );
        });
    }

    async fn hover_tooltip(&self, control: &Control, text: &str) {
        self.move_pointer(point(px(0.), px(0.)));
        self.hidden(text).await;
        let position = self.position(control);
        self.move_pointer(position);
        self.controls(text, |controls| {
            let visible = controls.iter().any(|control| control.name == text);
            if !visible {
                // A native bounds update can resample the desktop pointer while
                // we wait for GPUI's hover delay on this hidden window.
                self.move_pointer(position);
            }
            visible
        })
        .await;
    }

    async fn tab_menu(&self, name: &str) -> Vec<Control> {
        let tab = self.control(name).await;
        self.click_control(&tab, MouseButton::Right);
        // UI Automation also reports the native system menu in the title bar,
        // above the client-area coordinates used by GPUI's context menu.
        let is_gpui_item =
            |control: &&Control| control.kind == UIA_MenuItemControlTypeId && control.y >= 0.;
        let mut items: Vec<_> = self
            .controls("four session tab menu items", |controls| {
                controls.iter().filter(is_gpui_item).count() == 4
            })
            .await
            .into_iter()
            .filter(|control| is_gpui_item(&control))
            .collect();
        items.sort_by(|a, b| a.y.total_cmp(&b.y));
        assert_eq!(
            items
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            [
                "Clone Session",
                "Clone into Split Right",
                "Clone into Split Down",
                "Close Tab"
            ]
        );
        let normal_gap = items[2].y - items[1].y;
        assert!(
            items[3].y - items[2].y > normal_gap,
            "separator before Close Tab"
        );
        items
    }
}

fn assert_split(app: &AppView, tab: usize, source: PaneId, child: PaneId, expected: SplitAxis) {
    assert_eq!(app.tabs[tab].active, child);
    assert!(matches!(
        &app.tabs[tab].root,
        SplitNode::Split { axis, first, second, .. }
            if *axis == expected && first.first_pane() == source && second.first_pane() == child
    ));
}

fn assert_shared(app: &AppView, original: PaneId, clone: PaneId) {
    let original = &app.panes[&original].session;
    let clone = &app.panes[&clone].session;
    assert!(clone.is_clone);
    assert_eq!(
        original.transport().unwrap().id(),
        clone.transport().unwrap().id()
    );
    assert!(!std::sync::Arc::ptr_eq(&original.terminal, &clone.terminal));
}

#[test]
fn tab_menu_uses_the_clicked_tabs_active_pane_and_clones_in_place() {
    run_window(
        concat!(
            module_path!(),
            "::tab_menu_uses_the_clicked_tabs_active_pane_and_clones_in_place"
        ),
        async |ui| {
            let server = server::Server::start(8);
            let original = ui.start(server.profile("Original leaf"));
            ui.connected(original).await;
            ui.key("ctrl-shift-d");
            let source = ui.active();
            ui.connected(source).await;
            ui.update(|view, _, cx| {
                view.update(cx, |app, cx| {
                    assert_split(app, 0, original, source, SplitAxis::Horizontal);
                    app.panes.get_mut(&source).unwrap().profile.name = "Source active leaf".into();
                    cx.notify();
                })
            });
            let offline = ui.fixture(server.profile("Offline tab"));

            let items = ui.tab_menu("Offline tab").await;
            assert!(items[..3].iter().all(|item| !item.enabled));
            assert!(items[3].enabled);
            ui.click_control(&items[0], MouseButton::Left);
            ui.update(|view, _, cx| assert_eq!(view.read(cx).tabs.len(), 2));
            ui.key("escape");
            ui.hidden("Clone into Split Right").await;

            let items = ui.tab_menu("Source active leaf").await;
            assert_eq!(
                ui.active(),
                offline,
                "right click maintains the selected tab"
            );
            assert!(items.iter().all(|item| item.enabled));
            ui.click_control(&items[0], MouseButton::Left);
            let clone = ui.active();
            ui.connected(clone).await;
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert_eq!(
                    app.tabs.iter().map(|tab| tab.active).collect::<Vec<_>>(),
                    [source, clone, offline]
                );
                assert_eq!(app.panes[&clone].profile.name, "Source active leaf");
                assert_shared(app, source, clone);
            });
            ui.key("ctrl-w");

            for (item, expected) in [(1, SplitAxis::Horizontal), (2, SplitAxis::Vertical)] {
                let items = ui.tab_menu("Source active leaf").await;
                ui.click_control(&items[item], MouseButton::Left);
                let split = ui.active();
                ui.connected(split).await;
                ui.update(|view, _, cx| {
                let app = view.read(cx);
                let SplitNode::Split { second, .. } = &app.tabs[0].root else { panic!("source tab is split"); };
                assert!(matches!(second.as_ref(), SplitNode::Split {axis, first, second, .. }
                    if *axis == expected && first.first_pane() == source && second.first_pane() == split));
                assert_eq!(app.tabs.len(), 2);
                assert_shared(app, source, split);
            });
                ui.key("ctrl-w");
            }

            let items = ui.tab_menu("Offline tab").await;
            ui.click_control(&items[3], MouseButton::Left);
            ui.update(|view, _, cx| assert_eq!(view.read(cx).tabs.len(), 1));
            assert_eq!(
                server
                    .state
                    .accepted
                    .load(std::sync::atomic::Ordering::SeqCst),
                1
            );
        },
    );
}

#[test]
fn keyboard_palette_and_footer_follow_shared_channels() {
    use std::sync::atomic::Ordering::SeqCst;

    run_window(
        concat!(
            module_path!(),
            "::keyboard_palette_and_footer_follow_shared_channels"
        ),
        async |ui| {
            let server = server::Server::start(8);
            let profile = server.profile("Primary session");
            let profile_id = profile.id;
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::with_dir(dir.path().to_path_buf());
            store.create_session(&profile).unwrap();
            ui.update(|view, _, cx| view.update(cx, |app, _| app.store = Some(store.clone())));
            let source = ui.start(profile);
            ui.connected(source).await;
            let recorded =
                ui.update(|view, _, cx| view.read(cx).profiles[0].last_connected_at.unwrap());
            let mut newer = server.profile("More recent session");
            newer.last_connected_at = Some(chrono::Utc::now() + chrono::Duration::milliseconds(1));
            store.create_session(&newer).unwrap();
            let recents = store.recent_sessions(None).unwrap();
            assert_eq!(recents[0].id, newer.id);
            ui.control("Status Footer").await;
            ui.hidden("2 ch").await;
            ui.update(|view, window, cx| {
                assert!(
                    view.read(cx).panes[&source]
                        .view
                        .read(cx)
                        .has_keyboard_focus(window)
                );
            });
            ui.key("ctrl-shift-n");
            let clone = ui.active();
            ui.connected(clone).await;
            ui.update(|view, _, cx| {
                assert!(
                    view.read(cx).panes[&source]
                        .session
                        .send_input(b"source echo".to_vec())
                );
            });
            ui.wait("check the original PTY after the clone shortcut", |app| {
                terminal_text(app, source).contains("source echo")
            })
            .await;
            assert_eq!(server.state.accepted.load(SeqCst), 1);
            assert_eq!(server.state.authenticated.load(SeqCst), 1);
            assert!(
                !server
                    .state
                    .writes
                    .lock()
                    .iter()
                    .any(|(_, _, data)| data.contains(&0x0e))
            );
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert_shared(app, source, clone);
                assert_eq!(
                    app.profiles
                        .iter()
                        .find(|profile| profile.id == profile_id)
                        .unwrap()
                        .last_connected_at,
                    Some(recorded)
                );
            });
            assert_eq!(store.recent_sessions(None).unwrap(), recents);

            for theme in [ThemeChoice::ObsidianSlate, ThemeChoice::PorcelainMist] {
                ui.update(|view, _, cx| {
                    view.update(cx, |app, cx| {
                        if app.settings.theme != theme {
                            app.toggle_theme(cx);
                        }
                    })
                });
                let items = ui.tab_menu("Primary session · 1").await;
                assert!(items.iter().all(|item| item.enabled));
                ui.key("escape");
                ui.hidden("Clone into Split Right").await;
                let chrome = ui.control("Status Footer").await;
                ui.update(|_, window, _| {
                    assert!((chrome.height / window.scale_factor() - 26.).abs() <= 1.);
                });
                let badge = ui.control("2 ch").await;
                ui.hover_tooltip(&badge, "2 SSH channels sharing 1 connection")
                    .await;
            }
            ui.key("ctrl-w");
            ui.hidden("2 ch").await;

            ui.key("ctrl-k");
            ui.type_text("Clone Session");
            ui.control("Clone Session").await;
            ui.key("enter");
            let palette_clone = ui.active();
            ui.connected(palette_clone).await;
            ui.update(|view, _, cx| assert_shared(view.read(cx), source, palette_clone));
            ui.key("ctrl-w");

            ui.key("ctrl-shift-e");
            let split = ui.active();
            ui.connected(split).await;
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert_split(app, 0, source, split, SplitAxis::Vertical);
                assert_shared(app, source, split);
            });
            assert_eq!(server.state.accepted.load(SeqCst), 1);

            for (key, axis) in [
                ("ctrl-shift-d", SplitAxis::Horizontal),
                ("ctrl-shift-e", SplitAxis::Vertical),
            ] {
                let offline = ui.fixture(server.profile("Offline session"));
                ui.key("ctrl-k");
                ui.type_text("Clone Session");
                ui.control("Connect to Clone Session").await;
                assert!(
                    !ui.automation()
                        .await
                        .iter()
                        .any(|control| control.name == "Clone Session")
                );
                ui.key("escape");
                let before = server.state.accepted.load(SeqCst);
                ui.key(key);
                let independent = ui.active();
                ui.connected(independent).await;
                ui.update(|view, _, cx| {
                    let app = view.read(cx);
                    assert_split(app, app.active_tab.unwrap(), offline, independent, axis);
                    assert!(!app.panes[&independent].session.is_clone);
                    assert_ne!(
                        app.panes[&source].session.transport().unwrap().id(),
                        app.panes[&independent].session.transport().unwrap().id()
                    );
                });
                assert_eq!(server.state.accepted.load(SeqCst), before + 1);
                ui.key("ctrl-w");
                ui.key("ctrl-w");
            }
        },
    );
}

#[test]
fn pane_disconnect_diagnostics_survive_event_order_and_reconnect() {
    use crate::session_manager::SessionEvent;

    run_window(
        concat!(
            module_path!(),
            "::pane_disconnect_diagnostics_survive_event_order_and_reconnect"
        ),
        async |ui| {
            let server = server::Server::start(2);
            let source = ui.start(server.profile("Disconnect diagnostics"));
            ui.connected(source).await;
            ui.key("ctrl-shift-d");
            let clone = ui.active();
            ui.connected(clone).await;

            let (generation, transport_id) = ui.update(|view, window, cx| {
                view.update(cx, |app, cx| {
                    let generation = app.panes[&source].generation;
                    let transport_id = app.panes[&source].session.transport().unwrap().id();
                    for (id, reason, phase_first) in [
                        (source, "SSH transport closed: early eof", true),
                        (clone, "Remote disconnected", false),
                    ] {
                        let generation = app.panes[&id].generation;
                        app.session_event(
                            id,
                            generation,
                            SessionEvent::Error("earlier nonfatal error".into()),
                            window,
                            cx,
                        );
                        let phase = SessionEvent::Phase(ConnectionPhase::Disconnected);
                        let disconnect = SessionEvent::Disconnected(reason.into());
                        let (first, second) = if phase_first {
                            (phase, disconnect)
                        } else {
                            (disconnect, phase)
                        };
                        app.session_event(id, generation, first, window, cx);
                        let pane = &app.panes[&id].session;
                        assert_eq!(pane.phase, ConnectionPhase::Disconnected);
                        assert!(pane.transport().is_none());
                        assert_eq!(pane.transport_diagnostics().unwrap().id(), transport_id);
                        assert_eq!(pane.disconnect_reason(), (!phase_first).then_some(reason));

                        app.session_event(id, generation, second, window, cx);
                        let pane = &app.panes[&id].session;
                        assert_eq!(pane.last_error.as_deref(), Some("earlier nonfatal error"));
                        assert_eq!(pane.disconnect_reason(), Some(reason));
                        assert_eq!(pane.transport_diagnostics().unwrap().id(), transport_id);
                    }
                    assert!(app.transport_channels.is_empty());
                    app.reconnect(source, window, cx);
                    (generation, transport_id)
                })
            });
            ui.connected(source).await;
            ui.update(|view, window, cx| {
                view.update(cx, |app, cx| {
                    app.session_event(
                        source,
                        generation,
                        SessionEvent::Disconnected("stale disconnect".into()),
                        window,
                        cx,
                    );
                    let pane = &app.panes[&source];
                    assert_ne!(pane.generation, generation);
                    assert_eq!(pane.session.phase, ConnectionPhase::Connected);
                    assert!(pane.session.disconnect_reason().is_none());
                    assert_ne!(
                        pane.session.transport_diagnostics().unwrap().id(),
                        transport_id
                    );
                })
            });
        },
    );
}

#[test]
fn cloned_window_keeps_terminal_and_zmodem_state_per_channel() {
    use rssh_terminal::SelectionType;
    use rssh_zmodem::TransferStatus;

    run_window(
        concat!(
            module_path!(),
            "::cloned_window_keeps_terminal_and_zmodem_state_per_channel"
        ),
        async |ui| {
            let server = server::Server::start(2);
            let source = ui.start(server.profile("Separate channel state"));
            ui.connected(source).await;
            ui.key("ctrl-shift-d");
            let clone = ui.active();
            ui.connected(clone).await;
            let [(connection, first), (same_connection, second)]: [(usize, russh::ChannelId); 2] =
                server.state.shells.lock().as_slice().try_into().unwrap();
            assert_eq!(connection, same_connection);
            assert_ne!(first, second);

            ui.type_text("a");
            ui.key("alt-left");
            assert_eq!(ui.active(), source);
            ui.type_text("b");
            ui.wait("input and output stay on each shell", |app| {
                terminal_text(app, source).contains('b') && terminal_text(app, clone).contains('a')
            })
            .await;
            let (first_grid, second_grid) = ui.update(|view, window, cx| {
                let app = view.read(cx);
                assert!(!terminal_text(app, source).contains('a'));
                assert!(!terminal_text(app, clone).contains('b'));
                view.update(cx, |app, cx| {
                    assert!(app.tabs[0].set_ratio(&[], 0.64));
                    cx.notify();
                });
                window.refresh();
                window.draw(cx).clear(cx);
                let app = view.read(cx);
                (
                    app.panes[&source].session.terminal.lock().grid_size(),
                    app.panes[&clone].session.terminal.lock().grid_size(),
                )
            });
            assert!(first_grid.0 > second_grid.0);
            ui.wait("each shell gets its own PTY resize", |_| {
                let resizes = server.state.resizes.lock();
                resizes.contains(&(connection, first, first_grid.0 as u32, first_grid.1 as u32))
                    && resizes.contains(&(
                        connection,
                        second,
                        second_grid.0 as u32,
                        second_grid.1 as u32,
                    ))
            })
            .await;
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert!(
                    app.panes[&source]
                        .session
                        .send_input(b"scroll-original".to_vec())
                );
                assert!(
                    app.panes[&clone]
                        .session
                        .send_input(b"scroll-clone".to_vec())
                );
            });
            ui.wait("each terminal builds its own scrollback", |app| {
                terminal_text(app, source).contains("original scrollback")
                    && terminal_text(app, clone).contains("cloned scrollback")
            })
            .await;
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                let first = app.panes[&source].session.terminal.lock();
                let second = app.panes[&clone].session.terminal.lock();
                first.scroll_lines(4);
                second.scroll_lines(12);
                assert_eq!(first.snapshot().display_offset, 4);
                assert_eq!(second.snapshot().display_offset, 12);
                first.start_selection(0, 0, SelectionType::Lines);
                first.update_selection(0, 0);
                assert!(
                    first
                        .selected_text()
                        .unwrap()
                        .contains("original scrollback")
                );
                assert!(!second.has_selection());
                second.start_selection(0, 0, SelectionType::Lines);
                second.update_selection(0, 0);
                assert!(
                    second
                        .selected_text()
                        .unwrap()
                        .contains("cloned scrollback")
                );
                first.clear_selection();
                assert!(second.has_selection());
            });

            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert!(
                    app.panes[&source]
                        .session
                        .send_input(b"detector-a".to_vec())
                );
                assert!(app.panes[&clone].session.send_input(b"detector-b".to_vec()));
                app.panes[&clone].session.terminal.lock().scroll_to_bottom();
            });
            ui.wait(
                "detector does not assemble a ZMODEM prefix from separate channels",
                |app| terminal_text(app, clone).contains("01 transfer probe"),
            )
            .await;

            let file = tempfile::NamedTempFile::new().unwrap();
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert!(
                    app.panes[&source]
                        .session
                        .queue_upload(vec![file.path().to_path_buf()])
                );
            });
            ui.wait("first upload waits for its own peer", |app| {
                app.panes[&source]
                    .session
                    .transfer
                    .as_ref()
                    .is_some_and(|transfer| transfer.status == TransferStatus::Pending)
            })
            .await;
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert!(app.panes[&clone].session.transfer.is_none());
                assert!(
                    app.panes[&clone]
                        .session
                        .send_input(b"second shell is interactive".to_vec())
                );
                assert!(
                    app.panes[&clone]
                        .session
                        .queue_upload(vec![file.path().to_path_buf()])
                );
            });
            ui.wait("both panes have separate pending uploads", |app| {
                let first = app.panes[&source].session.transfer.as_ref().unwrap();
                app.panes[&clone]
                    .session
                    .transfer
                    .as_ref()
                    .is_some_and(|second| {
                        assert_ne!(first.id, second.id);
                        second.status == TransferStatus::Pending
                    })
            })
            .await;
            ui.update(|view, _, cx| {
                assert!(view.read(cx).panes[&source].session.cancel_transfer())
            });
            ui.wait(
                "cancelling an upload leaves the other upload pending",
                |app| {
                    app.panes[&source].session.transfer.is_none()
                        && app.panes[&clone]
                            .session
                            .transfer
                            .as_ref()
                            .is_some_and(|transfer| transfer.status == TransferStatus::Pending)
                },
            )
            .await;
            ui.update(|view, _, cx| assert!(view.read(cx).panes[&clone].session.cancel_transfer()));
            assert!(server.state.writes.lock().iter().any(
                |entry| entry == &(connection, second, b"second shell is interactive".to_vec())
            ));
        },
    );
}

#[test]
fn rejected_clone_can_connect_as_a_new_session_without_disturbing_original() {
    use std::sync::atomic::Ordering::SeqCst;

    run_window(
        concat!(
            module_path!(),
            "::rejected_clone_can_connect_as_a_new_session_without_disturbing_original"
        ),
        async |ui| {
            let server = server::Server::start(1);
            let source = ui.start(server.profile("Limited server"));
            ui.connected(source).await;
            ui.key("ctrl-shift-n");
            let clone = ui.active();
            ui.wait("clone channel refusal", |app| {
                app.panes[&clone].session.channel_open_failure.is_some()
            })
            .await;
            assert_eq!(server.state.accepted.load(SeqCst), 1);
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert_eq!(app.panes[&source].session.phase, ConnectionPhase::Connected);
                assert!(app.panes[&source].session.channel_open_failure.is_none());
            });
            let fallback = ui.control("Connect as New Session").await;
            ui.click_control(&fallback, MouseButton::Left);
            ui.connected(clone).await;
            assert_eq!(server.state.accepted.load(SeqCst), 2);
            assert_eq!(server.state.authenticated.load(SeqCst), 2);
            ui.hidden("Connect as New Session").await;
            ui.update(|view, _, cx| {
                let app = view.read(cx);
                assert!(!app.panes[&clone].session.is_clone);
                assert_ne!(
                    app.panes[&source].session.transport().unwrap().id(),
                    app.panes[&clone].session.transport().unwrap().id()
                );
                assert!(
                    app.panes[&source]
                        .session
                        .send_input(b"original still live".to_vec())
                );
            });
            ui.wait("original shell echoes after clone rejection", |app| {
                terminal_text(app, source).contains("original still live")
            })
            .await;
        },
    );
}

fn terminal_text(app: &AppView, id: PaneId) -> String {
    app.panes[&id]
        .session
        .terminal
        .lock()
        .snapshot()
        .cells
        .iter()
        .map(|cell| cell.character)
        .collect()
}

#[derive(Clone, Debug)]
struct Control {
    name: String,
    kind: UIA_CONTROLTYPE_ID,
    enabled: bool,
    x: f32,
    y: f32,
    height: f32,
    expanded: Option<ExpandCollapseState>,
}

fn accessible_controls(handle: isize) -> Vec<Control> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: This guard represents a successful initialization on this thread.
            unsafe { CoUninitialize() };
        }
    }

    // SAFETY: UI Automation runs in an MTA separate from the GPUI window owner.
    // The caller keeps the Win32 window alive throughout the query.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        let _apartment = Apartment;
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
        let root = automation.ElementFromHandle(HWND(handle as _)).unwrap();
        let elements = root
            .FindAll(
                TreeScope_Descendants,
                &automation.CreateTrueCondition().unwrap(),
            )
            .unwrap();
        (0..elements.Length().unwrap())
            .filter_map(|index| {
                let element = elements.GetElement(index).ok()?;
                let name = element.CurrentName().ok()?.to_string();
                if name.is_empty() {
                    return None;
                }
                let bounds = element.CurrentBoundingRectangle().ok()?;
                let mut center = POINT {
                    x: (bounds.left + bounds.right) / 2,
                    y: (bounds.top + bounds.bottom) / 2,
                };
                if ScreenToClient(handle as _, &mut center) == 0 {
                    return None;
                }
                Some(Control {
                    name,
                    kind: element.CurrentControlType().ok()?,
                    enabled: element.CurrentIsEnabled().ok()?.as_bool(),
                    x: center.x as f32,
                    y: center.y as f32,
                    height: (bounds.bottom - bounds.top) as f32,
                    expanded: element
                        .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                            UIA_ExpandCollapsePatternId,
                        )
                        .ok()
                        .and_then(|pattern| pattern.CurrentExpandCollapseState().ok()),
                })
            })
            .collect()
    }
}

fn run_window(name: &str, test: impl AsyncFnOnce(TestWindow) + 'static) {
    run_in_test_process(name, || run_window_in_process(test));
}

fn run_window_in_process(test: impl AsyncFnOnce(TestWindow) + 'static) {
    let result = Rc::new(RefCell::new(None));
    let result_ref = result.clone();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            let settings = AppSettings::default();
            crate::init_ui(settings.theme, cx);
            let options = WindowOptions {
                show: false,
                focus: false,
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(0.), px(0.)),
                    size(px(1100.), px(720.)),
                ))),
                ..Default::default()
            };
            let (handle, view) = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| AppView::new(None, settings, vec![], vec![], vec![], window, cx))
            })
            .expect("open RSSH window for clone session tests");
            crate::install_key_interceptor(handle, &view, cx);
            handle
                .update(cx, |_, window, _| window.resize(size(px(1100.), px(720.))))
                .unwrap();

            cx.spawn(async move |cx| {
                let mut test = std::pin::pin!(test(TestWindow {
                    view,
                    handle,
                    cx: cx.clone()
                }));
                let outcome = poll_fn(|context| {
                    match catch_unwind(AssertUnwindSafe(|| test.as_mut().poll(context))) {
                        Ok(Poll::Pending) => Poll::Pending,
                        Ok(Poll::Ready(())) => Poll::Ready(Ok(())),
                        Err(payload) => Poll::Ready(Err(payload)),
                    }
                })
                .await;
                *result_ref.borrow_mut() = Some(outcome);
                cx.update(|cx| {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                    cx.quit();
                });
            })
            .detach();
        });
    if let Err(payload) = result.take().expect("run clone session window assertions") {
        resume_unwind(payload);
    }
}

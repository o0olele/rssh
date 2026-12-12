mod agent;
mod clipboard_station;
mod clone_session;
mod forms;

use std::{
    cell::RefCell,
    env,
    ffi::OsStr,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    process::Command,
    rc::Rc,
    sync::Mutex,
};

use gpui_kit::{
    App, AppContext as _, Bounds, Entity, Keystroke, QuitMode, Window, WindowBounds, WindowOptions,
    px, size,
};
use rssh_config::{AppSettings, SessionProfile};

use crate::{
    AppPane, AppView, AuthMaterial,
    layout::{PaneId, WorkspaceTab},
    session_manager::PaneSession,
    terminal_view::TerminalPane,
};

pub(crate) fn with_clipboard_window(
    test_name: &str,
    test: impl FnOnce(&Entity<AppView>, &mut Window, &mut App) + 'static,
) {
    run_in_test_process(test_name, || {
        with_window(move |app, window, cx| {
            clipboard_station::with_clipboard(|| test(app, window, cx))
        });
    });
}

pub(crate) fn run_in_test_process(test_name: &str, test: impl FnOnce()) {
    const CHILD_TEST: &str = "RSSH_NATIVE_WINDOW_TEST";
    const TEST_COMPLETED: &str = "RSSH native window test completed";
    static WINDOW_TESTS: Mutex<()> = Mutex::new(());

    let test_name = test_name
        .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
        .unwrap_or(test_name);
    if env::var_os(CHILD_TEST).as_deref() == Some(OsStr::new(test_name)) {
        test();
        println!("{TEST_COMPLETED}");
        return;
    }

    // Give every test a fresh native GPUI dispatcher and serialize access to
    // Windows resources used by the native window and clipboard fixtures.
    let _serial = WINDOW_TESTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let output = Command::new(env::current_exe().expect("find RSSH test executable"))
        .args(["--exact", "--nocapture", test_name])
        .env(CHILD_TEST, test_name)
        .output()
        .expect("run native RSSH window test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains(TEST_COMPLETED),
        "{test_name} failed in its window test process ({}):\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

pub(crate) fn with_window(test: impl FnOnce(&Entity<AppView>, &mut Window, &mut App) + 'static) {
    let result = Rc::new(RefCell::new(None));
    let test_result = result.clone();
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
                    gpui_kit::point(px(0.), px(0.)),
                    size(px(1100.), px(720.)),
                ))),
                ..Default::default()
            };
            let (handle, app) = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| AppView::new(None, settings, vec![], vec![], vec![], window, cx))
            })
            .expect("open RSSH test window");
            crate::install_key_interceptor(handle, &app, cx);

            // Windows defers placement of hidden GPUI windows. Set a drawable size
            // and let the native resize run before dispatching mouse events.
            handle
                .update(cx, |_, window, _| window.resize(size(px(1100.), px(720.))))
                .unwrap();
            cx.spawn(async move |cx| {
                let _ = cx.update(|cx| {
                    let outcome = handle
                        .update(cx, |_, window, cx| {
                            let outcome = catch_unwind(AssertUnwindSafe(|| {
                                assert!(window.viewport_size().width > px(0.));
                                assert!(window.viewport_size().height > px(0.));
                                test(&app, window, cx);
                            }));
                            window.remove_window();
                            outcome
                        })
                        .unwrap_or_else(|error| Err(Box::new(error.to_string())));
                    *test_result.borrow_mut() = Some(outcome);
                    cx.quit();
                });
            })
            .detach();
        });
    if let Err(payload) = result.take().expect("run RSSH window assertions") {
        resume_unwind(payload);
    }
}

pub(crate) fn press(window: &mut Window, cx: &mut App, key: &str) {
    window.refresh();
    window.draw(cx).clear(cx);
    window.dispatch_keystroke(
        Keystroke::parse_with_os(key, cx.platform_info().os).unwrap(),
        cx,
    );
}

pub(crate) fn attach_terminal(
    app: &Entity<AppView>,
    session: PaneSession,
    window: &mut Window,
    cx: &mut App,
) -> Entity<TerminalPane> {
    app.update(cx, |app, cx| {
        let generation = app.next_id();
        let id = PaneId(generation);
        let view =
            cx.new(|cx| TerminalPane::new(session.terminal.lock().clone(), session.input(), cx));
        let instance = app.next_instance("Test session");
        app.panes.insert(
            id,
            AppPane {
                profile: SessionProfile::new("Test session", "localhost", "user"),
                instance,
                auth: AuthMaterial::KeyboardInteractive,
                generation,
                session,
                view: view.clone(),
            },
        );
        let index = app.tabs.len();
        app.tabs.push(WorkspaceTab::new(id));
        app.active_tab = Some(index);
        app.focus_workspace(window, cx);
        cx.notify();
        view
    })
}

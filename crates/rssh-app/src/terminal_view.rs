use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc, time::Duration};

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, ClipboardItem, Context, CursorStyle, DragMoveEvent,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement as _, KeyBinding, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, NoAction, ParentElement as _, Pixels, Point,
    Render, ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Task, TextAlign, TextRun, UTF16Selection, Window, canvas, div, fill, font, point,
    prelude::FluentBuilder as _, px, relative, size,
};
use parking_lot::Mutex;
use rssh_config::{AppSettings, ThemeChoice};
use rssh_ssh::ConnectionPhase;
use rssh_terminal::{
    SelectionType, TerminalElement, TerminalEngine, TerminalMetrics, TerminalPalette,
    TerminalSearchMatch, encode_keystroke, format_paste,
};

use crate::{
    AppView,
    agent_session::is_agent_drawer_shortcut,
    layout::{PaneId, SplitAxis, SplitBranch, SplitNode},
    session_manager::PaneInput,
    theme::RsshTokens,
};

const TERMINAL_KEY_CONTEXT: &str = "RsshTerminal";

pub(crate) struct TerminalPane {
    terminal: TerminalEngine,
    input: PaneInput,
    focus: FocusHandle,
    metrics: Arc<Mutex<Option<TerminalMetrics>>>,
    active: bool,
    connected: bool,
    theme: ThemeChoice,
    font_size: f32,
    font_family: String,
    line_height: f32,
    ligatures: bool,
    selection_drag: Option<Point<Pixels>>,
    scroll_remainder: f32,
    marked_text: String,
    marked_selection: Range<usize>,
    search: Option<TerminalSearch>,
}

impl AppView {
    pub(crate) fn terminal_workspace(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = RsshTokens::new(self.settings.theme);
        let Some(tab) = self.active_tab.and_then(|index| self.tabs.get(index)) else {
            return div().size_full().bg(tokens.bg_canvas).into_any_element();
        };
        self.terminal_node(&tab.root, tab.active, Vec::new(), tokens, cx)
    }

    fn terminal_node(
        &self,
        node: &SplitNode,
        active: PaneId,
        path: Vec<SplitBranch>,
        tokens: RsshTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            SplitNode::Leaf(id) => self.terminal_leaf(*id, active, tokens, cx),
            SplitNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let mut first_path = path.clone();
                first_path.push(SplitBranch::First);
                let mut second_path = path.clone();
                second_path.push(SplitBranch::Second);
                let horizontal = *axis == SplitAxis::Horizontal;
                let bounds = Rc::new(Cell::<Option<Bounds<Pixels>>>::new(None));
                let measure = bounds.clone();
                let key = DividerDrag {
                    path,
                    first: first.first_pane(),
                    second: second.first_pane(),
                };
                let group = SharedString::from(format!("split-{}-{}", key.first.0, key.second.0));
                let divider = div()
                    .id(group.clone())
                    .group(group.clone())
                    .absolute()
                    .flex()
                    .justify_center()
                    .items_center()
                    .occlude()
                    .when(horizontal, |el| {
                        el.top_0()
                            .left(relative(*ratio))
                            .ml(px(-4.))
                            .w(px(8.))
                            .h_full()
                    })
                    .when(!horizontal, |el| {
                        el.left_0()
                            .top(relative(*ratio))
                            .mt(px(-4.))
                            .h(px(8.))
                            .w_full()
                    })
                    .cursor(if horizontal {
                        CursorStyle::ResizeLeftRight
                    } else {
                        CursorStyle::ResizeUpDown
                    })
                    .on_drag(key.clone(), |_, _, _, cx| cx.new(|_| DividerPreview))
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DividerDrag>, _, cx| {
                            if event.drag(cx) != &key {
                                return;
                            }
                            let Some(tab) =
                                this.active_tab.and_then(|index| this.tabs.get_mut(index))
                            else {
                                return;
                            };
                            let Some(bounds) = bounds.get() else {
                                return;
                            };
                            let position = event.event.position - bounds.origin;
                            let ratio = if horizontal {
                                position.x / bounds.size.width
                            } else {
                                position.y / bounds.size.height
                            };
                            if tab.set_ratio(&key.path, ratio) {
                                cx.notify();
                            }
                        },
                    ))
                    .child(
                        div()
                            .when(horizontal, |el| el.w(px(1.)).h_full())
                            .when(!horizontal, |el| el.h(px(1.)).w_full())
                            .bg(tokens.border_subtle)
                            .group_hover(group.clone(), |el| el.bg(tokens.accent_primary))
                            .group_drag_over::<DividerDrag>(group, |el| {
                                el.bg(tokens.accent_primary)
                            }),
                    );
                div()
                    .relative()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .when(horizontal, |el| el.flex_row())
                    .when(!horizontal, |el| el.flex_col())
                    .child(
                        canvas(
                            move |bounds, _, _| measure.set(Some(bounds)),
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .min_h_0()
                            .flex_shrink_0()
                            .when(horizontal, |el| el.w(relative(*ratio)).h_full())
                            .when(!horizontal, |el| el.h(relative(*ratio)).w_full())
                            .child(self.terminal_node(first, active, first_path, tokens, cx)),
                    )
                    .child(div().min_w_0().min_h_0().flex_1().child(self.terminal_node(
                        second,
                        active,
                        second_path,
                        tokens,
                        cx,
                    )))
                    .child(divider)
                    .into_any_element()
            }
        }
    }

    fn terminal_leaf(
        &self,
        id: PaneId,
        active: PaneId,
        tokens: RsshTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(pane) = self.panes.get(&id) else {
            return div().size_full().bg(tokens.bg_canvas).into_any_element();
        };
        let connected = pane.session.phase == ConnectionPhase::Connected;
        pane.view.update(cx, |view, cx| {
            view.set_display(
                id == active,
                connected,
                &self.settings,
                self.settings.terminal_ligatures,
                cx,
            );
        });
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .on_any_mouse_down(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                if (event.button == MouseButton::Left
                    || cfg!(target_os = "windows") && event.button == MouseButton::Right)
                    && let Some(tab) = this.active_tab.and_then(|index| this.tabs.get_mut(index))
                    && tab.focus_pane(id)
                {
                    cx.notify();
                }
            }))
            .child(pane.view.clone())
            .when(!connected, |el| {
                el.child(self.connection_overlay(id, tokens, cx))
            })
            .into_any_element()
    }

    fn connection_overlay(
        &self,
        id: PaneId,
        tokens: RsshTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pane = &self.panes[&id];
        let phase = pane.session.phase;
        let disconnected = phase == ConnectionPhase::Disconnected;
        let clone_rejected = pane.session.is_clone && pane.session.channel_open_failure.is_some();
        let steps = &pane.session.steps;
        let card = div()
            .w(px(340.))
            .max_w_full()
            .p(px(16.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .rounded(px(10.))
            .border_1()
            .border_color(tokens.border_subtle)
            .bg(tokens.bg_elevated)
            .occlude()
            .text_size(px(13.))
            .text_color(tokens.text_primary)
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(if clone_rejected {
                        "Could not clone session"
                    } else if disconnected {
                        "Session disconnected"
                    } else if pane.session.is_clone {
                        "Opening terminal on shared SSH connection"
                    } else {
                        "Connecting"
                    }),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(tokens.text_secondary)
                    .child(format!(
                        "{}@{}:{}",
                        pane.profile.username, pane.profile.host, pane.profile.port
                    )),
            );
        let card = if clone_rejected || disconnected {
            let error = if clone_rejected {
                pane.session.channel_open_failure.as_ref().map(|reason| {
                    format!(
                        "The server refused another SSH channel. {}",
                        reason.description()
                    )
                })
            } else {
                pane.session
                    .disconnect_reason()
                    .map(str::to_owned)
                    .or_else(|| {
                        pane.session
                            .transport_diagnostics()?
                            .disconnect_summary()
                            .map(|summary| summary.to_string())
                    })
                    .or_else(|| pane.session.last_error.clone())
            };
            let card = card.children(error.map(|error| {
                div()
                    .text_size(px(11.5))
                    .text_color(tokens.status_error)
                    .child(error)
            }));
            if clone_rejected {
                card.child(
                    Button::new(("connect-as-new-session", id.0))
                        .accessibility_id(format!("connect-as-new-session-{}", id.0))
                        .label("Connect as New Session")
                        .secondary()
                        .small()
                        .self_start()
                        .on_click(cx.listener(move |app, _, window, cx| {
                            app.connect_as_new_session(id, window, cx);
                        })),
                )
            } else {
                card.child(
                    div()
                        .id(("reconnect", id.0))
                        .self_start()
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(6.))
                        .bg(tokens.accent_subtle)
                        .text_color(tokens.accent_primary)
                        .hover(|el| el.bg(tokens.bg_hover))
                        .cursor_pointer()
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.reconnect(id, window, cx)),
                        )
                        .child("Reconnect"),
                )
            }
        } else if pane.session.is_clone {
            card
        } else {
            card.child(
                div().flex().flex_col().gap(px(4.)).children(
                    [
                        (ConnectionPhase::ConnectingTcp, "Open TCP connection"),
                        (ConnectionPhase::Handshaking, "Negotiate SSH"),
                        (ConnectionPhase::VerifyingHostKey, "Verify host key"),
                        (ConnectionPhase::Authenticating, "Authenticate"),
                        (ConnectionPhase::OpeningPty, "Open terminal"),
                    ]
                    .into_iter()
                    .map(|(step, label)| {
                        let color = if step == phase {
                            tokens.status_connecting
                        } else if steps.contains(&step) {
                            tokens.status_connected
                        } else {
                            tokens.text_muted
                        };
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .text_size(px(11.5))
                            .text_color(tokens.text_secondary)
                            .child(div().size(px(6.)).rounded_full().bg(color))
                            .child(label)
                    }),
                ),
            )
        };
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p(px(12.))
            .child(card)
            .into_any_element()
    }
}

#[derive(Clone, Eq, PartialEq)]
struct DividerDrag {
    path: Vec<SplitBranch>,
    first: PaneId,
    second: PaneId,
}

struct DividerPreview;

impl Render for DividerPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui_kit::IntoElement {
        div()
    }
}

struct TerminalSearch {
    input: Entity<InputState>,
    _subscription: Subscription,
    scan: Option<Task<()>>,
    case_sensitive: bool,
    regex: bool,
    matches: Vec<TerminalSearchMatch>,
    selected: usize,
    invalid: bool,
}

impl TerminalPane {
    pub(crate) fn bind_keys(cx: &mut App) {
        // GPUI's focus navigation, copy, and inspector actions run before raw key handlers.
        cx.bind_keys([
            KeyBinding::new("tab", NoAction, Some(TERMINAL_KEY_CONTEXT)),
            KeyBinding::new("shift-tab", NoAction, Some(TERMINAL_KEY_CONTEXT)),
            #[cfg(not(target_os = "macos"))]
            KeyBinding::new("ctrl-c", NoAction, Some(TERMINAL_KEY_CONTEXT)),
            #[cfg(not(target_os = "macos"))]
            KeyBinding::new("ctrl-shift-i", NoAction, Some(TERMINAL_KEY_CONTEXT)),
        ]);
    }

    pub(crate) fn new(terminal: TerminalEngine, input: PaneInput, cx: &mut Context<Self>) -> Self {
        let settings = AppSettings::default();
        Self {
            terminal,
            input,
            focus: cx.focus_handle(),
            metrics: Arc::new(Mutex::new(None)),
            active: false,
            connected: false,
            theme: settings.theme,
            font_size: settings.terminal_font_size,
            font_family: settings.terminal_font_family,
            line_height: settings.terminal_line_height,
            ligatures: false,
            selection_drag: None,
            scroll_remainder: 0.,
            marked_text: String::new(),
            marked_selection: 0..0,
            search: None,
        }
    }

    fn set_display(
        &mut self,
        active: bool,
        connected: bool,
        settings: &AppSettings,
        ligatures: bool,
        cx: &mut Context<Self>,
    ) {
        if self.active == active
            && self.connected == connected
            && self.theme == settings.theme
            && self.font_size == settings.terminal_font_size
            && self.font_family == settings.terminal_font_family
            && self.line_height == settings.terminal_line_height
            && self.ligatures == ligatures
        {
            return;
        }
        self.active = active;
        self.connected = connected;
        self.theme = settings.theme;
        self.font_size = settings.terminal_font_size;
        self.font_family.clone_from(&settings.terminal_font_family);
        self.line_height = settings.terminal_line_height;
        self.ligatures = ligatures;
        if !connected || !active {
            self.marked_text.clear();
            self.marked_selection = 0..0;
        }
        cx.notify();
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = &self.search {
            search.input.update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.focus.focus(window, cx);
        }
    }

    pub(crate) fn has_keyboard_focus(&self, window: &Window) -> bool {
        self.focus.is_focused(window)
    }

    pub(crate) fn search_focused(&self, window: &Window, cx: &App) -> bool {
        self.search
            .as_ref()
            .is_some_and(|search| search.input.read(cx).focus_handle(cx).is_focused(window))
    }

    fn copy(&self, cx: &mut Context<Self>) -> bool {
        if let Some(text) = self.terminal.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            return true;
        }
        false
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if self.connected
            && let Some(item) = cx.read_from_clipboard()
            && let Some(text) = item.text()
        {
            self.paste_text(&text, cx);
        }
    }

    fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if !text.is_empty() {
            self.send(
                format_paste(text, self.terminal.is_bracketed_paste_enabled()),
                cx,
            );
        }
    }

    fn send(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if self.connected && self.input.send_input(bytes) {
            self.terminal.scroll_to_bottom();
            self.terminal.clear_selection();
            cx.notify();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_keyboard_focus(window) {
            return;
        }
        let key = &event.keystroke;
        if is_agent_drawer_shortcut(key) {
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        let modifiers = key.modifiers;
        if !(modifiers.alt || modifiers.platform || modifiers.function) {
            let clipboard = match (modifiers.control, modifiers.shift, key.key.as_str()) {
                (true, true, "c" | "C") => Some(true),
                (true, true, "v" | "V") => Some(false),
                #[cfg(target_os = "windows")]
                (true, false, "insert") => Some(true),
                #[cfg(target_os = "windows")]
                (false, true, "insert") => Some(false),
                _ => None,
            };
            if let Some(copy) = clipboard {
                if copy {
                    self.copy(cx);
                } else {
                    self.paste(cx);
                }
                window.prevent_default();
                cx.stop_propagation();
                return;
            }
        }
        if !self.connected {
            return;
        }
        let is_tab = key.key == "tab"
            && key.modifiers.number_of_modifiers() == u8::from(key.modifiers.shift);
        // Tab and Shift+Tab are PTY controls even while composition text is displayed.
        // Let the platform commit printable text and AltGr through the input handler.
        let platform_handles_input = event.prefer_character_input
            || !self.marked_text.is_empty()
            || key
                .key_char
                .as_deref()
                .is_some_and(|text| text.chars().all(|c| !c.is_control()))
                && key.modifiers.control == key.modifiers.alt;
        if !is_tab && platform_handles_input {
            return;
        }
        if let Some(bytes) = encode_keystroke(key, self.terminal.is_app_cursor_mode()) {
            self.send(bytes, cx);
            window.prevent_default();
            cx.stop_propagation();
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        let Some(metrics) = *self.metrics.lock() else {
            return;
        };
        let (col, row) = metrics.pixel_to_cell(event.position);
        if event.modifiers.shift && self.terminal.has_selection() {
            self.terminal.update_selection(col, row);
        } else {
            let mode = match event.click_count {
                2 => SelectionType::Semantic,
                3.. => SelectionType::Lines,
                _ if event.modifiers.alt => SelectionType::Block,
                _ => SelectionType::Simple,
            };
            self.terminal.start_selection(col, row, mode);
        }
        self.selection_drag = Some(event.position);
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.selection_drag.is_some() && event.pressed_button == Some(MouseButton::Left) {
            self.selection_drag = Some(event.position);
            self.extend_selection(event.position, cx);
        }
    }

    #[cfg(target_os = "windows")]
    fn right_mouse_down(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window, cx);
        if self.terminal.is_mouse_reporting_enabled() {
            return;
        }
        if self.copy(cx) {
            self.terminal.clear_selection();
            cx.notify();
        } else {
            self.paste(cx);
        }
        window.prevent_default();
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if self
            .selection_drag
            .take()
            .is_some_and(|last| last != event.position)
        {
            self.extend_selection(event.position, cx);
        }
    }

    fn extend_selection(&self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(metrics) = *self.metrics.lock() {
            let (col, row) = metrics.pixel_to_cell(position);
            self.terminal.update_selection(col, row);
            cx.notify();
        }
    }

    fn scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let Some(metrics) = *self.metrics.lock() else {
            return;
        };
        self.scroll_remainder +=
            event.delta.pixel_delta(metrics.line_height).y / metrics.line_height;
        let lines = self.scroll_remainder as i32;
        self.scroll_remainder -= lines as f32;
        if lines != 0 {
            self.terminal.scroll_lines(lines);
            cx.notify();
        }
        cx.stop_propagation();
    }

    pub(crate) fn toggle_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_search(window, cx) {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in terminal"));
        let subscription = cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
            InputEvent::Change => this.scan_for_matches(cx),
            InputEvent::PressEnter { shift, .. } => this.step_search(*shift, cx),
            _ => {}
        });
        self.search = Some(TerminalSearch {
            input: input.clone(),
            _subscription: subscription,
            scan: None,
            case_sensitive: false,
            regex: false,
            matches: Vec::new(),
            selected: 0,
            invalid: false,
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    pub(crate) fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(search) = self.search.take() else {
            return false;
        };
        if !search.matches.is_empty() {
            self.terminal.clear_selection();
        }
        self.focus.focus(window, cx);
        cx.notify();
        true
    }

    fn scan_for_matches(&mut self, cx: &mut Context<Self>) {
        let Some(search) = &mut self.search else {
            return;
        };
        let query = search.input.read(cx).value().to_string();
        let terminal = self.terminal.clone();
        let case_sensitive = search.case_sensitive;
        let regex = search.regex;
        let background = cx.background_executor().clone();
        search.scan = Some(cx.spawn(async move |this, cx| {
            background.timer(Duration::from_millis(80)).await;
            let matches = background
                .spawn(async move { terminal.search_matches(&query, case_sensitive, regex) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(search) = &mut this.search else {
                    return;
                };
                if !search.matches.is_empty() {
                    this.terminal.clear_selection();
                }
                search.invalid = matches.is_err();
                search.matches = matches.unwrap_or_default();
                search.selected = search.matches.len().saturating_sub(1);
                if let Some(matched) = search.matches.get(search.selected) {
                    this.terminal.reveal_match(matched);
                }
                cx.notify();
            });
        }));
    }

    fn step_search(&mut self, back: bool, cx: &mut Context<Self>) {
        let Some(search) = &mut self.search else {
            return;
        };
        let count = search.matches.len();
        if count == 0 {
            return;
        }
        search.selected = (search.selected + if back { count - 1 } else { 1 }) % count;
        self.terminal.reveal_match(&search.matches[search.selected]);
        cx.notify();
    }

    fn search_overlay(&self, tokens: RsshTokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.active {
            return None;
        }
        let search = self.search.as_ref()?;
        let count = search.matches.len();
        let label = if search.invalid {
            "Invalid regex".to_owned()
        } else {
            format!(
                "{} / {count}",
                if count == 0 { 0 } else { search.selected + 1 }
            )
        };
        let search_action = |id, title, selected| {
            div()
                .id(id)
                .px(px(6.))
                .py(px(2.))
                .rounded(px(6.))
                .cursor_pointer()
                .when(selected, |el| {
                    el.bg(tokens.accent_subtle)
                        .text_color(tokens.accent_primary)
                })
                .hover(|el| el.bg(tokens.bg_hover))
                .child(title)
        };
        Some(
            div()
                .absolute()
                .top(px(10.))
                .right(px(12.))
                .max_w_full()
                .flex()
                .items_center()
                .gap(px(4.))
                .px(px(4.))
                .py(px(2.))
                .rounded(px(10.))
                .border_1()
                .border_color(tokens.border_subtle)
                .bg(tokens.bg_elevated)
                .text_color(tokens.text_secondary)
                .text_size(px(11.5))
                .occlude()
                .child(
                    div()
                        .w(px(156.))
                        .min_w(px(48.))
                        .child(Input::new(&search.input).appearance(false)),
                )
                .child(div().px(px(4.)).flex_shrink_0().child(label))
                .child(
                    search_action("search-case", "Aa", search.case_sensitive).on_click(
                        cx.listener(|this, _, _, cx| {
                            if let Some(search) = &mut this.search {
                                search.case_sensitive = !search.case_sensitive;
                            }
                            this.scan_for_matches(cx);
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    search_action("search-regex", ".*", search.regex).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(search) = &mut this.search {
                                search.regex = !search.regex;
                            }
                            this.scan_for_matches(cx);
                            cx.notify();
                        },
                    )),
                )
                .child(
                    search_action("search-previous", "↑", false)
                        .on_click(cx.listener(|this, _, _, cx| this.step_search(true, cx))),
                )
                .child(
                    search_action("search-next", "↓", false)
                        .on_click(cx.listener(|this, _, _, cx| this.step_search(false, cx))),
                )
                .child(
                    search_action("search-close", "×", false).on_click(cx.listener(
                        |this, _, window, cx| {
                            this.close_search(window, cx);
                        },
                    )),
                )
                .into_any_element(),
        )
    }
}

impl Render for TerminalPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui_kit::IntoElement {
        let tokens = RsshTokens::new(self.theme);
        let palette = match self.theme {
            ThemeChoice::ObsidianSlate => TerminalPalette::obsidian_slate(),
            ThemeChoice::PorcelainMist => TerminalPalette::porcelain_mist(),
        };
        let input = self.input.clone();
        let terminal = self.terminal.clone();
        let metrics = self.metrics.clone();
        let focus = self.focus.clone();
        let entity = cx.entity();
        let marked_text = SharedString::new(&self.marked_text);
        let font_size = px(self.font_size);
        let composition_font = font(self.font_family.clone());
        let input_layer = canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx);
                if !marked_text.is_empty()
                    && focus.is_focused(window)
                    && let Some(anchor) = cursor_bounds(&terminal, &metrics)
                {
                    let text = window.text_system().shape_line(
                        marked_text.clone(),
                        font_size,
                        &[TextRun {
                            len: marked_text.len(),
                            font: composition_font,
                            color: tokens.text_primary,
                            ..TextRun::default()
                        }],
                        None,
                    );
                    window.paint_quad(fill(
                        Bounds::new(anchor.origin, size(text.width, anchor.size.height)),
                        tokens.bg_elevated,
                    ));
                    window.paint_quad(fill(
                        Bounds::new(
                            point(anchor.origin.x, anchor.bottom() - px(1.)),
                            size(text.width, px(1.)),
                        ),
                        tokens.accent_primary,
                    ));
                    let _ = text.paint(
                        anchor.origin,
                        anchor.size.height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        let interaction = div()
            .relative()
            .size_full()
            .track_focus(&self.focus)
            .key_context(TERMINAL_KEY_CONTEXT)
            .cursor(CursorStyle::IBeam)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event, _, cx| this.mouse_up(event, cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event, _, cx| this.mouse_up(event, cx)),
            )
            .on_mouse_move(cx.listener(|this, event, _, cx| this.mouse_move(event, cx)))
            .on_scroll(cx.listener(|this, event, _, cx| this.scroll(event, cx)))
            .child(
                TerminalElement::new(self.terminal.clone())
                    .palette(palette)
                    .font_size(font_size)
                    .font_family(self.font_family.clone())
                    .line_height(self.line_height)
                    .ligatures(self.ligatures)
                    .focused(self.active)
                    .track_metrics(self.metrics.clone())
                    .on_resize(Arc::new(move |cols, rows| input.resize(cols, rows))),
            )
            .when(self.connected, |el| el.child(input_layer));
        #[cfg(target_os = "windows")]
        let interaction =
            interaction.on_mouse_down(MouseButton::Right, cx.listener(Self::right_mouse_down));
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(interaction)
            .children(self.search_overlay(tokens, cx))
    }
}

fn cursor_bounds(
    terminal: &TerminalEngine,
    metrics: &Mutex<Option<TerminalMetrics>>,
) -> Option<Bounds<Pixels>> {
    let metrics = (*metrics.lock())?;
    let cursor = terminal.snapshot().cursor?;
    Some(Bounds::new(
        point(
            metrics.origin_x + metrics.cell_width * cursor.col,
            metrics.origin_y + metrics.line_height * cursor.row,
        ),
        size(metrics.cell_width, metrics.line_height),
    ))
}

impl EntityInputHandler for TerminalPane {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<_> = self.marked_text.encode_utf16().collect();
        let start = range.start.min(units.len());
        let end = range.end.clamp(start, units.len());
        *adjusted_range = Some(start..end);
        Some(String::from_utf16_lossy(&units[start..end]))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.marked_selection.clone(),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.marked_text.is_empty()).then(|| 0..self.marked_text.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked_text.clear();
        self.marked_selection = 0..0;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.unmark_text(window, cx);
        if !text.is_empty() {
            self.send(text.as_bytes().to_vec(), cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text.clear();
        self.marked_text.push_str(text);
        let end = text.encode_utf16().count();
        self.marked_selection = selected.unwrap_or(end..end);
        cx.notify();
    }

    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text(&text, cx);
        }
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(cursor_bounds(&self.terminal, &self.metrics).unwrap_or(bounds))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests;

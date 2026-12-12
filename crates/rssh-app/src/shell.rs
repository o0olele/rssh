use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gpui_kit::base::{A11yDisabledExt as _, POPUP_PRIORITY};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, TitleBar};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AppContext as _, Context, Div, ElementId, Entity, FocusHandle,
    Focusable as _, FontFeatures, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    Keystroke, MouseButton, MouseDownEvent, ParentElement as _, Pixels, Point, Render, Role,
    ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, anchored, deferred, div, px, relative, rgb,
};
use rssh_acp::AcpSessionState;
use rssh_config::{DEFAULT_RECENT_SESSIONS_LIMIT, SessionProfile};
use rssh_ssh::ConnectionPhase;
use rssh_zmodem::{TransferDirection, TransferId, TransferProgress, TransferStatus};

use crate::{
    AppView,
    agent_session::{AgentEntry, ApprovalStatus},
    layout::{PaneId, SplitAxis},
    theme::RsshTokens,
};

const RAIL_MIN_WIDTH: f32 = 200.;
const RAIL_MAX_WIDTH: f32 = 340.;
static TABULAR_NUMBERS: LazyLock<FontFeatures> =
    LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".into(), 1)])));

pub struct ShellState {
    rail_search: Entity<InputState>,
    pub(crate) compact: bool,
    pub(crate) rail_popup: bool,
    pub(crate) rail_previous_focus: Option<FocusHandle>,
    pub quick: Entity<InputState>,
    collapsed_groups: HashSet<Option<String>>,
    pub(crate) rail_drag_start: Option<(Pixels, f32)>,
    pub(crate) tab_scroll: ScrollHandle,
    selected_tab_pane: Option<PaneId>,
    tab_menu: Option<SessionTabMenu>,
    tab_menu_focus: FocusHandle,
    hud_fill: Option<HudFill>,
    subscriptions: Vec<Subscription>,
}

impl ShellState {
    pub(crate) fn rail_search_focus(&self, cx: &gpui_kit::App) -> gpui_kit::FocusHandle {
        self.rail_search.read(cx).focus_handle(cx)
    }

    pub fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        let tab_menu_focus = cx.focus_handle();
        let tab_menu_blur = cx.on_blur(&tab_menu_focus, window, |app, window, cx| {
            app.dismiss_session_tab_menu(window, cx);
        });
        Self {
            compact: false,
            rail_popup: false,
            rail_previous_focus: None,
            rail_search: cx.new(|cx| InputState::new(window, cx).placeholder("Search sessions")),
            quick: cx.new(|cx| InputState::new(window, cx).placeholder("user@host -p 22")),
            collapsed_groups: HashSet::new(),
            rail_drag_start: None,
            tab_scroll: ScrollHandle::new(),
            selected_tab_pane: None,
            tab_menu: None,
            tab_menu_focus,
            hud_fill: None,
            subscriptions: vec![tab_menu_blur],
        }
    }

    pub fn install(&mut self, window: &Window, cx: &mut Context<AppView>) {
        self.subscriptions.extend([
            cx.subscribe_in(&self.rail_search, window, |_, _, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&self.quick, window, |app, input, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let target = input.read(cx).value();
                    if !target.trim().is_empty() {
                        app.quick_connect(&target, window, cx);
                    }
                }
            }),
        ]);
    }
}

struct SessionTabMenu {
    source: PaneId,
    position: Point<Pixels>,
    previous_focus: Option<FocusHandle>,
    selected: Option<usize>,
}

#[derive(Clone, Copy)]
enum SessionTabAction {
    Clone(Option<SplitAxis>),
    Close,
}

const SESSION_TAB_ITEMS: [(&str, IconName, SessionTabAction); 4] = [
    (
        "Clone Session",
        IconName::Copy,
        SessionTabAction::Clone(None),
    ),
    (
        "Clone into Split Right",
        IconName::PanelRight,
        SessionTabAction::Clone(Some(SplitAxis::Horizontal)),
    ),
    (
        "Clone into Split Down",
        IconName::PanelBottom,
        SessionTabAction::Clone(Some(SplitAxis::Vertical)),
    ),
    ("Close Tab", IconName::Close, SessionTabAction::Close),
];

struct RailDrag;

struct RailDragGhost;

#[derive(Clone, Copy)]
struct HudFill {
    transfer: TransferId,
    file_index: usize,
    from: f32,
    to: f32,
}

impl Render for RailDragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl AppView {
    pub(crate) fn next_instance(&self, name: &str) -> usize {
        self.panes
            .values()
            .filter(|pane| pane.profile.name == name)
            .map(|pane| pane.instance)
            .max()
            .unwrap_or(0)
            + 1
    }

    fn pane_suffix(&self, id: PaneId) -> Option<String> {
        let pane = self.panes.get(&id)?;
        self.panes
            .iter()
            .any(|(&other, p)| other != id && p.profile.name == pane.profile.name)
            .then(|| format!("· {}", pane.instance))
    }

    pub(crate) fn pane_label(&self, id: PaneId) -> String {
        let name = self
            .panes
            .get(&id)
            .map_or("SSH", |pane| pane.profile.name.as_str());
        match self.pane_suffix(id) {
            Some(suffix) => format!("{name} {suffix}"),
            None => name.to_owned(),
        }
    }

    pub(crate) fn session_rail_width(&self) -> f32 {
        self.settings
            .sidebar_width
            .clamp(RAIL_MIN_WIDTH, RAIL_MAX_WIDTH)
    }

    pub fn render_title_bar(&mut self, _: &mut Window, cx: &mut Context<Self>) -> TitleBar {
        let t = RsshTokens::new(self.settings.theme);
        let active_pane = self.active_pane();
        if self.shell.selected_tab_pane != active_pane {
            self.shell.selected_tab_pane = active_pane;
            if let Some(index) = self.active_tab {
                self.shell.tab_scroll.scroll_to_item(index);
            }
        }
        let sidebar_icon = if self.rail_visible() {
            IconName::PanelLeftClose
        } else {
            IconName::PanelLeftOpen
        };

        TitleBar::new().h(px(38.)).bg(t.bg_app).child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .flex_1()
                .h_full()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("RSSH"),
                        )
                        .child(
                            icon_button("sidebar-toggle", sidebar_icon, t)
                                .occlude()
                                .tooltip(|window, cx| {
                                    Tooltip::new("Toggle session rail · Ctrl+B").build(window, cx)
                                })
                                .on_click(cx.listener(|app, _, window, cx| {
                                    app.toggle_sidebar(window, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .id("workspace-tabs")
                        .role(Role::TabList)
                        .aria_label("SSH sessions")
                        .flex()
                        .items_center()
                        .flex_1()
                        .min_w_0()
                        .gap(px(4.))
                        .overflow_x_scroll()
                        .track_scroll(&self.shell.tab_scroll)
                        .children(self.tabs.iter().enumerate().map(|(index, tab)| {
                            let source = tab.active;
                            let pane = &self.panes[&source];
                            let label = self.pane_label(source);
                            let phase = Some(pane.session.phase);
                            let details = format!(
                                "{label} · {} · {}",
                                endpoint(&pane.profile, true),
                                phase_label(phase)
                            );
                            let transfer = tab
                                .root
                                .panes()
                                .into_iter()
                                .find_map(|id| self.pane_transfer(id));
                            let is_active = self.active_tab == Some(index);
                            div()
                                .id(("tab", tab.active.0))
                                .role(Role::Tab)
                                .aria_label(label)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(details.clone()).build(window, cx)
                                })
                                .aria_selected(is_active)
                                .group("workspace-tab")
                                .occlude()
                                .flex()
                                .items_center()
                                .gap(px(7.))
                                .h(px(28.))
                                .max_w(px(200.))
                                .flex_shrink_0()
                                .pl_2()
                                .pr(px(4.))
                                .rounded(px(6.))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if is_active {
                                    t.text_primary
                                } else {
                                    t.text_secondary
                                })
                                .when(is_active, |el| el.bg(t.bg_active))
                                .when(!is_active, |el| el.hover(move |el| el.bg(t.bg_hover)))
                                .cursor_pointer()
                                .on_click(cx.listener(move |app, _, window, cx| {
                                    app.select_tab(index, window, cx);
                                }))
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                                        app.open_session_tab_menu(
                                            source,
                                            event.position,
                                            window,
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    }),
                                )
                                .child(status_dot(phase_color(t, phase)))
                                .child(div().min_w_0().truncate().child(pane.profile.name.clone()))
                                .when_some(self.pane_suffix(source), |el, suffix| {
                                    el.child(div().flex_shrink_0().child(suffix))
                                })
                                .when_some(transfer, |el, progress| {
                                    el.child(icon(
                                        transfer_icon(progress.direction),
                                        12.,
                                        t.status_transfer,
                                    ))
                                })
                                .child(
                                    icon_button("close-tab", IconName::Close, t)
                                        .size(px(20.))
                                        .invisible()
                                        .group_hover("workspace-tab", |el| el.visible())
                                        .tooltip(|window, cx| {
                                            Tooltip::new("Close tab").build(window, cx)
                                        })
                                        .on_click(cx.listener(move |app, _, window, cx| {
                                            cx.stop_propagation();
                                            app.close_tab(index, window, cx);
                                        })),
                                )
                        })),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .pr(px(4.))
                        .flex_shrink_0()
                        .child(
                            icon_button("quick-connect", IconName::Plus, t)
                                .occlude()
                                .tooltip(|window, cx| {
                                    Tooltip::new("Quick Connect · Ctrl+Shift+T").build(window, cx)
                                })
                                .on_click(cx.listener(|app, _, window, cx| {
                                    app.open_quick(window, cx);
                                })),
                        )
                        .child(
                            capsule("command-palette", t)
                                .occlude()
                                .tooltip(|window, cx| {
                                    Tooltip::new("Command Palette").build(window, cx)
                                })
                                .h(px(24.))
                                .bg(t.bg_elevated)
                                .border_1()
                                .border_color(t.border_subtle)
                                .rounded(px(6.))
                                .text_size(px(11.5))
                                .text_color(t.text_muted)
                                .child("Ctrl+K")
                                .on_click(cx.listener(|app, _, window, cx| {
                                    app.open_palette(window, cx);
                                })),
                        )
                        .child(self.titlebar_agent_button(t, cx)),
                )
                .children(self.render_session_tab_menu(t, cx)),
        )
    }

    fn open_session_tab_menu(
        &mut self,
        source: PaneId,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_focus = self
            .shell
            .tab_menu
            .take()
            .map_or_else(|| window.focused(cx), |menu| menu.previous_focus);
        self.shell.tab_menu = Some(SessionTabMenu {
            source,
            position,
            previous_focus,
            selected: None,
        });
        self.shell.tab_menu_focus.focus(window, cx);
        cx.notify();
    }

    fn dismiss_session_tab_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.shell.tab_menu.take() else {
            return;
        };
        if self.shell.tab_menu_focus.is_focused(window) {
            if let Some(previous_focus) = menu.previous_focus {
                previous_focus.focus(window, cx);
            } else {
                window.blur(cx);
            }
        }
        cx.notify();
    }

    fn can_clone_tab_menu_source(&self, source: PaneId) -> bool {
        self.panes
            .get(&source)
            .and_then(|pane| pane.session.transport())
            .is_some()
    }

    fn activate_session_tab_item(
        &mut self,
        item: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.shell.tab_menu.as_ref().map(|menu| menu.source) else {
            return;
        };
        let action = SESSION_TAB_ITEMS[item].2;
        if matches!(action, SessionTabAction::Clone(_)) && !self.can_clone_tab_menu_source(source) {
            return;
        }
        self.dismiss_session_tab_menu(window, cx);
        match action {
            SessionTabAction::Clone(axis) => {
                self.clone_pane(source, axis, window, cx);
            }
            SessionTabAction::Close => {
                if let Some(index) = self.tab_containing(source) {
                    self.close_tab(index, window, cx);
                }
            }
        }
    }

    pub(crate) fn handle_session_tab_menu_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(menu) = self.shell.tab_menu.as_ref() else {
            return false;
        };
        let modifiers = keystroke.modifiers;
        if modifiers.number_of_modifiers() != 0 {
            return false;
        }
        match keystroke.key.as_str() {
            "up" | "down" => {
                let last = SESSION_TAB_ITEMS.len() - 1;
                let next = match (
                    self.can_clone_tab_menu_source(menu.source),
                    keystroke.key.as_str(),
                    menu.selected,
                ) {
                    (false, _, _) | (_, "up", None | Some(0)) => last,
                    (_, "up", Some(index)) => index - 1,
                    (_, _, Some(index)) => (index + 1) % SESSION_TAB_ITEMS.len(),
                    (_, _, None) => 0,
                };
                if let Some(menu) = self.shell.tab_menu.as_mut() {
                    menu.selected = Some(next);
                    cx.notify();
                }
            }
            "enter" => {
                if let Some(item) = menu.selected {
                    self.activate_session_tab_item(item, window, cx);
                }
            }
            "escape" => self.dismiss_session_tab_menu(window, cx),
            _ => return false,
        }
        true
    }

    fn render_session_tab_menu(
        &self,
        t: RsshTokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let menu = self.shell.tab_menu.as_ref()?;
        let pane = self.panes.get(&menu.source)?;
        let phase = pane.session.phase;
        let can_clone = self.can_clone_tab_menu_source(menu.source);
        let mut popup = div()
            .id("session-tab-menu")
            .role(Role::Menu)
            .aria_label("Session tab")
            .track_focus(&self.shell.tab_menu_focus)
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|app, _, window, cx| {
                app.dismiss_session_tab_menu(window, cx);
            }))
            .flex()
            .flex_col()
            .min_w(px(220.))
            .max_w(px(280.))
            .rounded(px(10.))
            .p(px(5.))
            .gap(px(2.))
            .bg(t.bg_elevated)
            .border_1()
            .border_color(t.border_subtle_solid)
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .py(px(4.))
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_muted)
                    .child(status_dot(phase_color(t, Some(phase))))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(self.pane_label(menu.source)),
                    )
                    .when(phase == ConnectionPhase::Disconnected, |el| {
                        el.child(div().flex_shrink_0().child("Offline"))
                    }),
            )
            .child(session_tab_menu_separator(t));

        for (index, (label, name, action)) in SESSION_TAB_ITEMS.into_iter().enumerate() {
            let danger = matches!(action, SessionTabAction::Close);
            if danger {
                popup = popup.child(session_tab_menu_separator(t));
            }
            let disabled = !danger && !can_clone;
            let selected = !disabled && menu.selected == Some(index);
            let text = match (disabled, selected, danger) {
                (true, _, _) => t.text_muted,
                (_, true, true) => t.status_error,
                (_, true, false) => t.text_primary,
                _ => t.text_secondary,
            };
            popup = popup.child(
                div()
                    .id(label)
                    .role(Role::MenuItem)
                    .aria_label(label)
                    .aria_position_in_set(index + 1)
                    .aria_size_of_set(SESSION_TAB_ITEMS.len())
                    .aria_selected(selected)
                    .when(selected, |el| {
                        el.aria_active_descendant().bg(if danger {
                            t.status_error.opacity(0.12)
                        } else {
                            t.bg_hover
                        })
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(text)
                    .child(icon(name, 14., text))
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .when(index == 0, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.))
                                .text_color(t.text_muted)
                                .font_features((*TABULAR_NUMBERS).clone())
                                .child("Ctrl+Shift+N"),
                        )
                    })
                    .when(!disabled, |el| {
                        el.cursor_pointer()
                            .on_hover(cx.listener(move |app, hovered, window, cx| {
                                let Some(menu) = app.shell.tab_menu.as_mut() else {
                                    return;
                                };
                                if *hovered {
                                    menu.selected = Some(index);
                                } else if menu.selected == Some(index)
                                    && !window.last_input_was_keyboard()
                                {
                                    menu.selected = None;
                                } else {
                                    return;
                                }
                                cx.notify();
                            }))
                            .on_click(cx.listener(move |app, _, window, cx| {
                                app.activate_session_tab_item(index, window, cx);
                                cx.stop_propagation();
                            }))
                    })
                    .a11y_disabled(disabled),
            );
        }

        Some(
            deferred(
                anchored()
                    .position(menu.position)
                    .snap_to_window_with_margin(px(8.))
                    .child(popup),
            )
            .with_priority(POPUP_PRIORITY),
        )
    }

    fn titlebar_agent_button(&self, t: RsshTokens, cx: &mut Context<Self>) -> Stateful<Div> {
        let open = self.agent.open;
        let running = matches!(
            self.agent.state,
            AcpSessionState::Starting | AcpSessionState::Running
        );
        let pending = self
            .agent
            .entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry,
                    AgentEntry::Approval {
                        status: ApprovalStatus::Pending,
                        ..
                    }
                )
            })
            .count();
        let approval_label = (pending > 0).then(|| {
            let noun = if pending == 1 {
                "approval"
            } else {
                "approvals"
            };
            format!("{pending} pending {noun}")
        });
        let mut tooltip = String::from("Toggle Agent Drawer · Ctrl+Shift+A");
        if let Some(label) = approval_label.as_deref() {
            tooltip.push_str(" · ");
            tooltip.push_str(label);
        }

        div()
            .id("titlebar-agent-drawer-toggle")
            .accessibility_id("titlebar-agent-drawer-toggle")
            .role(Role::Button)
            .aria_label("Toggle Agent Drawer")
            .aria_expanded(open)
            .aria_keyshortcuts("Control+Shift+A")
            .focusable()
            .occlude()
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap(px(5.))
            .h(px(24.))
            .px(px(8.))
            .rounded(px(6.))
            .border_1()
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .when(open, |el| {
                el.bg(t.accent_subtle)
                    .border_color(t.accent_primary.opacity(0.35))
                    .text_color(t.accent_primary)
            })
            .when(!open, |el| {
                el.bg(t.bg_elevated)
                    .border_color(t.border_subtle)
                    .text_color(t.text_secondary)
                    .hover(move |el| el.bg(t.bg_hover).text_color(t.text_primary))
                    .active(move |el| el.bg(t.bg_active).text_color(t.text_primary))
            })
            .child(Icon::new(IconName::Bot).with_size(px(13.)))
            .child("Agent")
            .when_some(approval_label, |el, label| {
                el.child(
                    div()
                        .id("titlebar-agent-approvals")
                        .role(Role::Status)
                        .aria_label(label)
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(14.))
                        .min_w(px(14.))
                        .px(px(4.))
                        .rounded_full()
                        .bg(t.status_connecting)
                        .text_color(t.status_foreground)
                        .text_size(px(10.))
                        .font_features((*TABULAR_NUMBERS).clone())
                        .child(pending.to_string()),
                )
            })
            .when(pending == 0 && running, |el| {
                el.child(
                    status_dot(t.accent_primary)
                        .id("titlebar-agent-running")
                        .role(Role::Status)
                        .aria_label("Agent running"),
                )
            })
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .on_click(cx.listener(|app, _, window, cx| app.toggle_agent_drawer(window, cx)))
    }

    pub fn render_rail(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Div {
        let t = RsshTokens::new(self.settings.theme);
        let query = self.shell.rail_search.read(cx).value();
        let filtering = !query.trim().is_empty();
        let mono = cx.theme().mono_font_family.clone();
        let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for profile in &self.profiles {
            if !filtering || matches_profile(&query, profile) {
                groups
                    .entry(profile.group.clone())
                    .or_default()
                    .push(profile);
            }
        }
        let recent = recent_profiles(&self.profiles);
        let connected: HashSet<_> = self
            .panes
            .values()
            .filter(|pane| pane.session.phase == ConnectionPhase::Connected)
            .map(|pane| pane.profile.id)
            .collect();
        let row = |profile: &SessionProfile| {
            self.session_row(profile, connected.contains(&profile.id), &mono, t, cx)
        };
        let mut rows = div().flex().flex_col().gap(px(2.));
        if !filtering && !recent.is_empty() {
            rows = rows.child(
                div()
                    .id("rail-recent")
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(group_label("Recent", t))
                    .children(recent.into_iter().map(row)),
            );
        }
        if filtering && groups.is_empty() {
            rows = rows.child(
                div()
                    .px_2()
                    .py_2()
                    .text_size(px(12.))
                    .text_color(t.text_secondary)
                    .child("No matching sessions"),
            );
        }
        for (group, mut sessions) in groups {
            sessions.sort_by_cached_key(|profile| profile.name.to_lowercase());
            let collapsed = !filtering && self.shell.collapsed_groups.contains(&group);
            let label = group.as_deref().unwrap_or("Sessions");
            let button_group = group.clone();
            rows = rows.child(
                div()
                    .id(SharedString::from(format!("rail-group:{group:?}")))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .id("toggle-group")
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(move |el| el.bg(t.bg_hover))
                            .on_click(cx.listener(move |app, _, _, cx| {
                                if !app.shell.collapsed_groups.remove(&button_group) {
                                    app.shell.collapsed_groups.insert(button_group.clone());
                                }
                                cx.notify();
                            }))
                            .child(icon(
                                if collapsed {
                                    IconName::ChevronRight
                                } else {
                                    IconName::ChevronDown
                                },
                                12.,
                                t.text_secondary,
                            ))
                            .child(group_label(label, t).px_0()),
                    )
                    .when(!collapsed, |el| el.children(sessions.into_iter().map(row))),
            );
        }

        let width = self.session_rail_width();
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(width))
            .h_full()
            .bg(t.bg_sidebar)
            .border_r_1()
            .border_color(t.border_subtle)
            .child(
                div()
                    .flex()
                    .gap_1()
                    .items_center()
                    .p_2()
                    .flex_shrink_0()
                    .child(
                        Input::new(&self.shell.rail_search)
                            .small()
                            .aria_label("Search sessions")
                            .h(px(28.))
                            .flex_1()
                            .min_w_0()
                            .bg(t.bg_app)
                            .border_color(t.border_subtle)
                            .prefix(icon(IconName::Search, 13., t.text_muted))
                            .cleanable(true),
                    )
                    .child(
                        icon_button("new-session", IconName::Plus, t)
                            .tooltip(|window, cx| Tooltip::new("New Session").build(window, cx))
                            .on_click(cx.listener(|app, _, window, cx| {
                                app.edit_session(None, window, cx);
                            })),
                    )
                    .child(
                        icon_button("import-openssh", IconName::FolderOpen, t)
                            .tooltip(|window, cx| {
                                Tooltip::new("Import from ~/.ssh/config").build(window, cx)
                            })
                            .on_click(cx.listener(|app, _, window, cx| {
                                app.import_openssh(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id("rail-session-list")
                    .min_h_0()
                    .flex_1()
                    .overflow_y_scroll()
                    .px_2()
                    .child(rows),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .px_2()
                    .py_1()
                    .flex_shrink_0()
                    .child(
                        capsule("settings", t)
                            .child(icon(IconName::Settings, 14., t.text_secondary))
                            .child("Settings")
                            .on_click(cx.listener(|app, _, window, cx| {
                                app.open_settings(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id("rail-resizer")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right_0()
                    .w(px(5.))
                    .flex()
                    .justify_end()
                    .cursor_col_resize()
                    .group("rail-resizer")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |app, event: &gpui_kit::MouseDownEvent, _, _| {
                            app.shell.rail_drag_start = Some((event.position.x, width));
                        }),
                    )
                    .on_drag(RailDrag, |_, _, _, cx| cx.new(|_| RailDragGhost))
                    .on_drag_move(cx.listener(
                        move |app, event: &gpui_kit::DragMoveEvent<RailDrag>, _, cx| {
                            let Some((start_x, start_width)) = app.shell.rail_drag_start else {
                                return;
                            };
                            let width = (start_width + f32::from(event.event.position.x - start_x))
                                .clamp(RAIL_MIN_WIDTH, RAIL_MAX_WIDTH);
                            if app.settings.sidebar_width != width {
                                app.settings.sidebar_width = width;
                                cx.notify();
                            }
                        },
                    ))
                    .capture_any_mouse_up(cx.listener(
                        |app, event: &gpui_kit::MouseUpEvent, _, cx| {
                            if event.button == MouseButton::Left
                                && let Some((_, old_width)) = app.shell.rail_drag_start.take()
                            {
                                if app.settings.sidebar_width != old_width {
                                    app.save_settings(cx);
                                }
                                cx.notify();
                            }
                        },
                    ))
                    .child(
                        div()
                            .w(px(1.))
                            .h_full()
                            .when(
                                self.shell.rail_drag_start.is_some() && cx.has_active_drag(),
                                |el| el.bg(t.accent_primary),
                            )
                            .group_hover("rail-resizer", move |el| el.bg(t.accent_primary)),
                    ),
            )
    }

    fn session_row(
        &self,
        profile: &SessionProfile,
        connected: bool,
        mono: &SharedString,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let connect = profile.clone();
        let edit = profile.clone();
        let delete = profile.clone();
        let group = "rail-session";
        let selected = self
            .active_pane()
            .and_then(|id| self.panes.get(&id))
            .is_some_and(|pane| pane.profile.id == profile.id);

        div()
            .id(SharedString::from(profile.id.to_string()))
            .group(group)
            .relative()
            .flex()
            .items_center()
            .gap_1()
            .px(px(10.))
            .py(px(6.))
            .rounded(px(6.))
            .cursor_pointer()
            .when(selected, |el| el.bg(t.bg_active))
            .hover(move |el| el.bg(t.bg_hover))
            .on_click(
                cx.listener(move |app, event: &gpui_kit::ClickEvent, window, cx| {
                    // Connect on the first click of either a single or a double-click.
                    if event.click_count() < 2 {
                        app.connect_profile(connect.clone(), window, cx);
                    }
                }),
            )
            .when_some(
                profile.color_tag.as_deref().and_then(profile_color),
                |el, color| {
                    el.child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(6.))
                            .bottom(px(6.))
                            .w(px(2.))
                            .rounded_full()
                            .bg(color),
                    )
                },
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(13.))
                                    .truncate()
                                    .child(profile.name.clone()),
                            )
                            .when(connected, |el| el.child(status_dot(t.status_connected))),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.5))
                            .text_color(t.text_secondary)
                            .truncate()
                            .child(endpoint(profile, true)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .invisible()
                    .group_hover(group, |el| el.visible())
                    .child(
                        icon_button("edit-session", IconName::Settings2, t)
                            .size(px(20.))
                            .tooltip(|window, cx| Tooltip::new("Edit Session").build(window, cx))
                            .on_click(cx.listener(move |app, _, window, cx| {
                                cx.stop_propagation();
                                app.edit_session(Some(edit.clone()), window, cx);
                            })),
                    )
                    .child(
                        icon_button("delete-session", IconName::Delete, t)
                            .size(px(20.))
                            .tooltip(|window, cx| Tooltip::new("Delete Session").build(window, cx))
                            .on_click(cx.listener(move |app, _, window, cx| {
                                cx.stop_propagation();
                                app.delete_session(delete.clone(), window, cx);
                            })),
                    ),
            )
    }

    pub fn render_launchpad(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Div {
        let t = RsshTokens::new(self.settings.theme);
        let mono = cx.theme().mono_font_family.clone();
        let on_accent = cx.theme().primary_foreground;
        let recent = recent_profiles(self.profiles.iter().chain(&self.recent_quick));

        div()
            .flex()
            .items_center()
            .justify_center()
            .size_full()
            .px(px(12.))
            .py(px(10.))
            .bg(t.bg_canvas)
            .child(
                div()
                    .w_full()
                    .max_w(px(560.))
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(icon(IconName::SquareTerminal, 20., t.accent_primary))
                                    .child(
                                        div()
                                            .text_size(px(18.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("Quick Connect"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(t.text_muted)
                                    .child("Quiet precision SSH workspace with native ZMODEM"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Input::new(&self.shell.quick)
                                    .aria_label("SSH destination")
                                    .flex_1()
                                    .min_w_0()
                                    .bg(t.bg_elevated)
                                    .border_color(t.border_subtle_solid)
                                    .font_family(mono.clone()),
                            )
                            .child(
                                div()
                                    .id("launch-connect")
                                    .flex()
                                    .items_center()
                                    .px_3()
                                    .h(px(32.))
                                    .rounded(px(6.))
                                    .bg(t.accent_primary)
                                    .text_color(on_accent)
                                    .font_weight(FontWeight::MEDIUM)
                                    .cursor_pointer()
                                    .hover(move |el| el.bg(t.accent_hover))
                                    .child("Connect")
                                    .on_click(cx.listener(|app, _, window, cx| {
                                        let target = app.shell.quick.read(cx).value();
                                        if target.trim().is_empty() {
                                            app.shell
                                                .quick
                                                .read(cx)
                                                .focus_handle(cx)
                                                .focus(window, cx);
                                        } else {
                                            app.quick_connect(&target, window, cx);
                                        }
                                    })),
                            ),
                    )
                    .when(!recent.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(group_label("Recent connections", t).px_0())
                                .child(div().grid().grid_cols(3).gap_2().children(
                                    recent.iter().map(|profile| {
                                        let profile = (*profile).clone();
                                        div()
                                            .id(SharedString::from(profile.id.to_string()))
                                            .flex()
                                            .flex_col()
                                            .min_w_0()
                                            .gap_1()
                                            .px(px(10.))
                                            .py_2()
                                            .rounded(px(6.))
                                            .bg(t.bg_elevated)
                                            .border_1()
                                            .border_color(t.border_subtle)
                                            .cursor_pointer()
                                            .hover(move |el| el.bg(t.bg_hover))
                                            .child(div().truncate().child(profile.name.clone()))
                                            .child(
                                                div()
                                                    .font_family(mono.clone())
                                                    .text_size(px(11.5))
                                                    .text_color(t.text_secondary)
                                                    .truncate()
                                                    .child(endpoint(&profile, true)),
                                            )
                                            .on_click(cx.listener(move |app, _, window, cx| {
                                                app.connect_profile(profile.clone(), window, cx);
                                            }))
                                    }),
                                )),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        capsule("launch-import", t)
                                            .child(icon(IconName::FolderOpen, 14., t.text_secondary))
                                            .child("Import from ~/.ssh/config")
                                            .on_click(cx.listener(|app, _, window, cx| {
                                                app.import_openssh(window, cx);
                                            })),
                                    )
                                    .child(
                                        capsule("launch-new-session", t)
                                            .child(icon(IconName::Plus, 14., t.text_secondary))
                                            .child("New Session")
                                            .on_click(cx.listener(|app, _, window, cx| {
                                                app.edit_session(None, window, cx);
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(t.text_muted)
                                    .child("Ctrl+K Command Palette · Ctrl+B Session Rail · Ctrl+Shift+U ZMODEM Upload"),
                            ),
                    ),
            )
    }

    pub fn render_footer(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let t = RsshTokens::new(self.settings.theme);
        let pane = self.active_pane().and_then(|id| self.panes.get(&id));
        let phase = pane.map(|pane| pane.session.phase);
        let shared_channels = pane
            .and_then(|pane| pane.session.transport())
            .and_then(|transport| self.transport_channels.get(&transport.id()).copied())
            .filter(|&count| count > 1);

        div()
            .id("status-footer")
            .role(Role::Status)
            .aria_label("Status Footer")
            .h(px(26.))
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .flex_shrink_0()
            .px(px(12.))
            .bg(t.bg_app)
            .border_t_1()
            .border_color(t.border_subtle)
            .text_size(px(11.5))
            .font_features(TABULAR_NUMBERS.clone())
            .text_color(t.text_secondary)
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap_2()
                    .child(status_dot(phase_color(t, phase)))
                    .when_some(pane, |el, pane| {
                        el.child(
                            div()
                                .truncate()
                                .text_color(t.text_primary)
                                .child(endpoint(&pane.profile, false)),
                        )
                    })
                    .when_some(shared_channels, |el, count| {
                        let label = format!("{count} ch");
                        let details = SharedString::from(format!(
                            "{count} SSH channels sharing 1 connection"
                        ));
                        el.child(
                            div()
                                .id("shared-ssh-channels")
                                .role(Role::Label)
                                .aria_value(label.clone())
                                .aria_description(details.clone())
                                .accessibility_id("shared-ssh-channels")
                                .flex_shrink_0()
                                .rounded_full()
                                .px_2()
                                .bg(t.bg_hover)
                                .text_color(t.text_secondary)
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(label)
                                .tooltip(move |window, cx| {
                                    let details = details.clone();
                                    Tooltip::element(move |_, _| {
                                        gpui_kit::Text::new(
                                            "shared-ssh-channels-tooltip".into(),
                                            details.clone(),
                                        )
                                    })
                                    .build(window, cx)
                                }),
                        )
                    })
                    .child(div().flex_shrink_0().child(phase_label(phase))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_shrink_0()
                    .when_some(self.footer_transfer(), |el, (id, transfer)| {
                        let name = self.pane_label(id);
                        let label = transfer_label(transfer.direction);
                        let task = transfer.id;
                        let details = format!("{label} · {name} · {}", transfer.file_name);
                        el.child(
                            capsule("footer-transfer", t)
                                .role(Role::Button)
                                .aria_label(format!("Show transfer in {name}"))
                                .h(px(20.))
                                .max_w(px(180.))
                                .bg(t.accent_subtle)
                                .text_color(t.text_primary)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(details.clone()).build(window, cx)
                                })
                                .on_click(cx.listener(move |app, _, window, cx| {
                                    if app.pane_transfer(id).is_some_and(|p| p.id == task) {
                                        app.select_pane(id, window, cx);
                                    }
                                }))
                                .child(icon(
                                    transfer_icon(transfer.direction),
                                    12.,
                                    t.status_transfer,
                                ))
                                .child(div().min_w_0().truncate().child(name))
                                .child(div().flex_shrink_0().child(progress_percent(transfer))),
                        )
                    })
                    .when_some(pane, |el, pane| {
                        let (cols, rows) = pane.session.terminal.lock().grid_size();
                        el.child(format!("{cols}×{rows}"))
                    })
                    .when(phase == Some(ConnectionPhase::Connected), |el| {
                        el.child(
                            capsule("footer-download", t)
                                .h(px(20.))
                                .child(icon(IconName::ArrowDown, 12., t.text_secondary))
                                .child("Download (sz)")
                                .on_click(cx.listener(|app, _, window, cx| {
                                    app.manual_download(window, cx);
                                })),
                        )
                        .child(
                            capsule("footer-upload", t)
                                .h(px(20.))
                                .child(icon(IconName::ArrowUp, 12., t.text_secondary))
                                .child("Upload")
                                .on_click(cx.listener(|app, _, window, cx| {
                                    app.manual_upload(window, cx);
                                })),
                        )
                    }),
            )
    }

    pub fn render_transfer_overlays(
        &mut self,
        available_width: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let t = RsshTokens::new(self.settings.theme);
        let next_fill = self.active_transfer().map(|(_, progress)| {
            let to = progress_fraction(progress);
            let from = self
                .shell
                .hud_fill
                .filter(|fill| {
                    fill.transfer == progress.id && fill.file_index == progress.file_index
                })
                .map_or(0., |fill| if fill.to == to { fill.from } else { fill.to });
            HudFill {
                transfer: progress.id,
                file_index: progress.file_index,
                from,
                to,
            }
        });
        self.shell.hud_fill = next_fill;
        let show_hud = self.modal.is_none() && self.palette.is_none() && !self.shell.rail_popup;

        div()
            .absolute()
            .left(px((available_width - 372.).max(12.)))
            .bottom(px(38.))
            .w(px((available_width - 24.).clamp(0., 360.)))
            .flex()
            .flex_col()
            .gap_2()
            .when_some(self.toast.as_ref(), |el, toast| {
                let path = toast.path.clone();
                el.child(
                    div()
                        .id(("toast", toast.id))
                        .occlude()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .bg(t.bg_elevated)
                        .rounded(px(10.))
                        .border_1()
                        .border_color(t.border_subtle)
                        .shadow_lg()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().flex_1().min_w_0().child(toast.message.clone()))
                                .child(
                                    icon_button("dismiss-toast", IconName::Close, t)
                                        .size(px(20.))
                                        .on_click(
                                            cx.listener(|app, _, _, cx| app.dismiss_toast(cx)),
                                        ),
                                ),
                        )
                        .when_some(path, |el, path| {
                            let reveal = path.clone();
                            el.child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        capsule("reveal-transfer", t)
                                            .child("Reveal in Explorer")
                                            .on_click(cx.listener(move |app, _, _, cx| {
                                                app.reveal_path(reveal.clone(), cx);
                                            })),
                                    )
                                    .child(
                                        capsule("copy-transfer-path", t)
                                            .child("Copy Path")
                                            .on_click(cx.listener(move |app, _, _, cx| {
                                                app.copy_path(path.clone(), cx);
                                            })),
                                    ),
                            )
                        }),
                )
            })
            .when_some(
                self.active_transfer().zip(next_fill).filter(|_| show_hud),
                |el, ((id, transfer), fill)| el.child(self.transfer_hud(id, transfer, fill, t, cx)),
            )
    }

    fn pane_transfer(&self, id: PaneId) -> Option<&TransferProgress> {
        self.panes
            .get(&id)?
            .session
            .transfer
            .as_ref()
            .filter(|p| active_status(&p.status))
    }

    fn active_transfer(&self) -> Option<(PaneId, &TransferProgress)> {
        let id = self.active_pane()?;
        Some((id, self.pane_transfer(id)?))
    }

    // The foreground task already has a HUD. Repeated clicks visit the other
    // transfers in stable pane order, including inactive splits in the same tab.
    fn footer_transfer(&self) -> Option<(PaneId, &TransferProgress)> {
        let active = self.active_pane()?;
        self.panes
            .keys()
            .copied()
            .filter_map(|id| Some((id, self.pane_transfer(id)?)))
            .min_by_key(|(id, _)| (*id == active, id.0 <= active.0, id.0))
    }

    fn transfer_hud(
        &self,
        id: PaneId,
        transfer: &TransferProgress,
        fill: HudFill,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let file = match transfer.status {
            _ if !transfer.file_name.is_empty() => &transfer.file_name,
            TransferStatus::AwaitingFileSelection => "Choose files or a download folder",
            TransferStatus::AwaitingConflictDecision => "Waiting for file conflict decision",
            _ => "Waiting for remote transfer",
        };
        let batch = match (transfer.file_index, transfer.total_files) {
            (0, _) => String::new(),
            (index, Some(total)) => format!("{index} of {total}"),
            (index, None) => format!("File {index}"),
        };
        let eta = transfer.eta_secs.map_or_else(
            || "ETA —".into(),
            |seconds| format!("ETA {}:{:02}", seconds / 60, seconds % 60),
        );
        div()
            .id(("transfer-hud", transfer.id.0))
            .role(Role::Status)
            .aria_label(format!("Transfer in {}", self.pane_label(id)))
            .occlude()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .bg(t.bg_elevated)
            .rounded(px(10.))
            .border_1()
            .border_color(t.border_subtle)
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_color(t.status_transfer)
                            .font_weight(FontWeight::MEDIUM)
                            .child(transfer_label(transfer.direction)),
                    )
                    .child(capsule("cancel-transfer", t).child("Cancel").on_click({
                        let task = transfer.id;
                        cx.listener(move |app, _, _, cx| {
                            if app.pane_transfer(id).is_some_and(|p| p.id == task) {
                                app.cancel_transfer(id, cx);
                            }
                        })
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().truncate().child(file.to_owned()))
                    .child(div().text_color(t.text_secondary).child(batch)),
            )
            .child(
                div()
                    .h(px(3.))
                    .w_full()
                    .rounded_full()
                    .overflow_hidden()
                    .bg(t.bg_active)
                    .child(
                        div()
                            .h_full()
                            .w(relative(fill.to))
                            .rounded_full()
                            .bg(t.status_transfer)
                            .with_animation(
                                SharedString::from(format!(
                                    "fill-{}-{}",
                                    fill.file_index,
                                    fill.to.to_bits()
                                )),
                                Animation::new(Duration::from_millis(65)),
                                move |el, phase| {
                                    el.w(relative(fill.from + (fill.to - fill.from) * phase))
                                },
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .text_size(px(11.5))
                    .font_features(TABULAR_NUMBERS.clone())
                    .text_color(t.text_secondary)
                    .child(format!("{:.2} MB/s", transfer.throughput_bps / 1_000_000.))
                    .child(eta),
            )
    }
}

fn icon(name: IconName, size: f32, color: Hsla) -> Icon {
    Icon::new(name).with_size(px(size)).text_color(color)
}

fn icon_button(id: impl Into<ElementId>, name: IconName, t: RsshTokens) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(24.))
        .rounded(px(6.))
        .cursor_pointer()
        .hover(move |el| el.bg(t.bg_hover))
        .active(move |el| el.bg(t.bg_active))
        .child(icon(name, 14., t.text_secondary))
}

fn capsule(id: impl Into<ElementId>, t: RsshTokens) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .h(px(26.))
        .rounded_full()
        .text_color(t.text_secondary)
        .cursor_pointer()
        .hover(move |el| el.bg(t.bg_hover).text_color(t.text_primary))
        .active(move |el| el.bg(t.bg_active))
}

fn group_label(label: &str, t: RsshTokens) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(11. * 0.04))
        .overflow_hidden()
        .px_2()
        .py_1()
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(t.text_muted)
        .children(label.to_uppercase().chars().map(|letter| {
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .child(letter.to_string())
        }))
}

fn status_dot(color: Hsla) -> Div {
    div().size(px(6.)).flex_shrink_0().rounded_full().bg(color)
}

fn session_tab_menu_separator(t: RsshTokens) -> Div {
    div().h(px(1.)).mx(px(6.)).my(px(4.)).bg(t.border_subtle)
}

fn phase_color(t: RsshTokens, phase: Option<ConnectionPhase>) -> Hsla {
    match phase {
        Some(ConnectionPhase::Connected) => t.status_connected,
        Some(ConnectionPhase::Disconnected) => t.status_error,
        Some(_) => t.status_connecting,
        None => t.text_muted,
    }
}

pub fn phase_label(phase: Option<ConnectionPhase>) -> &'static str {
    match phase {
        Some(ConnectionPhase::ConnectingTcp) => "Connecting",
        Some(ConnectionPhase::Handshaking) => "SSH handshake",
        Some(ConnectionPhase::VerifyingHostKey) => "Verifying host key",
        Some(ConnectionPhase::Authenticating) => "Authenticating",
        Some(ConnectionPhase::OpeningPty) => "Opening terminal",
        Some(ConnectionPhase::Connected) => "Connected",
        Some(ConnectionPhase::Disconnected) => "Disconnected",
        None => "Ready",
    }
}

pub(crate) fn endpoint(profile: &SessionProfile, port: bool) -> String {
    let host = if port && profile.host.contains(':') {
        format!("[{}]", profile.host)
    } else {
        profile.host.clone()
    };
    if port {
        format!("{}@{host}:{}", profile.username, profile.port)
    } else {
        format!("{}@{host}", profile.username)
    }
}

pub(crate) fn profile_color(tag: &str) -> Option<Hsla> {
    let color = match tag.to_ascii_lowercase().as_str() {
        "emerald" => 0x34D399,
        "cobalt" => 0x5B9BFF,
        "amber" => 0xFBBF24,
        "violet" => 0xC084FC,
        "coral" => 0xF87171,
        value => {
            let hex = value.strip_prefix('#')?;
            if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()?
        }
    };
    Some(rgb(color).into())
}

pub(crate) fn recent_profiles<'a>(
    profiles: impl IntoIterator<Item = &'a SessionProfile>,
) -> Vec<&'a SessionProfile> {
    let mut recent: Vec<_> = profiles
        .into_iter()
        .filter(|p| p.last_connected_at.is_some())
        .collect();
    recent.sort_by_key(|p| std::cmp::Reverse(p.last_connected_at));
    recent.truncate(DEFAULT_RECENT_SESSIONS_LIMIT);
    recent
}

fn matches_profile(query: &str, profile: &SessionProfile) -> bool {
    fuzzy_match(
        query,
        &[
            &profile.name,
            &profile.host,
            &profile.username,
            profile.group.as_deref().unwrap_or_default(),
            profile.notes.as_deref().unwrap_or_default(),
            &endpoint(profile, true),
        ],
    )
}

pub(crate) fn fuzzy_match(query: &str, fields: &[&str]) -> bool {
    if query.trim().is_empty() {
        return true;
    }
    let fields: Vec<_> = fields.iter().map(|field| field.to_lowercase()).collect();
    query.to_lowercase().split_whitespace().all(|term| {
        fields.iter().any(|field| {
            let mut candidate = field.chars();
            term.chars().all(|ch| candidate.any(|value| value == ch))
        })
    })
}

fn transfer_icon(direction: TransferDirection) -> IconName {
    match direction {
        TransferDirection::Upload => IconName::ArrowUp,
        TransferDirection::Download => IconName::ArrowDown,
    }
}

fn transfer_label(direction: TransferDirection) -> &'static str {
    match direction {
        TransferDirection::Upload => "↑ Upload rz",
        TransferDirection::Download => "↓ Download sz",
    }
}

fn active_status(status: &TransferStatus) -> bool {
    matches!(
        status,
        TransferStatus::Pending
            | TransferStatus::AwaitingFileSelection
            | TransferStatus::AwaitingConflictDecision
            | TransferStatus::InProgress
    )
}

fn progress_fraction(transfer: &TransferProgress) -> f32 {
    transfer.file_total_bytes.map_or(0., |total| {
        if total == 0 {
            1.
        } else {
            (transfer.bytes_transferred as f64 / total as f64).clamp(0., 1.) as f32
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::{
        AssetSource, SvgRenderer,
        assets::{Assets, IconName},
    };

    use crate::{agent_drawer::DrawerAssets, dialogs::SettingsAssets};

    #[test]
    fn menu_and_agent_icons_rasterize_from_their_runtime_sources() {
        let default_assets = Arc::new(Assets);
        let renderer = SvgRenderer::new(default_assets.clone());
        let icons: [(&dyn AssetSource, IconName); 6] = [
            (default_assets.as_ref(), IconName::Bot),
            (default_assets.as_ref(), IconName::Copy),
            (default_assets.as_ref(), IconName::PanelRight),
            (default_assets.as_ref(), IconName::PanelBottom),
            (&SettingsAssets, IconName::Lock),
            (&DrawerAssets, IconName::Shield),
        ];
        for (assets, icon) in icons {
            let path = icon.path();
            let svg = assets
                .load(path.as_ref())
                .unwrap_or_else(|error| panic!("load {path}: {error}"))
                .unwrap_or_else(|| panic!("missing {path}"));
            let image = renderer
                .render_single_frame(svg.as_ref(), 14. / 24.)
                .unwrap_or_else(|error| panic!("rasterize {path}: {error}"));
            assert!(
                image
                    .as_bytes(0)
                    .unwrap()
                    .chunks_exact(4)
                    .any(|pixel| pixel[3] > 0),
                "{path} renders fully transparent",
            );
        }
    }
}

fn progress_percent(transfer: &TransferProgress) -> String {
    transfer.file_total_bytes.map_or_else(String::new, |_| {
        format!(" · {:.0}%", progress_fraction(transfer) * 100.)
    })
}

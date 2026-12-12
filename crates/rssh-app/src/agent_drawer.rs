use std::{cell::Cell, collections::HashSet, path::PathBuf, rc::Rc};

use gpui_kit::assets::{IconName as AssetIconName, icon_assets};
use gpui_kit::base::SelectableText;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, AssetSource as _, Bounds, ClipboardItem, Context, Div,
    DragMoveEvent, ElementId, Entity, FocusHandle, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, MouseButton, MouseDownEvent, MouseUpEvent, ParentElement as _, Pixels, Render,
    Role, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div, font, px, relative, white,
};
use rssh_acp::{
    AcpSessionState, ApprovalDecision, ApprovalRequest, ApprovalScope, ModelOption, SessionBinding,
    SessionModelCatalog, TargetBinding, ToolCallStatus,
};
use rssh_config::{AgentAdapterKind, AgentIsolationMode, AgentProfile, ThemeChoice, diagnostics};
use rssh_ssh::{ConnectionPhase, DisconnectSummary, TransportDiagnostics};

use crate::{
    AppView,
    agent_session::{AgentContextKind, AgentEntry, ApprovalStatus, StageStatus},
    display_path, folder_picker,
    layout::PaneId,
    shell::phase_label,
    theme::RsshTokens,
};

const MIN_WIDTH: f32 = 280.;
const MAX_WIDTH: f32 = 560.;
const MAX_POPUP_CONTENT_HEIGHT: f32 = 238.; // Together with the surface border, 240px.
const ADAPTER_LOCAL_TOOLS_WARNING: &str =
    "This adapter can run built-in local tools outside RSSH approval.";

icon_assets!(pub(crate) DrawerAssets, [Shield]);

#[derive(Clone, Copy)]
enum DrawerPopup {
    Profile,
    Model,
    Isolation,
}

pub(crate) struct AgentDrawerUi {
    prompt: Entity<TextareaState>,
    prompt_label: Option<String>,
    pub(crate) focus: FocusHandle,
    width_limit: f32,
    local_directory: Entity<InputState>,
    scroll: ScrollHandle,
    pub(crate) timeline_focus: FocusHandle,
    resize: Option<DrawerResize>,
    pick_profile: bool,
    selected_profile_focus: FocusHandle,
    pub(crate) agent_model_picker_open: bool,
    selected_model_focus: FocusHandle,
    mode_picker: Option<(AgentIsolationMode, TargetBinding)>,
    directory_picker: Option<Task<()>>,
    popup_anchor: Rc<Cell<Option<Bounds<Pixels>>>>,
    popup_scroll: ScrollHandle,
    expanded_entries: HashSet<usize>,
    show_diagnostics: bool,
    subscription: Option<Subscription>,
}

impl AgentDrawerUi {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        Self {
            prompt_label: None,
            focus: cx.focus_handle(),
            width_limit: MAX_WIDTH,
            prompt: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Ask agent about this terminal…")
                    .auto_grow(2, 5)
                    .submit_on_enter(true)
            }),
            local_directory: cx
                .new(|cx| InputState::new(window, cx).placeholder(r"C:\path\to\workspace")),
            scroll: ScrollHandle::new(),
            timeline_focus: cx.focus_handle(),
            resize: None,
            pick_profile: false,
            selected_profile_focus: cx.focus_handle(),
            agent_model_picker_open: false,
            selected_model_focus: cx.focus_handle(),
            mode_picker: None,
            directory_picker: None,
            popup_anchor: Rc::new(Cell::new(None)),
            popup_scroll: ScrollHandle::new(),
            expanded_entries: HashSet::new(),
            show_diagnostics: false,
            subscription: None,
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.mode_picker = None;
        self.directory_picker = None;
        self.close_model_picker();
    }

    pub(crate) fn close_model_picker(&mut self) -> bool {
        std::mem::take(&mut self.agent_model_picker_open)
    }

    fn close_popups(&mut self) {
        self.pick_profile = false;
        self.invalidate();
    }

    pub(crate) fn reset_session(&mut self, window: &mut Window, cx: &mut Context<AppView>) {
        self.close_popups();
        self.show_diagnostics = false;
        self.expanded_entries.clear();
        self.scroll = ScrollHandle::new();
        self.prompt
            .update(cx, |prompt, cx| prompt.set_value("", window, cx));
        self.local_directory
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    pub(crate) fn follow_timeline(&self) {
        // Keep a reader's place when they scroll up to review an earlier card.
        if self.scroll.max_offset().y + self.scroll.offset().y <= px(24.) {
            self.scroll.scroll_to_bottom();
        }
    }

    #[cfg(all(test, target_os = "windows"))]
    pub(crate) fn timeline_entry_bounds_for_test(&self, index: usize) -> Bounds<Pixels> {
        self.scroll
            .bounds_for_item(index)
            .expect("Agent timeline entry is rendered")
    }
}

struct DrawerResize {
    start_x: Pixels,
    start_width: f32,
    preview: Option<f32>,
}

struct DrawerDrag;

impl Render for DrawerDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui_kit::IntoElement {
        div()
    }
}

impl AppView {
    pub(crate) fn install_agent_drawer(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.agent_drawer_ui.subscription = Some(cx.subscribe_in(
            &self.agent_drawer_ui.prompt,
            window,
            |app, _, event, window, cx| match event {
                InputEvent::PressEnter {
                    shift: false,
                    secondary: false,
                } if app.agent.open && app.modal.is_none() && app.palette.is_none() => {
                    app.send_agent_draft(window, cx);
                }
                InputEvent::Change => cx.notify(),
                _ => {}
            },
        ));
    }

    pub(crate) fn toggle_agent_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shell.rail_popup = false;
        self.agent.open = !self.agent.open;
        if self.agent.open {
            if self.agent.entries.is_empty() {
                self.ensure_agent_draft_session(window, cx);
            }
            self.focus_agent_draft(window, cx);
        } else {
            self.agent_drawer_ui.close_popups();
            self.finish_agent_resize(cx);
            self.focus_workspace(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn open_agent_profile_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent.open = true;
        self.agent_drawer_ui.close_popups();
        self.agent_drawer_ui.pick_profile = true;
        self.agent_drawer_ui.popup_scroll = ScrollHandle::new();
        if let Some(profile) = self.agent_profile()
            && let Some(index) = self
                .agent_profiles
                .iter()
                .position(|item| item.id == profile.id)
        {
            self.agent_drawer_ui.popup_scroll.scroll_to_item(index);
            self.agent_drawer_ui
                .selected_profile_focus
                .focus(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn open_agent_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent.open = true;
        self.agent_drawer_ui.close_popups();
        let status = match self.agent.state {
            AcpSessionState::Starting => Some("Agent models are still loading."),
            AcpSessionState::Running | AcpSessionState::Cancelling => {
                Some("Wait for the current agent turn to finish before switching models.")
            }
            AcpSessionState::Ready if self.agent_drawer_models().is_some() => None,
            _ => Some("No agent models are available yet."),
        };
        if let Some(status) = status {
            self.show_toast(status.into(), None, cx);
        } else {
            let index = self.agent_drawer_models().map_or(0, |models| {
                model_picker_rows(&models.options)
                    .iter()
                    .position(|row| matches!(row, ModelPickerRow::Option(_, option) if option.value == models.current_value))
                    .unwrap_or(0)
            });
            self.agent_drawer_ui.popup_scroll = ScrollHandle::new();
            self.agent_drawer_ui.popup_scroll.scroll_to_item(index);
            self.agent_drawer_ui.agent_model_picker_open = true;
            self.agent_drawer_ui.selected_model_focus.focus(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn close_agent_drawer_popup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.agent.open
            || self
                .agent_drawer_popup(self.active_agent_target().as_ref())
                .is_none()
        {
            return false;
        }
        self.agent_drawer_ui.close_popups();
        if self.agent_target().is_some() {
            self.focus_agent_draft(window, cx);
        } else {
            self.focus_workspace(window, cx);
        }
        cx.notify();
        true
    }

    fn agent_drawer_models(&self) -> Option<&SessionModelCatalog> {
        self.agent
            .model_catalog
            .as_ref()
            .filter(|models| !models.options.is_empty())
    }

    fn agent_drawer_popup(&self, active: Option<&TargetBinding>) -> Option<DrawerPopup> {
        let ui = &self.agent_drawer_ui;
        if ui.pick_profile {
            Some(DrawerPopup::Profile)
        } else if ui.agent_model_picker_open
            && self.agent.state == AcpSessionState::Ready
            && self.agent_drawer_models().is_some()
        {
            Some(DrawerPopup::Model)
        } else if ui
            .mode_picker
            .as_ref()
            .is_some_and(|(_, target)| Some(target) == active)
        {
            Some(DrawerPopup::Isolation)
        } else {
            None
        }
    }

    pub(crate) fn add_agent_context_from_palette(
        &mut self,
        kind: AgentContextKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent.open = true;
        self.ensure_agent_draft_session(window, cx);
        self.add_agent_context(kind, cx);
        self.focus_agent_draft(window, cx);
        cx.notify();
    }

    fn ensure_agent_draft_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent.target().is_none() && self.active_agent_target().is_some() {
            self.start_agent_session(AgentIsolationMode::StrictRemote, None, window, cx);
        }
    }

    fn focus_agent_draft(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_none() && self.palette.is_none() && self.agent_target().is_some() {
            self.agent_drawer_ui
                .prompt
                .update(cx, |prompt, cx| prompt.focus(window, cx));
        }
    }

    fn send_agent_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent.state != AcpSessionState::Ready {
            return;
        }
        let text = self.agent_drawer_ui.prompt.read(cx).value();
        if !text.trim().is_empty() && self.submit_agent_prompt(text.to_string(), cx) {
            self.agent_drawer_ui
                .prompt
                .update(cx, |prompt, cx| prompt.set_value("", window, cx));
            self.agent_drawer_ui.scroll.scroll_to_bottom();
        }
    }

    pub(crate) fn agent_drawer_width(&mut self, viewport: f32, terminal: f32) -> f32 {
        if !self.agent.open {
            return 0.;
        }
        self.agent_drawer_ui.width_limit = (viewport - terminal).clamp(MIN_WIDTH, MAX_WIDTH);
        self.agent_drawer_ui
            .resize
            .as_ref()
            .and_then(|resize| resize.preview)
            .unwrap_or_else(|| self.settings.clamped_agent_drawer_width())
            .min(self.agent_drawer_ui.width_limit)
    }

    pub(crate) fn render_agent_drawer(
        &mut self,
        width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tokens = RsshTokens::new(self.settings.theme);
        let target = self.agent_target();
        let active = self.active_agent_target();
        let label = target
            .as_ref()
            .map(|target| self.pane_label(PaneId(target.pane_id)));
        if self.agent_drawer_ui.prompt_label != label {
            let hint = label.as_ref().map_or_else(
                || "Ask agent about this terminal…".to_owned(),
                |name| format!("Ask about {name}…"),
            );
            self.agent_drawer_ui
                .prompt
                .update(cx, |prompt, cx| prompt.set_placeholder(hint, window, cx));
            self.agent_drawer_ui.prompt_label = label;
        }
        let popup = self.agent_drawer_popup(active.as_ref());
        div()
            .track_focus(&self.agent_drawer_ui.focus)
            .relative()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_h_0()
            .w(px(width))
            .bg(tokens.bg_sidebar)
            .border_l_1()
            .border_color(tokens.border_subtle)
            .child(self.agent_drawer_header(target.as_ref(), active.as_ref(), popup, tokens, cx))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(self.agent_timeline(tokens, cx))
                    .when_some(popup, |body, popup| {
                        body.child(self.render_agent_drawer_popup(popup, tokens, cx))
                    }),
            )
            .child(self.agent_composer(target.as_ref(), active.as_ref(), width, tokens, cx))
            .child(self.agent_resizer(width, tokens, cx))
    }

    fn finish_agent_resize(&mut self, cx: &mut Context<Self>) {
        let Some(resize) = self.agent_drawer_ui.resize.take() else {
            return;
        };
        let max_width = self.agent_drawer_ui.width_limit;
        if let Some(width) = resize.preview.map(|width| width.min(max_width))
            && width != self.settings.clamped_agent_drawer_width().min(max_width)
        {
            self.settings.agent_drawer_width = width;
            self.save_settings(cx);
        }
        cx.notify();
    }

    fn agent_resizer(
        &self,
        width: f32,
        tokens: RsshTokens,
        cx: &Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        div()
            .id("agent-drawer-resizer")
            .group("agent-drawer-resizer")
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .w(px(4.))
            .cursor_col_resize()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |app, event: &MouseDownEvent, _, _| {
                    app.agent_drawer_ui.resize = Some(DrawerResize {
                        start_x: event.position.x,
                        start_width: width,
                        preview: None,
                    });
                }),
            )
            .on_drag(DrawerDrag, |_, _, _, cx| cx.new(|_| DrawerDrag))
            .on_drag_move(
                cx.listener(|app, event: &DragMoveEvent<DrawerDrag>, _, cx| {
                    let max_width = app.agent_drawer_ui.width_limit;
                    let preferred = app.settings.clamped_agent_drawer_width().min(max_width);
                    if let Some(resize) = &mut app.agent_drawer_ui.resize {
                        let delta = f32::from(event.event.position.x - resize.start_x);
                        let width = (resize.start_width - delta).clamp(MIN_WIDTH, max_width);
                        let preview = (delta != 0. && width != preferred).then_some(width);
                        if preview != resize.preview {
                            resize.preview = preview;
                            cx.notify();
                        }
                    }
                }),
            )
            .capture_any_mouse_up(cx.listener(|app, event: &MouseUpEvent, _, cx| {
                if event.button == MouseButton::Left {
                    app.finish_agent_resize(cx);
                }
            }))
            .child(
                div()
                    .w(px(1.))
                    .h_full()
                    .when(
                        self.agent_drawer_ui.resize.is_some() && cx.has_active_drag(),
                        |line| line.bg(tokens.accent_primary),
                    )
                    .group_hover("agent-drawer-resizer", |line| {
                        line.bg(tokens.accent_primary)
                    }),
            )
    }

    fn agent_drawer_header(
        &self,
        target: Option<&TargetBinding>,
        active: Option<&TargetBinding>,
        popup: Option<DrawerPopup>,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Div {
        let profile = self.agent_profile();
        let models = self.agent_drawer_models();
        let ui = &self.agent_drawer_ui;
        let active_pane = self
            .active_pane()
            .and_then(|id| self.panes.get(&id).map(|pane| (id, pane)));
        let phase = active_pane.map(|(_, pane)| pane.session.phase);
        let (connection_color, connection_status) = match (target, phase) {
            (Some(_), _) | (_, Some(ConnectionPhase::Connected)) => {
                (t.status_connected, "Connected")
            }
            (None, Some(ConnectionPhase::Disconnected)) => (t.status_error, "Disconnected"),
            (None, Some(phase)) => (t.status_connecting, phase_label(Some(phase))),
            (None, None) => (t.text_muted, "No active pane"),
        };
        let target_label = target.map_or_else(|| "No connected pane".into(), endpoint);
        let target_tooltip = match (target, active_pane) {
            (Some(target), _) => {
                format!(
                    "{target_label} · Pane {} · {connection_status}",
                    target.pane_id
                )
            }
            (None, Some((id, pane))) => format!(
                "{}@{} · Pane {} · {connection_status}",
                pane.profile.username, pane.profile.host, id.0,
            ),
            (None, None) => connection_status.into(),
        };
        let pane_badge = target.filter(|target| Some(*target) != active);
        let busy = match self.agent.state {
            AcpSessionState::Starting => Some((
                "Starting",
                t.status_connecting,
                t.status_connecting.opacity(0.12),
            )),
            AcpSessionState::Running => Some(("Running", t.accent_primary, t.accent_subtle)),
            AcpSessionState::Cancelling => Some((
                "Cancelling",
                t.status_connecting,
                t.status_connecting.opacity(0.12),
            )),
            _ => None,
        };
        let profile_label = profile.map_or("Choose Agent Profile", |profile| profile.name.as_str());
        let profile_tooltip = profile.map_or_else(
            || profile_label.to_owned(),
            |profile| format!("{profile_label} · {}", adapter_label(profile.adapter_kind)),
        );
        let profile_button = drawer_capsule(
            "agent-profile-picker",
            profile_label,
            None,
            ui.pick_profile,
            false,
            t,
            cx,
        )
        .tooltip(profile_tooltip)
        .on_click(cx.listener(|app, _, window, cx| {
            if app.agent_drawer_ui.pick_profile {
                app.close_agent_drawer_popup(window, cx);
            } else {
                app.open_agent_profile_picker(window, cx);
            }
        }));
        let hybrid = self.agent.isolation == AgentIsolationMode::Hybrid;
        let mode_label = if hybrid { "Hybrid" } else { "Strict" };
        let mode_button = drawer_capsule(
            "agent-isolation-mode",
            mode_label,
            Some(self.agent.isolation),
            matches!(popup, Some(DrawerPopup::Isolation)),
            active.is_none(),
            t,
            cx,
        )
        .tooltip("Change isolation mode")
        .on_click(cx.listener(|app, _, window, cx| {
            if matches!(
                app.agent_drawer_popup(app.active_agent_target().as_ref()),
                Some(DrawerPopup::Isolation)
            ) {
                app.close_agent_drawer_popup(window, cx);
                return;
            }
            app.agent_drawer_ui.close_popups();
            if let Some(target) = app.active_agent_target() {
                let mode = app.settings.agent_default_isolation_mode;
                app.agent_drawer_ui.mode_picker = Some((mode, target));
                app.agent_drawer_ui.local_directory.update(cx, |field, cx| {
                    field.set_value("", window, cx);
                    if mode == AgentIsolationMode::Hybrid {
                        field.focus(window, cx);
                    }
                });
            }
            cx.notify();
        }));
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .child(
                div()
                    .px(px(12.))
                    .pt(px(10.))
                    .pb(px(6.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .size(px(7.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(connection_color),
                    )
                    .child(
                        div()
                            .id("agent-drawer-target")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(12.5))
                            .text_color(t.text_primary)
                            .tooltip(move |window, cx| {
                                Tooltip::new(target_tooltip.clone()).build(window, cx)
                            })
                            .child(target_label),
                    )
                    .when_some(pane_badge, |row, target| {
                        row.child(drawer_header_badge(
                            format!("Pane {}", target.pane_id),
                            t.text_muted,
                            t.bg_hover,
                        ))
                    })
                    .when_some(busy, |row, (label, color, background)| {
                        row.child(drawer_header_badge(label, color, background))
                    })
                    .child(
                        icon_button(
                            "agent-drawer-settings",
                            IconName::Settings,
                            "Agent Settings",
                        )
                        .on_click(cx.listener(|app, _, window, cx| {
                            app.agent_drawer_ui.close_popups();
                            app.open_agent_settings(window, cx);
                        })),
                    )
                    .child(
                        icon_button(
                            "agent-new-session",
                            IconName::Plus,
                            "New session on active pane",
                        )
                        .disabled(active.is_none())
                        .on_click(cx.listener(|app, _, window, cx| {
                            app.start_agent_session(
                                AgentIsolationMode::StrictRemote,
                                None,
                                window,
                                cx,
                            );
                            app.focus_agent_draft(window, cx);
                        })),
                    )
                    .child(
                        icon_button(
                            "agent-collapse",
                            IconName::Close,
                            "Hide Agent Drawer · Ctrl+Shift+A",
                        )
                        .on_click(
                            cx.listener(|app, _, window, cx| app.toggle_agent_drawer(window, cx)),
                        ),
                    ),
            )
            .child(
                div()
                    .px(px(12.))
                    .pb(px(10.))
                    .border_b_1()
                    .border_color(t.border_subtle)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .when_some(popup, |strip, popup| {
                        let anchor = Rc::clone(&ui.popup_anchor);
                        let index = match popup {
                            DrawerPopup::Profile => 0,
                            DrawerPopup::Model => 1,
                            DrawerPopup::Isolation => 1 + usize::from(models.is_some()),
                        };
                        strip.on_children_prepainted(move |bounds, _, _| {
                            anchor.set(bounds.get(index).copied());
                        })
                    })
                    .child(profile_button)
                    .children(models.map(|models| self.agent_model_button(models, t, cx)))
                    .child(mode_button),
            )
            .when(
                !matches!(popup, Some(DrawerPopup::Isolation))
                    && profile
                        .is_some_and(|profile| hybrid || adapter_can_run_local_tools(profile)),
                |header| {
                    header.child(
                        div()
                            .px(px(12.))
                            .py(px(5.))
                            .text_size(px(11.))
                            .text_color(t.status_connecting)
                            .child(gpui_kit::text!(
                                id = "agent-header-local-tools-warning",
                                ADAPTER_LOCAL_TOOLS_WARNING
                            )),
                    )
                },
            )
    }

    fn render_agent_drawer_popup(
        &self,
        popup: DrawerPopup,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let anchor = Rc::clone(&self.agent_drawer_ui.popup_anchor);
        let content = match popup {
            DrawerPopup::Profile => Some(
                self.agent_profile_options(self.agent_profile(), t, cx)
                    .into_any_element(),
            ),
            DrawerPopup::Model => self
                .agent_drawer_models()
                .map(|models| self.agent_model_options(models, t, cx).into_any_element()),
            DrawerPopup::Isolation => {
                self.agent_drawer_ui
                    .mode_picker
                    .as_ref()
                    .map(|(mode, target)| {
                        self.agent_mode_options(*mode, target, t, cx)
                            .into_any_element()
                    })
            }
        };

        div()
            .id("agent-drawer-popup")
            .absolute()
            .top(px(0.))
            .left(px(8.))
            .right(px(8.))
            .max_h_full()
            .flex()
            .flex_col()
            .occlude()
            .bg(t.bg_elevated)
            .rounded(px(10.))
            .border_1()
            .border_color(t.border_subtle_solid)
            .shadow_lg()
            .when(matches!(popup, DrawerPopup::Isolation), |surface| {
                surface.on_scroll(|_, _, cx| cx.stop_propagation())
            })
            .on_mouse_down_out(cx.listener(move |app, event: &MouseDownEvent, _, cx| {
                // Keep the current trigger's normal toggle behavior and let other clicks through.
                if !anchor
                    .get()
                    .is_some_and(|bounds| bounds.contains(&event.position))
                {
                    app.agent_drawer_ui.close_popups();
                    cx.notify();
                }
            }))
            .children(content)
    }

    fn agent_model_button(
        &self,
        models: &SessionModelCatalog,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Button {
        let selected = models
            .options
            .iter()
            .find(|option| option.value == models.current_value);
        let label = selected
            .map(|option| option.label.as_str())
            .unwrap_or(&models.current_value);
        let label = if label.is_empty() {
            "Choose Model"
        } else {
            label
        };
        let tooltip = match selected.and_then(|option| option.group.as_deref()) {
            Some(group) => format!("{label} · {group}"),
            None => label.to_owned(),
        };
        let disabled = self.agent.state != AcpSessionState::Ready;
        drawer_capsule(
            "agent-model-picker",
            label,
            None,
            self.agent_drawer_ui.agent_model_picker_open && !disabled,
            disabled,
            t,
            cx,
        )
        .accessibility_id("agent-model-picker")
        .tooltip(tooltip)
        .on_click(cx.listener(|app, _, window, cx| {
            if app.agent_drawer_ui.agent_model_picker_open {
                app.close_agent_drawer_popup(window, cx);
            } else {
                app.open_agent_model_picker(window, cx);
            }
        }))
    }

    fn agent_model_options(
        &self,
        models: &SessionModelCatalog,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let focused_index = models
            .options
            .iter()
            .position(|option| option.value == models.current_value)
            .unwrap_or_default();
        picker_list("agent-model-options", &self.agent_drawer_ui.popup_scroll).children(
            model_picker_rows(&models.options)
                .into_iter()
                .map(|row| match row {
                    ModelPickerRow::Group(index, label) => {
                        small_text(label.to_owned(), t.text_muted)
                            .id(("agent-model-group", index))
                            .flex_shrink_0()
                            .px(px(8.))
                            .pt(px(4.))
                            .truncate()
                            .into_any_element()
                    }
                    ModelPickerRow::Option(index, option) => {
                        let value = option.value.clone();
                        let selected = value == models.current_value;
                        let tooltip = match option.group.as_deref() {
                            Some(group) => format!("{} · {group}", option.label),
                            None => option.label.clone(),
                        };
                        picker_option(
                            ("agent-model-option", index as u64),
                            &option.label,
                            selected,
                            t,
                            cx,
                        )
                        .accessibility_id(format!("agent-model-option-{index}"))
                        .tooltip(tooltip)
                        .when(index == focused_index, |button| {
                            button.track_focus(&self.agent_drawer_ui.selected_model_focus)
                        })
                        .on_click(cx.listener(move |app, _, window, cx| {
                            if app.close_agent_drawer_popup(window, cx) {
                                app.select_model(value.clone(), cx);
                            }
                        }))
                        .into_any_element()
                    }
                }),
        )
    }

    fn agent_profile_options(
        &self,
        selected: Option<&AgentProfile>,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        picker_list("agent-profile-options", &self.agent_drawer_ui.popup_scroll).children(
            self.agent_profiles
                .iter()
                .enumerate()
                .map(|(index, profile)| {
                    let id = profile.id;
                    let selected = selected.is_some_and(|selected| selected.id == id);
                    picker_option(
                        ("agent-profile-option", index as u64),
                        &profile.name,
                        selected,
                        t,
                        cx,
                    )
                    .tooltip(format!(
                        "{} · {}",
                        profile.name,
                        adapter_label(profile.adapter_kind)
                    ))
                    .when(selected, |button| {
                        button.track_focus(&self.agent_drawer_ui.selected_profile_focus)
                    })
                    .on_click(cx.listener(move |app, _, window, cx| {
                        app.agent_drawer_ui.close_popups();
                        app.select_agent_profile(id, window, cx);
                        app.focus_agent_draft(window, cx);
                        cx.notify();
                    }))
                }),
        )
    }

    fn agent_mode_options(
        &self,
        mode: AgentIsolationMode,
        target: &TargetBinding,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let light = self.settings.theme == ThemeChoice::PorcelainMist;
        let hybrid = mode == AgentIsolationMode::Hybrid;
        let (label, background, hover) = if hybrid {
            ("Unlock Hybrid", t.status_error, t.status_error.opacity(0.9))
        } else {
            ("Start Strict Remote", t.accent_primary, t.accent_hover)
        };
        let confirm_target = target.clone();
        let segments = div()
            .id("agent-mode-choices")
            .role(Role::TabList)
            .aria_label("Isolation mode")
            .flex()
            .flex_row()
            .flex_shrink_0()
            .gap(px(3.))
            .p(px(3.))
            .rounded(px(8.))
            .bg(t.bg_app)
            .border_1()
            .border_color(t.border_subtle)
            .children(
                [AgentIsolationMode::StrictRemote, AgentIsolationMode::Hybrid]
                    .into_iter()
                    .map(|choice| {
                        isolation_segment(choice, choice == mode, light, t).on_click(cx.listener(
                            move |app, _, window, cx| {
                                if let Some((selected, _)) = &mut app.agent_drawer_ui.mode_picker {
                                    *selected = choice;
                                    if choice == AgentIsolationMode::Hybrid {
                                        app.agent_drawer_ui
                                            .local_directory
                                            .update(cx, |field, cx| field.focus(window, cx));
                                    }
                                    cx.notify();
                                }
                            },
                        ))
                    }),
            );
        let endpoint_badge = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.))
            .bg(if light { t.bg_app } else { t.bg_sidebar })
            .rounded(px(7.))
            .border_1()
            .border_color(t.border_subtle)
            .px(px(9.))
            .py(px(6.))
            .text_size(px(11.5))
            .child(isolation_dot(t.status_connected))
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(t.text_muted)
                    .child("New session on"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(cx.theme().mono_font_family.clone())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_primary)
                    .child(endpoint(target)),
            );

        div()
            .id("agent-isolation-options")
            .min_h_0()
            .max_h(px(MAX_POPUP_CONTENT_HEIGHT))
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(12.))
            .child(
                div()
                    .id("agent-isolation-body")
                    .min_h_0()
                    .flex_auto()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(segments)
                    .child(endpoint_badge)
                    .child(if hybrid {
                        self.agent_hybrid_options(target, t, cx)
                    } else {
                        strict_remote_options(self.agent_profile(), t)
                    }),
            )
            .child(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(t.border_subtle)
                    .flex()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        isolation_action("agent-cancel-mode", "Cancel")
                            .px(px(11.))
                            .border_1()
                            .border_color(t.border_subtle_solid)
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text_secondary)
                            .hover(move |style| style.bg(t.bg_hover).text_color(t.text_primary))
                            .on_click(cx.listener(|app, _, window, cx| {
                                app.close_agent_drawer_popup(window, cx);
                            })),
                    )
                    .child(
                        isolation_action("agent-confirm-mode", label)
                            .px(px(12.))
                            .bg(background)
                            .text_color(white())
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |app, _, window, cx| {
                                app.confirm_agent_isolation(mode, &confirm_target, window, cx);
                            })),
                    ),
            )
    }

    fn agent_hybrid_options(
        &self,
        target: &TargetBinding,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Div {
        let target = target.clone();
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text_secondary)
                            .child("Local working directory"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.agent_drawer_ui.local_directory)
                                        .small()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .aria_label("Local working directory"),
                                ),
                            )
                            .child(
                                isolation_action("agent-browse-local-directory", "Browse…")
                                    .px(px(9.))
                                    .bg(t.bg_sidebar)
                                    .border_1()
                                    .border_color(t.border_subtle_solid)
                                    .text_size(px(11.5))
                                    .text_color(t.text_secondary)
                                    .hover(move |style| {
                                        style.bg(t.bg_hover).text_color(t.text_primary)
                                    })
                                    .on_click(cx.listener(move |app, _, window, cx| {
                                        app.browse_agent_directory(&target, window, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .bg(t.status_error.opacity(0.08))
                    .border_1()
                    .border_color(t.status_error.opacity(0.26))
                    .rounded(px(7.))
                    .px(px(9.))
                    .py(px(7.))
                    .text_size(px(11.5))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.status_error)
                            .child("Local access unlocked"),
                    )
                    .child(
                        div()
                            .line_height(relative(1.4))
                            .text_color(t.text_secondary)
                            .child(
                                "Starts in this local directory. Built-in local tools can run outside RSSH approval.",
                            ),
                    ),
            )
    }

    fn isolation_target_is_current(
        &self,
        mode: AgentIsolationMode,
        target: &TargetBinding,
    ) -> bool {
        self.active_agent_target().as_ref() == Some(target)
            && self
                .agent_drawer_ui
                .mode_picker
                .as_ref()
                .is_some_and(|(selected, bound)| *selected == mode && bound == target)
    }

    fn browse_agent_directory(
        &mut self,
        target: &TargetBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.agent_drawer_ui.directory_picker.is_some()
            || !self.isolation_target_is_current(AgentIsolationMode::Hybrid, target)
        {
            return;
        }
        let target = target.clone();
        let text = self.agent_drawer_ui.local_directory.read(cx).value();
        let directory = PathBuf::from(text.trim());
        let initial_dir = directory.is_absolute().then_some(directory);
        let picker = folder_picker(window, "Local working directory", initial_dir);
        self.agent_drawer_ui.directory_picker = Some(cx.spawn_in(window, async move |app, cx| {
            let directory = picker.await;
            let _ = cx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.agent_drawer_ui.directory_picker = None;
                    if let Some(directory) = directory
                        && app.isolation_target_is_current(AgentIsolationMode::Hybrid, &target)
                    {
                        app.agent_drawer_ui.local_directory.update(cx, |input, cx| {
                            input.set_value(directory.to_string_lossy().into_owned(), window, cx);
                            input.focus(window, cx);
                        });
                    }
                })
            });
        }));
    }

    fn confirm_agent_isolation(
        &mut self,
        mode: AgentIsolationMode,
        target: &TargetBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.isolation_target_is_current(mode, target) {
            self.agent_drawer_ui.close_popups();
            cx.notify();
            return;
        }
        let directory = if mode == AgentIsolationMode::Hybrid {
            let text = self.agent_drawer_ui.local_directory.read(cx).value();
            Some(PathBuf::from(text.trim()))
        } else {
            None
        };
        if directory.as_ref().is_some_and(|path| !path.is_absolute()) {
            self.show_toast(
                "Enter an absolute local directory to unlock Hybrid".into(),
                None,
                cx,
            );
            return;
        }
        self.start_agent_session(mode, directory, window, cx);
        self.focus_agent_draft(window, cx);
    }

    fn agent_connect_control(&self, phase: Option<ConnectionPhase>, cx: &Context<Self>) -> Button {
        let connecting = phase.is_some_and(|phase| phase != ConnectionPhase::Disconnected);
        small_button(
            "agent-connect-pane",
            if phase.is_some() {
                "Connect Current Pane"
            } else {
                "Quick Connect"
            },
        )
        .secondary()
        .disabled(connecting)
        .when(connecting, |button| button.tooltip(phase_label(phase)))
        .on_click(cx.listener(|app, _, window, cx| match app.active_pane() {
            Some(id) if app.panes[&id].session.phase == ConnectionPhase::Disconnected => {
                app.reconnect(id, window, cx)
            }
            None => app.open_quick(window, cx),
            _ => {}
        }))
    }

    fn agent_empty_state(&self, t: RsshTokens, cx: &Context<Self>) -> Div {
        let target = self.agent_target();
        let phase = self
            .active_pane()
            .and_then(|id| self.panes.get(&id))
            .map(|pane| pane.session.phase);
        let profile = self
            .agent_profile()
            .map_or("Agent", |profile| profile.name.as_str());
        let (icon, title, description) = match (target.as_ref(), self.agent.state) {
            (None, _) => (
                IconName::SquareTerminal,
                "No terminal connected".to_owned(),
                small_text(
                    "Connect a terminal pane to use the agent.",
                    t.text_secondary,
                ),
            ),
            (Some(target), AcpSessionState::Starting) => (
                IconName::Bot,
                format!("Connecting to {profile}…"),
                small_text(
                    format!(
                        "{} · {}",
                        endpoint(target),
                        mode_label(self.agent.isolation)
                    ),
                    t.text_secondary,
                )
                .font(font(cx.theme().mono_font_family.clone())),
            ),
            (Some(target), AcpSessionState::Closed) => (
                IconName::Bot,
                format!("Start a session on {}", endpoint(target)),
                small_text("Use + to start an agent session.", t.text_secondary),
            ),
            (Some(target), _) => (
                IconName::Bot,
                format!("Ready on {}", endpoint(target)),
                small_text("Attach context or ask a question.", t.text_secondary),
            ),
        };
        div()
            .flex()
            .flex_1()
            .flex_shrink_0()
            .flex_col()
            .items_center()
            .justify_center()
            .text_center()
            .gap(px(10.))
            .px(px(20.))
            .py(px(32.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(32.))
                    .rounded(px(8.))
                    .bg(t.bg_elevated)
                    .border_1()
                    .border_color(t.border_subtle)
                    .child(
                        Icon::new(icon)
                            .with_size(px(16.))
                            .text_color(t.accent_primary),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(13.))
                    .text_color(t.text_primary)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(description.w_full().truncate())
            .when(target.is_none(), |empty| {
                empty.child(self.agent_connect_control(phase, cx))
            })
    }

    fn agent_timeline(&self, t: RsshTokens, cx: &Context<Self>) -> impl gpui_kit::IntoElement {
        let pane = self.active_pane().and_then(|id| self.panes.get(&id));
        let agent_transport = self.agent.transport_diagnostics();
        let transport_diagnostics =
            agent_transport.or_else(|| pane?.session.transport_diagnostics());
        let has_diagnostics = agent_transport.is_some()
            || !self.agent.entries.is_empty()
            || !self.agent.stderr.is_empty()
            || !self.agent.errors.is_empty()
            || transport_diagnostics
                .is_some_and(|transport| transport.disconnect_summary().is_some())
            || pane.is_some_and(|pane| pane.session.disconnect_reason().is_some());
        let speaker = self
            .agent_profile()
            .map_or("Agent", |profile| profile.name.as_str());
        let mut show_speaker = true;
        div()
            .id("agent-timeline")
            .track_focus(&self.agent_drawer_ui.timeline_focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|app, _, window, cx| {
                    if !window.default_prevented() {
                        app.agent_drawer_ui.timeline_focus.focus(window, cx);
                    }
                }),
            )
            .min_h_0()
            .flex_1()
            .overflow_y_scroll()
            .track_scroll(&self.agent_drawer_ui.scroll)
            .p_3()
            .flex()
            .flex_col()
            .gap_3()
            .when(self.agent.entries.is_empty(), |timeline| {
                timeline.child(self.agent_empty_state(t, cx))
            })
            .children(self.agent.entries.iter().enumerate().map(|(index, entry)| {
                let turn_speaker = match entry {
                    AgentEntry::User { .. } => {
                        show_speaker = true;
                        None
                    }
                    AgentEntry::Message(_) if std::mem::take(&mut show_speaker) => Some(speaker),
                    _ => None,
                };
                self.agent_timeline_entry(index, entry, turn_speaker, t, cx)
            }))
            .when(has_diagnostics, |timeline| {
                timeline.child(self.agent_diagnostics(transport_diagnostics, t, cx))
            })
    }

    fn agent_timeline_entry(
        &self,
        index: usize,
        entry: &AgentEntry,
        speaker: Option<&str>,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> AnyElement {
        let text_id = index as u64;
        let text_order = text_id * 2;
        match entry {
            AgentEntry::User { text, contexts } => {
                let body = div()
                    .text_size(px(13.))
                    .text_color(t.text_primary)
                    .line_height(relative(1.45))
                    .child(
                        SelectableText::new(("agent-user-text", text_id), text.clone())
                            .document_order(text_order),
                    );
                let copy = timeline_copy_button(
                    ("agent-copy-user", text_id),
                    "Copy message",
                    move |app| match app.agent.entries.get(index) {
                        Some(AgentEntry::User { text, .. }) => Some(text.clone()),
                        _ => None,
                    },
                    t,
                    cx,
                );
                let message = div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap_1()
                    .ml(px(16.))
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(10.))
                    .bg(t.bg_active)
                    .border_1()
                    .border_color(t.border_subtle);
                let top = div().flex().items_start().gap_1();
                if contexts.is_empty() {
                    message.child(top.child(body.flex_1().min_w_0()).child(copy))
                } else {
                    message
                        .child(
                            top.child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_1()
                                    .children(contexts.iter().map(|kind| {
                                        let label = match kind {
                                            AgentContextKind::Recent => "Recent 100",
                                            _ => kind.label(),
                                        };
                                        scope_tag(label, t.accent_primary, t.accent_subtle)
                                    })),
                            )
                            .child(copy),
                        )
                        .child(body)
                }
                .into_any_element()
            }
            AgentEntry::Message(text) => div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap_1()
                .px(px(4.))
                .py(px(2.))
                .when_some(speaker, |message, speaker| {
                    message.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.text_muted)
                                    .truncate()
                                    .child(speaker.to_owned()),
                            )
                            .child(timeline_copy_button(
                                ("agent-copy-response", text_id),
                                "Copy message",
                                move |app| {
                                    let entries = app.agent.entries.get(index..)?;
                                    Some(
                                        entries
                                            .iter()
                                            .take_while(|entry| {
                                                !matches!(entry, AgentEntry::User { .. })
                                            })
                                            .filter_map(|entry| match entry {
                                                AgentEntry::Message(text) => Some(text.as_str()),
                                                _ => None,
                                            })
                                            .collect(),
                                    )
                                },
                                t,
                                cx,
                            )),
                    )
                })
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(t.text_primary)
                        .line_height(relative(1.5))
                        .child(
                            SelectableText::new(("agent-response-text", text_id), text.clone())
                                .document_order(text_order),
                        ),
                )
                .into_any_element(),
            AgentEntry::Thought(text) => {
                let expanded = self.agent_drawer_ui.expanded_entries.contains(&index);
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .items_start()
                    .gap_1()
                    .child(self.agent_entry_disclosure(
                        index,
                        "Thought",
                        expanded,
                        t.text_muted,
                        cx,
                    ))
                    .when(expanded, |thought| {
                        thought.child(
                            small_selectable_text(
                                ("agent-thought-text", text_id),
                                text.clone(),
                                text_order,
                                t.text_secondary,
                            )
                            .ml(px(4.))
                            .pl(px(10.))
                            .border_l_2()
                            .border_color(t.border_subtle),
                        )
                    })
                    .into_any_element()
            }
            AgentEntry::Tool { id, title, status } => {
                let expanded = self.agent_drawer_ui.expanded_entries.contains(&index);
                let (label, color) = tool_state(status.as_ref(), t);
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap_1()
                    .rounded(px(8.))
                    .bg(t.bg_elevated)
                    .border_1()
                    .border_color(t.border_subtle)
                    .px(px(10.))
                    .py(px(7.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(self.agent_entry_disclosure(
                                index,
                                title,
                                expanded,
                                t.text_secondary,
                                cx,
                            ))
                            .child(scope_tag(label, color, color.opacity(0.12)).flex_shrink_0()),
                    )
                    .when(expanded, |card| {
                        card.child(
                            small_selectable_text(
                                ("agent-tool-call-id-text", text_id),
                                format!("Call ID · {id}"),
                                text_order,
                                t.text_secondary,
                            )
                            .rounded(px(6.))
                            .bg(t.bg_canvas)
                            .px_2()
                            .py_1()
                            .font(font(cx.theme().mono_font_family.clone())),
                        )
                    })
                    .into_any_element()
            }
            AgentEntry::Approval { request, status } => self
                .agent_approval_card(request, status, text_order, t, cx)
                .into_any_element(),
            AgentEntry::LocalBlocked { tool_name, reason } => div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .gap_1()
                .bg(t.status_error.opacity(0.08))
                .border_1()
                .border_color(t.status_error.opacity(0.30))
                .rounded(px(8.))
                .px(px(10.))
                .py(px(8.))
                .child(scope_tag(
                    "LOCAL · Blocked",
                    t.status_error,
                    t.status_error.opacity(0.12),
                ))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(tool_name.clone()),
                )
                .child(small_selectable_text(
                    ("agent-local-blocked-text", text_id),
                    reason.clone(),
                    text_order,
                    t.text_secondary,
                ))
                .into_any_element(),
            AgentEntry::Staged {
                command,
                reason,
                binding,
                status,
            } => self
                .agent_stage_card(index, command, reason.as_deref(), binding, status, t, cx)
                .into_any_element(),
        }
    }

    fn agent_entry_disclosure(
        &self,
        index: usize,
        label: &str,
        expanded: bool,
        color: Hsla,
        cx: &Context<Self>,
    ) -> Button {
        Button::new(("agent-entry-disclosure", index as u64))
            .ghost()
            .small()
            .compact()
            .h(px(18.))
            .px_0()
            .min_w_0()
            .flex_shrink_1()
            .overflow_hidden()
            .accessibility_label(label.to_owned())
            .aria_expanded(expanded)
            .icon(Icon::new(disclosure_icon(expanded)).text_color(color))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color)
                    .child(label.to_owned()),
            )
            .on_click(cx.listener(move |app, _, _, cx| {
                if !app.agent_drawer_ui.expanded_entries.remove(&index) {
                    app.agent_drawer_ui.expanded_entries.insert(index);
                }
                cx.notify();
            }))
    }

    fn agent_approval_card(
        &self,
        request: &ApprovalRequest,
        status: &ApprovalStatus,
        text_order: u64,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Div {
        let request_id = request.request_id;
        let (scope, emphasis, border_alpha) = match request.scope {
            ApprovalScope::Local => ("LOCAL".to_owned(), t.status_error, 0.45),
            ApprovalScope::Remote { .. } => (
                format!("REMOTE · {}", endpoint(&request.binding.target)),
                t.accent_primary,
                0.35,
            ),
        };
        let scope = scope_tag(scope, emphasis, emphasis.opacity(0.12))
            .min_w_0()
            .truncate();
        let result = match status {
            ApprovalStatus::Pending => None,
            ApprovalStatus::Decided(
                ApprovalDecision::AllowOnce | ApprovalDecision::AllowForSession,
            ) => Some(("Allowed", t.status_connected)),
            ApprovalStatus::Decided(ApprovalDecision::Deny) => Some(("Denied", t.status_error)),
            ApprovalStatus::Expired => Some(("Expired", t.text_secondary)),
        };
        if let Some((label, color)) = result {
            return audit_card(t)
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(scope)
                        .child(scope_tag(label, color, color.opacity(0.12)).flex_shrink_0()),
                )
                .child(small_text(request.tool_name.clone(), t.text_secondary).truncate());
        }

        div()
            .relative()
            .overflow_hidden()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .items_start()
            .gap_1()
            .rounded(px(10.))
            .border_1()
            .border_color(emphasis.opacity(border_alpha))
            .bg(t.bg_elevated)
            .pl(px(12.))
            .pr(px(10.))
            .py(px(8.))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(px(3.))
                    .bg(emphasis),
            )
            .child(scope.max_w_full())
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(t.text_primary)
                    .font_weight(FontWeight::MEDIUM)
                    .child(request.tool_name.clone()),
            )
            .child(small_selectable_text(
                ("agent-approval-description-text", request_id),
                request.description.clone(),
                text_order,
                t.text_secondary,
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        small_button(("agent-approve-once", request_id), "Allow Once")
                            .custom(
                                ButtonCustomVariant::new(cx)
                                    .color(t.accent_primary)
                                    .foreground(t.accent_primary)
                                    .hover(t.accent_primary.opacity(0.26))
                                    .active(t.accent_primary.opacity(0.32)),
                            )
                            .on_click(cx.listener(move |app, _, _, cx| {
                                app.respond_agent_approval(
                                    request_id,
                                    ApprovalDecision::AllowOnce,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        small_button(("agent-approve-session", request_id), "Allow in Session")
                            .secondary()
                            .outline()
                            .tooltip("Allow this tool type for the session")
                            .on_click(cx.listener(move |app, _, _, cx| {
                                app.respond_agent_approval(
                                    request_id,
                                    ApprovalDecision::AllowForSession,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        small_button(("agent-deny", request_id), "Deny")
                            .custom(
                                ButtonCustomVariant::new(cx)
                                    .foreground(t.status_error)
                                    .hover(t.status_error.opacity(0.12))
                                    .active(t.status_error.opacity(0.20)),
                            )
                            .on_click(cx.listener(move |app, _, _, cx| {
                                app.respond_agent_approval(request_id, ApprovalDecision::Deny, cx);
                            })),
                    ),
            )
    }

    fn agent_stage_card(
        &self,
        index: usize,
        command: &str,
        reason: Option<&str>,
        binding: &SessionBinding,
        status: &StageStatus,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Div {
        let result = match status {
            StageStatus::Pending => None,
            StageStatus::Filled => Some(("Filled", t.status_connected)),
            StageStatus::Ignored => Some(("Ignored", t.text_secondary)),
            StageStatus::Expired => Some(("Expired", t.text_secondary)),
        };
        if let Some((label, color)) = result {
            return audit_card(t)
                .items_center()
                .gap_2()
                .child(
                    small_text(
                        if command.is_empty() {
                            "Command preview"
                        } else {
                            command
                        }
                        .to_owned(),
                        t.text_secondary,
                    )
                    .font(font(cx.theme().mono_font_family.clone()))
                    .flex_1()
                    .min_w_0()
                    .truncate(),
                )
                .child(scope_tag(label, color, color.opacity(0.12)).flex_shrink_0());
        }

        let fill_binding = binding.clone();
        let ignore_binding = binding.clone();
        let text_id = index as u64;
        let text_order = text_id * 2;
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(6.))
            .rounded(px(10.))
            .border_1()
            .border_color(t.border_subtle_solid)
            .bg(t.bg_elevated)
            .p(px(10.))
            .text_color(t.text_primary)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        scope_tag(
                            format!("REMOTE · {}", endpoint(&binding.target)),
                            t.accent_primary,
                            t.accent_subtle,
                        )
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                    )
                    .child(timeline_copy_button(
                        ("agent-copy-command", text_id),
                        "Copy command",
                        move |app| match app.agent.entries.get(index) {
                            Some(AgentEntry::Staged {
                                command,
                                status: StageStatus::Pending,
                                ..
                            }) => Some(command.clone()),
                            _ => None,
                        },
                        t,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_start()
                    .rounded(px(6.))
                    .bg(t.bg_canvas)
                    .border_1()
                    .border_color(t.border_subtle)
                    .p_2()
                    .text_size(px(12.))
                    .font(font(cx.theme().mono_font_family.clone()))
                    .child(div().flex_shrink_0().text_color(t.text_muted).child("$ "))
                    .child(
                        div().flex_1().min_w_0().child(
                            SelectableText::new(
                                ("agent-staged-command-text", text_id),
                                command.to_owned(),
                            )
                            .document_order(text_order),
                        ),
                    ),
            )
            .when_some(reason, |card, reason| {
                card.child(small_selectable_text(
                    ("agent-staged-reason-text", text_id),
                    reason.to_owned(),
                    text_order + 1,
                    t.text_secondary,
                ))
            })
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        small_button(("agent-fill-command", index as u64), "Fill Terminal")
                            .secondary()
                            .tooltip("Insert into terminal without pressing Enter")
                            .on_click(cx.listener(move |app, _, window, cx| {
                                app.handle_agent_stage(index, &fill_binding, true, window, cx);
                            })),
                    )
                    .child(
                        small_button(("agent-ignore-command", index as u64), "Ignore").on_click(
                            cx.listener(move |app, _, window, cx| {
                                app.handle_agent_stage(index, &ignore_binding, false, window, cx);
                            }),
                        ),
                    ),
            )
    }

    fn agent_diagnostics(
        &self,
        transport_diagnostics: Option<&TransportDiagnostics>,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Div {
        let expanded = self.agent_drawer_ui.show_diagnostics;
        let error_count = self.agent.errors.len();
        let text_order = self.agent.entries.len() as u64 * 2;
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_1()
            .rounded(px(8.))
            .bg(t.bg_elevated)
            .border_1()
            .border_color(if error_count > 0 {
                t.status_error.opacity(0.30)
            } else {
                t.border_subtle
            })
            .px(px(8.))
            .py(px(4.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        small_button("agent-diagnostics", "Diagnostics")
                            .icon(disclosure_icon(expanded))
                            .aria_expanded(expanded)
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.agent_drawer_ui.show_diagnostics =
                                    !app.agent_drawer_ui.show_diagnostics;
                                cx.notify();
                            })),
                    )
                    .when(error_count > 0, |row| {
                        let errors = if error_count == 1 { "error" } else { "errors" };
                        row.child(scope_tag(
                            format!("{error_count} {errors}"),
                            t.status_error,
                            t.status_error.opacity(0.12),
                        ))
                    }),
            )
            .when(expanded, |card| {
                card.children(self.agent.errors.iter().enumerate().map(|(index, error)| {
                    small_selectable_text(
                        ("agent-diagnostic-error-text", index as u64),
                        error.clone(),
                        text_order + index as u64,
                        t.text_primary,
                    )
                }))
                .when(!self.agent.stderr.is_empty(), |card| {
                    card.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(small_text("stderr", t.text_secondary))
                            .child(timeline_copy_button(
                                "agent-copy-stderr",
                                "Copy stderr",
                                |app| Some(app.agent.stderr.clone()),
                                t,
                                cx,
                            )),
                    )
                    .child(
                        small_selectable_text(
                            "agent-stderr-text",
                            self.agent.stderr.clone(),
                            text_order + error_count as u64,
                            t.text_primary,
                        )
                        .font(font(cx.theme().mono_font_family.clone()))
                        .rounded(px(6.))
                        .bg(t.bg_canvas)
                        .p_2()
                        .max_h(px(160.))
                        .id("agent-stderr")
                        .overflow_y_scroll(),
                    )
                })
                .when_some(transport_diagnostics, |card, diagnostics| {
                    let text = transport_diagnostic_text(
                        diagnostics.id().get(),
                        diagnostics.disconnect_summary(),
                    );
                    card.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                small_selectable_text(
                                    "agent-transport-diagnostic-text",
                                    text.clone(),
                                    text_order + error_count as u64 + 1,
                                    t.text_primary,
                                )
                                .flex_1()
                                .min_w_0(),
                            )
                            .child(timeline_copy_button(
                                "agent-copy-transport-diagnostic",
                                "Copy transport diagnostics",
                                move |_| Some(text.clone()),
                                t,
                                cx,
                            )),
                    )
                })
                .when_some(diagnostics::log_path().ok(), |card, path| {
                    let display = display_path(path.clone());
                    let reveal = path.clone();
                    card.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                small_selectable_text(
                                    "agent-diagnostic-log-path",
                                    format!("Diagnostic log\n{}", display.display()),
                                    text_order + error_count as u64 + 2,
                                    t.text_primary,
                                )
                                .flex_1()
                                .min_w_0(),
                            )
                            .child(
                                icon_button("agent-copy-log-path", IconName::Copy, "Copy log path")
                                    .on_click(cx.listener(move |app, _, _, cx| {
                                        app.copy_path(path.clone(), cx);
                                        app.show_toast("Copied to clipboard".into(), None, cx);
                                    })),
                            )
                            .child(
                                icon_button(
                                    "agent-reveal-diagnostic-log",
                                    IconName::FolderOpen,
                                    "Reveal diagnostic log",
                                )
                                .on_click(cx.listener(
                                    move |app, _, _, cx| {
                                        app.reveal_path(reveal.clone(), cx);
                                    },
                                )),
                            ),
                    )
                })
            })
    }

    fn agent_composer(
        &self,
        target: Option<&TargetBinding>,
        active: Option<&TargetBinding>,
        width: f32,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Div {
        let has_target = target.is_some();
        let chips = &self.agent.chips;
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(t.border_subtle)
            .bg(t.bg_sidebar)
            .when_some(
                target.filter(|bound| Some(*bound) != active),
                |composer, bound| {
                    let bound = bound.clone();
                    let pane = PaneId(bound.pane_id);
                    let label = self.pane_label(pane);
                    let details =
                        format!("{label} · {} · Pane {}", endpoint(&bound), bound.pane_id);
                    composer.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(t.text_secondary)
                                    .child(format!("Bound to {label}")),
                            )
                            .child(
                                small_button("agent-go-to-pane", "Go to pane")
                                    .tooltip(details)
                                    .on_click(cx.listener(move |app, _, window, cx| {
                                        if app.agent.target() == Some(&bound)
                                            && app.agent_target().as_ref() == Some(&bound)
                                        {
                                            app.select_pane(pane, window, cx);
                                        }
                                    })),
                            ),
                    )
                },
            )
            .when(!chips.is_empty(), |composer| {
                composer.child(div().flex().flex_wrap().gap_1().children(
                    chips.iter().enumerate().map(|(index, chip)| {
                        let kind = chip.kind;
                        let tooltip = format!(
                            "{} · {} · Pane {} · Click to remove",
                            kind.label(),
                            endpoint(&chip.source),
                            chip.source.pane_id
                        );
                        small_button(("agent-remove-context", index as u64), kind.label())
                            .h(px(22.0))
                            .px(px(6.0))
                            .rounded(px(6.0))
                            .bg(t.bg_elevated)
                            .border_1()
                            .border_color(t.border_subtle)
                            .icon(IconName::Close)
                            .tooltip(tooltip)
                            .max_w_full()
                            .overflow_hidden()
                            .on_click(cx.listener(move |app, _, window, cx| {
                                if let Some(index) =
                                    app.agent.chips.iter().position(|chip| chip.kind == kind)
                                {
                                    app.remove_agent_context(index, cx);
                                }
                                app.focus_agent_draft(window, cx);
                            }))
                    }),
                ))
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(8.0))
                    .rounded(px(10.0))
                    .bg(t.bg_elevated)
                    .border_1()
                    .border_color(t.border_subtle_solid)
                    .child(
                        Textarea::new(&self.agent_drawer_ui.prompt)
                            .small()
                            .appearance(false)
                            .disabled(!has_target)
                            .aria_label("Agent message"),
                    )
                    .child(self.agent_composer_toolbar(has_target, width, t, cx)),
            )
    }

    fn agent_composer_toolbar(
        &self,
        has_target: bool,
        width: f32,
        t: RsshTokens,
        cx: &Context<Self>,
    ) -> Div {
        let state = self.agent.state;
        let busy = matches!(state, AcpSessionState::Starting | AcpSessionState::Running);
        let can_send = has_target
            && state == AcpSessionState::Ready
            && !self
                .agent_drawer_ui
                .prompt
                .read(cx)
                .value()
                .trim()
                .is_empty();
        let attach_style = ButtonCustomVariant::new(cx)
            .foreground(t.text_secondary)
            .hover_foreground(t.text_primary)
            .hover(t.bg_hover)
            .active(t.bg_active);
        let attachments = [
            (
                "agent-attach-selection",
                if width >= 400. {
                    "+ Selection"
                } else {
                    "+ Sel"
                },
                "Attach terminal selection",
                AgentContextKind::Selection,
            ),
            (
                "agent-attach-visible",
                if width >= 400. {
                    "+ Viewport"
                } else {
                    "+ View"
                },
                "Attach visible viewport",
                AgentContextKind::Visible,
            ),
            (
                "agent-attach-recent",
                if width >= 400. {
                    "+ 100 lines"
                } else {
                    "+ 100L"
                },
                "Attach recent 100 lines",
                AgentContextKind::Recent,
            ),
        ];
        let action = if busy {
            small_button("agent-stop-turn", "Stop")
                .h(px(22.))
                .rounded(px(6.))
                .custom(
                    ButtonCustomVariant::new(cx)
                        .foreground(t.status_error)
                        .color(t.status_error)
                        .hover(t.status_error.opacity(0.20))
                        .active(t.status_error.opacity(0.25)),
                )
                .tooltip("Esc to stop")
                .on_click(cx.listener(|app, _, _, cx| {
                    app.cancel_agent_turn(cx);
                }))
        } else {
            small_button("agent-send-message", "Send")
                .h(px(22.))
                .rounded(px(6.))
                .primary()
                .disabled(!can_send)
                .tooltip("Enter to send · Shift+Enter for newline")
                .on_click(cx.listener(|app, _, window, cx| app.send_agent_draft(window, cx)))
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .child(div().flex().flex_row().flex_nowrap().gap(px(4.0)).children(
                attachments.into_iter().map(|(id, label, tooltip, kind)| {
                    Button::new(id)
                        .small()
                        .compact()
                        .h(px(22.0))
                        .rounded(px(6.0))
                        .custom(attach_style)
                        .child(div().text_size(px(11.0)).whitespace_nowrap().child(label))
                        .accessibility_label(tooltip)
                        .tooltip(tooltip)
                        .disabled(!self.agent_context_available(kind))
                        .on_click(cx.listener(move |app, _, window, cx| {
                            app.add_agent_context_from_palette(kind, window, cx);
                        }))
                }),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .gap(px(4.))
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_size(px(10.5))
                            .text_color(t.text_muted)
                            .child(if busy { "Esc" } else { "Enter" }),
                    )
                    .child(action),
            )
    }
}

fn small_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    Button::new(id).label(label).ghost().small().compact()
}

fn icon_button(id: &'static str, icon: IconName, label: &'static str) -> Button {
    Button::new(id)
        .icon(icon)
        .tooltip(label)
        .accessibility_label(label)
        .small()
        .ghost()
        .size(px(24.))
        .rounded(px(6.))
        .flex_shrink_0()
}

fn transport_diagnostic_text(id: u64, summary: Option<DisconnectSummary>) -> String {
    let ids = format!(
        "Transport ID · {id}\nInstance ID · {}",
        diagnostics::instance_id()
    );
    match summary {
        Some(summary) => format!("{ids}\n{summary}"),
        None => ids,
    }
}

#[cfg(test)]
#[test]
fn transport_diagnostic_text_includes_both_log_correlation_ids() {
    let text = transport_diagnostic_text(19, None);
    assert_eq!(
        text,
        format!(
            "Transport ID · 19\nInstance ID · {}",
            diagnostics::instance_id()
        )
    );
}

fn timeline_copy_button(
    id: impl Into<ElementId>,
    label: &'static str,
    text: impl Fn(&AppView) -> Option<String> + 'static,
    t: RsshTokens,
    cx: &Context<AppView>,
) -> Button {
    Button::new(id)
        .small()
        .custom(
            ButtonCustomVariant::new(cx)
                .foreground(t.text_muted)
                .hover_foreground(t.text_primary)
                .hover(t.bg_hover)
                .active(t.bg_hover),
        )
        .size(px(22.))
        .p_0()
        .rounded(px(5.))
        .cursor_pointer()
        .flex_shrink_0()
        .child(Icon::new(IconName::Copy).with_size(px(12.)))
        .tooltip(label)
        .accessibility_label(label)
        .on_click(cx.listener(move |app, _, _, cx| {
            cx.stop_propagation();
            if let Some(text) = text(app) {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                app.show_toast("Copied to clipboard".into(), None, cx);
            }
        }))
}

fn drawer_header_badge(label: impl Into<SharedString>, color: Hsla, background: Hsla) -> Div {
    div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .text_size(px(10.5))
        .text_color(color)
        .bg(background)
        .rounded(px(4.))
        .px(px(4.))
        .child(label.into())
}

fn drawer_capsule(
    id: &'static str,
    label: &str,
    isolation: Option<AgentIsolationMode>,
    expanded: bool,
    disabled: bool,
    t: RsshTokens,
    cx: &Context<AppView>,
) -> Button {
    let (color, background, border) = if isolation == Some(AgentIsolationMode::Hybrid) {
        (
            t.status_connecting,
            t.status_connecting.opacity(0.12),
            t.status_connecting.opacity(0.30),
        )
    } else {
        (t.text_primary, t.bg_elevated, t.border_subtle)
    };
    let flexible = isolation.is_none();
    Button::new(id)
        .small()
        .custom(
            ButtonCustomVariant::new(cx)
                .color(border)
                .foreground(color)
                .hover(t.bg_hover)
                .active(t.bg_active),
        )
        .accessibility_label(label.to_owned())
        .aria_expanded(expanded)
        .disabled(disabled)
        .when(disabled, |button| button.opacity(0.5))
        .h(px(24.))
        .rounded(px(6.))
        .px(px(7.))
        .min_w_0()
        .border_1()
        .border_color(border)
        .bg(background)
        .when(flexible, |button| button.flex_1())
        .when(!flexible, |button| {
            button
                .flex_shrink_0()
                .icon(drawer_shield().text_color(color))
        })
        .child(
            div()
                .flex()
                .when(flexible, |row| row.flex_1())
                .min_w_0()
                .items_center()
                .gap(px(4.))
                .child(
                    div()
                        .when(flexible, |label| label.flex_1())
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(color)
                        .child(label.to_owned()),
                )
                .child(
                    Icon::new(disclosure_icon(expanded))
                        .with_size(px(11.))
                        .text_color(t.text_muted)
                        .flex_shrink_0(),
                ),
        )
}

fn isolation_segment(
    mode: AgentIsolationMode,
    selected: bool,
    light: bool,
    t: RsshTokens,
) -> Stateful<Div> {
    let (background, border, shield) = match mode {
        AgentIsolationMode::StrictRemote => (
            if light { t.bg_elevated } else { t.bg_active },
            t.border_subtle_solid,
            t.accent_primary,
        ),
        AgentIsolationMode::Hybrid => (
            t.status_connecting.opacity(0.14),
            t.status_connecting.opacity(0.34),
            t.status_connecting,
        ),
    };
    let label = mode_label(mode);
    div()
        .id(("agent-mode-choice", mode as u64))
        .role(Role::Tab)
        .aria_label(label)
        .aria_selected(selected)
        .tab_index(0)
        .h(px(28.))
        .flex_1()
        .rounded(px(6.))
        .text_size(px(12.))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(5.))
        .cursor_pointer()
        .when(selected, |tab| {
            tab.bg(background)
                .border_1()
                .border_color(border)
                .text_color(t.text_primary)
                .font_weight(FontWeight::SEMIBOLD)
                .child(
                    drawer_shield()
                        .with_size(px(12.))
                        .text_color(shield)
                        .flex_shrink_0(),
                )
        })
        .when(!selected, |tab| {
            tab.text_color(t.text_muted)
                .font_weight(FontWeight::MEDIUM)
                .hover(move |style| {
                    style
                        .bg(t.bg_hover.opacity(0.6))
                        .text_color(t.text_secondary)
                })
        })
        .child(label)
}

fn isolation_dot(color: Hsla) -> Div {
    div().size(px(6.)).flex_shrink_0().rounded_full().bg(color)
}

fn adapter_can_run_local_tools(profile: &AgentProfile) -> bool {
    profile.adapter_kind != AgentAdapterKind::ClaudeAgentAcp || !profile.disable_builtin_local_tools
}

fn strict_remote_options(profile: Option<&AgentProfile>, t: RsshTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(10.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(t.text_secondary)
                .line_height(relative(1.45))
                .child(
                    "Agent can only invoke approved SSH tools on the remote host. Local filesystem stays isolated.",
                ),
        )
        .when(profile.is_some_and(adapter_can_run_local_tools), |body| {
            body.child(
                div()
                    .bg(t.status_connecting.opacity(0.08))
                    .border_1()
                    .border_color(t.status_connecting.opacity(0.24))
                    .rounded(px(7.))
                    .px(px(9.))
                    .py(px(7.))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(6.))
                    .child(isolation_dot(t.status_connecting).mt(px(5.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.5))
                            .text_color(t.text_secondary)
                            .child(gpui_kit::text!(
                                id = "agent-strict-local-tools-warning",
                                ADAPTER_LOCAL_TOOLS_WARNING
                            )),
                    ),
            )
        })
}

fn isolation_action(id: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .tab_index(0)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h(px(28.))
        .rounded(px(6.))
        .cursor_pointer()
        .child(label)
}

fn drawer_shield() -> Icon {
    let path = AssetIconName::Shield.path();
    let data = DrawerAssets.load(path.as_ref()).ok().flatten();
    match data {
        Some(data) => Icon::default().data(data.as_ref()),
        None => Icon::new(AssetIconName::Shield),
    }
}

fn picker_list(id: &'static str, scroll: &ScrollHandle) -> gpui_kit::Stateful<Div> {
    div()
        .id(id)
        .min_h_0()
        .max_h(px(MAX_POPUP_CONTENT_HEIGHT))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .p(px(4.))
        .flex()
        .flex_col()
        .gap(px(2.))
}

fn picker_option(
    id: impl Into<ElementId>,
    label: &str,
    selected: bool,
    t: RsshTokens,
    cx: &Context<AppView>,
) -> Button {
    Button::new(id)
        .small()
        .custom(
            ButtonCustomVariant::new(cx)
                .foreground(t.text_primary)
                .hover(t.bg_hover)
                .active(t.bg_active),
        )
        .accessibility_label(if selected {
            format!("{label} (selected)")
        } else {
            label.to_owned()
        })
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(6.))
        .when(selected, |button| button.bg(t.bg_active))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .child(label.to_owned()),
                )
                .when(selected, |row| {
                    row.child(
                        Icon::new(IconName::Check)
                            .with_size(px(12.))
                            .text_color(t.accent_primary)
                            .flex_shrink_0(),
                    )
                }),
        )
}

pub(crate) enum ModelPickerRow<'a> {
    Group(usize, &'a str),
    Option(usize, &'a ModelOption),
}

pub(crate) fn model_picker_rows(models: &[ModelOption]) -> Vec<ModelPickerRow<'_>> {
    let mut groups: Vec<(Option<&str>, Vec<ModelPickerRow<'_>>)> = Vec::new();
    for (index, option) in models.iter().enumerate() {
        let group = option.group.as_deref().filter(|group| !group.is_empty());
        let row = ModelPickerRow::Option(index, option);
        if let Some((_, rows)) = groups.iter_mut().find(|(label, _)| *label == group) {
            rows.push(row);
        } else {
            groups.push((group, vec![row]));
        }
    }
    groups
        .into_iter()
        .enumerate()
        .flat_map(|(index, (group, options))| {
            group
                .map(|label| ModelPickerRow::Group(index, label))
                .into_iter()
                .chain(options)
        })
        .collect()
}

fn adapter_label(adapter: AgentAdapterKind) -> &'static str {
    match adapter {
        AgentAdapterKind::DeepSeekHarness => "DeepSeek Harness",
        AgentAdapterKind::CodexAcp => "Codex ACP",
        AgentAdapterKind::ClaudeAgentAcp => "Claude Code ACP",
        AgentAdapterKind::Custom => "Custom ACP",
    }
}

fn small_text(value: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .text_size(px(12.))
        .text_color(color)
        .child(value.into())
}

fn small_selectable_text(
    id: impl Into<ElementId>,
    value: impl Into<SharedString>,
    document_order: u64,
    color: Hsla,
) -> Div {
    div()
        .text_size(px(12.))
        .text_color(color)
        .child(SelectableText::new(id, value).document_order(document_order))
}

fn scope_tag(label: impl Into<SharedString>, foreground: Hsla, background: Hsla) -> Div {
    small_text(label, foreground)
        .self_start()
        .rounded(px(4.))
        .px(px(5.))
        .py(px(2.))
        .bg(background)
        .text_size(px(10.5))
        .line_height(gpui_kit::relative(1.25))
        .font_weight(FontWeight::MEDIUM)
}

fn audit_card(t: RsshTokens) -> Div {
    div()
        .flex()
        .flex_shrink_0()
        .min_w_0()
        .rounded(px(8.))
        .bg(t.bg_elevated)
        .border_1()
        .border_color(t.border_subtle)
        .px(px(8.))
        .py(px(5.))
}

fn disclosure_icon(expanded: bool) -> IconName {
    if expanded {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    }
}

fn tool_state(status: Option<&ToolCallStatus>, t: RsshTokens) -> (&'static str, Hsla) {
    match status {
        Some(ToolCallStatus::Pending) => ("Pending", t.text_secondary),
        Some(ToolCallStatus::InProgress) => ("Running", t.accent_primary),
        Some(ToolCallStatus::Completed) => ("Completed", t.status_connected),
        Some(ToolCallStatus::Failed) => ("Failed", t.status_error),
        _ => ("Reported", t.text_secondary),
    }
}

fn endpoint(target: &TargetBinding) -> String {
    format!("{}@{}", target.username, target.host)
}

fn mode_label(mode: AgentIsolationMode) -> &'static str {
    match mode {
        AgentIsolationMode::StrictRemote => "Strict Remote",
        AgentIsolationMode::Hybrid => "Hybrid",
    }
}

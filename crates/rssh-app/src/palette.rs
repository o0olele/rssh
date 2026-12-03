use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _,
    IntoElement as _, ParentElement as _, Role, StatefulInteractiveElement as _, Styled as _,
    Window, div, px, relative,
};
use rssh_config::SessionProfile;

use crate::{
    AppView,
    agent_session::AgentContextKind,
    layout::{Direction, SplitAxis},
    shell::fuzzy_match,
    theme::RsshTokens,
};

pub(crate) struct PaletteState {
    input: Entity<InputState>,
    selected: usize,
}

#[derive(Clone)]
enum Command {
    Quick,
    Connect(String),
    Profile(Box<SessionProfile>),
    Tab(usize),
    CloneSession,
    Split(SplitAxis),
    Focus(Direction),
    Sidebar,
    FocusMode,
    Search,
    Upload,
    Download,
    Import,
    Theme,
    Zoom(i8),
    Settings,
    Agent(AgentCommand),
}

#[derive(Clone, Copy)]
enum AgentCommand {
    ToggleDrawer,
    SwitchProfile,
    SwitchModel,
    Attach(AgentContextKind),
    Manage,
}

impl AgentCommand {
    fn unavailable_reason(
        self,
        context_available: impl FnOnce(AgentContextKind) -> bool,
    ) -> Option<&'static str> {
        match self {
            Self::Attach(kind) if !context_available(kind) => Some(match kind {
                AgentContextKind::Selection => "Select text in a connected pane",
                _ => "Connect a terminal pane",
            }),
            _ => None,
        }
    }
}

struct Entry {
    label: String,
    detail: String,
    command: Command,
    unavailable: Option<&'static str>,
}

impl Entry {
    fn new(label: impl Into<String>, detail: impl Into<String>, command: Command) -> Self {
        Self {
            label: label.into(),
            detail: detail.into(),
            command,
            unavailable: None,
        }
    }

    fn matches(&self, query: &str) -> bool {
        let group = match &self.command {
            Command::Profile(profile) => profile.group.as_deref().unwrap_or_default(),
            _ => "",
        };
        fuzzy_match(query, &[&self.label, &self.detail, group])
    }
}

fn agent_entries(context_available: impl Fn(AgentContextKind) -> bool) -> [Entry; 6] {
    use AgentCommand::{Attach, Manage, SwitchModel, SwitchProfile, ToggleDrawer};
    [
        ("Toggle Agent Drawer", "Ctrl+Shift+A", ToggleDrawer),
        ("Switch Agent Profile", "", SwitchProfile),
        ("Switch Agent Model", "", SwitchModel),
        (
            "Send Selection to Agent",
            "Attach selection to draft",
            Attach(AgentContextKind::Selection),
        ),
        (
            "Send Visible Terminal to Agent",
            "Attach viewport to draft",
            Attach(AgentContextKind::Visible),
        ),
        ("Manage Agents", "Settings", Manage),
    ]
    .map(|(label, detail, command)| {
        let mut entry = Entry::new(label, detail, Command::Agent(command));
        entry.unavailable = command.unavailable_reason(&context_available);
        entry
    })
}

impl AppView {
    pub(crate) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() {
            return;
        }
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Find a session or command…"));
        cx.subscribe_in(&input, window, |app, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(palette) = &mut app.palette
            {
                palette.selected = 0;
                cx.notify();
            }
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.palette = Some(PaletteState { input, selected: 0 });
        cx.notify();
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        self.focus_workspace(window, cx);
        cx.notify();
    }

    pub(crate) fn handle_palette_key(
        &mut self,
        key: &str,
        control: bool,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match (control, shift, key) {
            (false, false, "escape") | (true, false, "k") | (true, true, "p") => {
                self.close_palette(window, cx);
            }
            (false, false, "up" | "down") => {
                let count = self.palette_entries(cx).len();
                if let Some(palette) = &mut self.palette
                    && count > 0
                {
                    let step = if key == "down" { 1 } else { count - 1 };
                    palette.selected = (palette.selected + step) % count;
                    cx.notify();
                }
            }
            (false, false, "enter") => {
                if let Some(palette) = &self.palette
                    && let Some(entry) = self.palette_entries(cx).into_iter().nth(palette.selected)
                {
                    self.run_palette_command(entry.command, window, cx);
                }
            }
            _ => return false,
        }
        true
    }

    fn palette_entries(&self, cx: &Context<Self>) -> Vec<Entry> {
        let Some(palette) = &self.palette else {
            return Vec::new();
        };
        let value = palette.input.read(cx).value();
        let query = value.trim();
        let mut entries = Vec::new();
        if query.contains('@') || query.starts_with("ssh ") {
            entries.push(Entry::new(
                format!("Connect to {query}"),
                "SSH",
                Command::Connect(query.to_string()),
            ));
        }
        if self
            .active_pane()
            .is_some_and(|id| self.panes[&id].session.transport().is_some())
        {
            entries.push(Entry::new(
                "Clone Session",
                "Reuse SSH connection without reauthenticating · Ctrl+Shift+N",
                Command::CloneSession,
            ));
        }
        entries.extend([
            Entry::new("Quick Connect", "Ctrl+Shift+T", Command::Quick),
            Entry::new("Toggle Session Rail", "Ctrl+B", Command::Sidebar),
            Entry::new("Toggle Focus Mode", "", Command::FocusMode),
            Entry::new(
                "Split Right",
                "Ctrl+Shift+D",
                Command::Split(SplitAxis::Horizontal),
            ),
            Entry::new(
                "Split Down",
                "Ctrl+Shift+E",
                Command::Split(SplitAxis::Vertical),
            ),
            Entry::new("Focus Pane Left", "Alt+←", Command::Focus(Direction::Left)),
            Entry::new(
                "Focus Pane Right",
                "Alt+→",
                Command::Focus(Direction::Right),
            ),
            Entry::new("Focus Pane Up", "Alt+↑", Command::Focus(Direction::Up)),
            Entry::new("Focus Pane Down", "Alt+↓", Command::Focus(Direction::Down)),
            Entry::new("Find in Terminal", "Ctrl+F", Command::Search),
            Entry::new("Upload Files with rz", "Ctrl+Shift+U", Command::Upload),
            Entry::new("Download Files with sz", "Ctrl+Shift+Y", Command::Download),
            Entry::new("Import from ~/.ssh/config", "", Command::Import),
            Entry::new("Switch Obsidian Slate / Porcelain Mist", "", Command::Theme),
            Entry::new("Increase Terminal Font Size", "Ctrl+=", Command::Zoom(1)),
            Entry::new("Decrease Terminal Font Size", "Ctrl+-", Command::Zoom(-1)),
            Entry::new("Reset Terminal Font Size", "Ctrl+0", Command::Zoom(0)),
            Entry::new("Settings", "", Command::Settings),
        ]);
        entries.extend(agent_entries(|kind| self.agent_context_available(kind)));
        entries.extend(self.tabs.iter().enumerate().filter_map(|(index, tab)| {
            self.panes.get(&tab.active).map(|pane| {
                Entry::new(
                    format!("Switch to {}", pane.profile.name),
                    if index < 9 {
                        format!("Ctrl+{}", index + 1)
                    } else {
                        String::new()
                    },
                    Command::Tab(index),
                )
            })
        }));
        entries.extend(self.profiles.iter().map(|profile| {
            Entry::new(
                profile.name.clone(),
                format!("{}@{}:{}", profile.username, profile.host, profile.port),
                Command::Profile(Box::new(profile.clone())),
            )
        }));
        entries.retain(|entry| entry.matches(query));
        if entries.is_empty() && !query.is_empty() {
            entries.push(Entry::new(
                format!("Connect to {query}"),
                "SSH",
                Command::Connect(query.to_string()),
            ));
        }
        entries
    }

    fn run_palette_command(
        &mut self,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Command::Agent(command) = &command
            && command
                .unavailable_reason(|kind| self.agent_context_available(kind))
                .is_some()
        {
            return;
        }
        self.close_palette(window, cx);
        match command {
            Command::Quick => self.open_quick(window, cx),
            Command::Connect(target) => self.quick_connect(&target, window, cx),
            Command::Profile(profile) => self.connect_profile(*profile, window, cx),
            Command::Tab(index) => self.select_tab(index, window, cx),
            Command::CloneSession => self.clone_active(window, cx),
            Command::Split(axis) => self.split(axis, window, cx),
            Command::Focus(direction) => self.focus_direction(direction, window, cx),
            Command::Sidebar => self.toggle_sidebar(cx),
            Command::FocusMode => {
                self.focus_mode = !self.focus_mode;
                cx.notify();
            }
            Command::Search => {
                if let Some(pane) = self.active_pane().and_then(|id| self.panes.get(&id)) {
                    pane.view
                        .update(cx, |view, cx| view.toggle_search(window, cx));
                }
            }
            Command::Upload => self.manual_upload(window, cx),
            Command::Download => self.manual_download(window, cx),
            Command::Import => self.import_openssh(window, cx),
            Command::Theme => self.toggle_theme(cx),
            Command::Zoom(amount) => self.zoom(amount, cx),
            Command::Settings => self.open_settings(window, cx),
            Command::Agent(AgentCommand::ToggleDrawer) => self.toggle_agent_drawer(window, cx),
            Command::Agent(AgentCommand::SwitchProfile) => {
                self.open_agent_profile_picker(window, cx);
            }
            Command::Agent(AgentCommand::SwitchModel) => {
                self.open_agent_model_picker(window, cx);
            }
            Command::Agent(AgentCommand::Attach(kind)) => {
                self.add_agent_context_from_palette(kind, window, cx);
            }
            Command::Agent(AgentCommand::Manage) => self.open_agent_settings(window, cx),
        }
    }

    pub(crate) fn render_palette(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let palette = self.palette.as_ref()?;
        let tokens = RsshTokens::new(self.settings.theme);
        let entries = self.palette_entries(cx);
        let end = entries.len().min((palette.selected / 9 + 1) * 9);
        let start = palette.selected / 9 * 9;
        let options = entries
            .into_iter()
            .enumerate()
            .skip(start)
            .take(end.saturating_sub(start))
            .map(|(index, entry)| {
                let active = index == palette.selected;
                let available = entry.unavailable.is_none();
                let row = div()
                    .id(("palette-entry", index))
                    .role(Role::Button)
                    .aria_label(entry.label.clone())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .min_h(px(32.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .text_color(if available {
                        tokens.text_primary
                    } else {
                        tokens.text_secondary
                    })
                    .bg(if active {
                        tokens.bg_active
                    } else {
                        tokens.bg_elevated
                    })
                    .child(
                        div()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .text_ellipsis()
                            .font_weight(FontWeight::MEDIUM)
                            .child(entry.label),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.5))
                            .text_color(tokens.text_secondary)
                            .child(entry.unavailable.map_or(entry.detail, str::to_owned)),
                    );
                if let Some(reason) = entry.unavailable {
                    row.aria_description(reason)
                } else {
                    row.cursor_pointer()
                        .hover(move |style| style.bg(tokens.bg_hover))
                        .on_click(cx.listener(move |app, _, window, cx| {
                            app.run_palette_command(entry.command.clone(), window, cx);
                        }))
                }
            });
        Some(
            div()
                .id("command-palette-scrim")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .bg(tokens.bg_canvas.opacity(0.64))
                .on_click(cx.listener(|app, _, window, cx| app.close_palette(window, cx)))
                .child(
                    div()
                        .id("command-palette")
                        .occlude()
                        .w(px(560.))
                        .max_w(relative(0.94))
                        .rounded(px(12.))
                        .border_1()
                        .border_color(tokens.border_subtle_solid)
                        .shadow_lg()
                        .bg(tokens.bg_elevated)
                        .p(px(8.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(Input::new(&palette.input).aria_label("Command Palette"))
                        .child(div().flex().flex_col().gap(px(2.)).children(options)),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_search_finds_all_agent_commands() {
        let entries = agent_entries(|_| false);
        for (query, label) in [
            ("agt drw", "Toggle Agent Drawer"),
            ("swt agt prf", "Switch Agent Profile"),
            ("swt agt mdl", "Switch Agent Model"),
            ("snd slct agt", "Send Selection to Agent"),
            ("vis term agt", "Send Visible Terminal to Agent"),
            ("mng agts", "Manage Agents"),
        ] {
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.matches(query) && entry.label == label),
                "query {query:?} did not find {label:?}"
            );
        }
    }

    #[test]
    fn palette_context_commands_follow_the_bound_pane_availability() {
        let disconnected = agent_entries(|_| false);
        assert!(disconnected[0].unavailable.is_none());
        assert!(disconnected[1].unavailable.is_none());
        assert!(disconnected[2].unavailable.is_none());
        assert!(disconnected[3].unavailable.is_some());
        assert!(disconnected[4].unavailable.is_some());
        assert!(disconnected[5].unavailable.is_none());

        let no_selection = agent_entries(|kind| matches!(kind, AgentContextKind::Visible));
        assert!(no_selection[3].unavailable.is_some());
        assert!(no_selection[4].unavailable.is_none());

        assert!(
            agent_entries(|_| true)
                .iter()
                .all(|entry| entry.unavailable.is_none())
        );
    }
}

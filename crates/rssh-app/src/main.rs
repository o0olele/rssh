#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod agent_drawer;
mod agent_session;
mod dialogs;
mod layout;
mod palette;
mod session_manager;
mod shell;
mod terminal_view;
mod theme;
#[cfg(all(test, target_os = "windows"))]
mod window_tests;

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    time::Duration,
};

use agent_drawer::AgentDrawerUi;
use agent_session::{AgentSession, is_agent_drawer_shortcut};
use dialogs::Modal;
use gpui_kit::base::TextSelection;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, ClipboardItem, Context, Entity, FocusHandle,
    InteractiveElement as _, IntoElement, Keystroke, ParentElement as _, QuitMode, Render,
    Styled as _, Window, WindowBounds, WindowOptions, div, px, size,
};
use layout::{Direction, PaneId, SplitAxis, WorkspaceTab};
use palette::PaletteState;
use rssh_config::{
    AgentProfile, AppSettings, AuthConfig, ConfigStore, CredentialStore, KeyringCredentialStore,
    OpenSshImporter, SessionProfile, ThemeChoice, default_agent_profiles, parse_quick_connect,
};
use rssh_ssh::{ConnectionPhase, ResolvedAuth, SshConnectConfig, SshTransport, TransportId};
use rssh_zmodem::{TransferDirection, TransferStatus};
use session_manager::{PaneSession, SessionEvent, runtime};
use shell::ShellState;
use terminal_view::TerminalPane;
use theme::{RsshTokens, apply_rssh_theme};

#[derive(Clone)]
enum AuthMaterial {
    Password(String),
    PrivateKey {
        path: PathBuf,
        passphrase: Option<String>,
    },
    KeyboardInteractive,
}

#[derive(Clone, Copy)]
enum Placement {
    Tab,
    TabAfter(PaneId),
    Split { anchor: PaneId, axis: SplitAxis },
    Reconnect(PaneId),
}

struct AppPane {
    profile: SessionProfile,
    instance: usize,
    auth: AuthMaterial,
    generation: u64,
    session: PaneSession,
    view: Entity<TerminalPane>,
}

struct Toast {
    id: u64,
    message: String,
    path: Option<PathBuf>,
}

struct AppView {
    settings: AppSettings,
    store: Option<ConfigStore>,
    profiles: Vec<SessionProfile>,
    agent_profiles: Vec<AgentProfile>,
    agent: AgentSession,
    agent_drawer_ui: AgentDrawerUi,
    recent_quick: Vec<SessionProfile>,
    tabs: Vec<WorkspaceTab>,
    active_tab: Option<usize>,
    panes: HashMap<PaneId, AppPane>,
    transport_channels: HashMap<TransportId, usize>,
    next_id: u64,
    shell: ShellState,
    palette: Option<PaletteState>,
    modal_focus: FocusHandle,
    modal: Option<Modal>,
    modal_queue: VecDeque<Modal>,
    toast: Option<Toast>,
    focus_mode: bool,
    manual_picker: Option<(PaneId, u64)>,
}

impl AppView {
    fn new(
        store: Option<ConfigStore>,
        settings: AppSettings,
        profiles: Vec<SessionProfile>,
        recent_quick: Vec<SessionProfile>,
        mut startup_errors: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let agent_profiles = store
            .as_ref()
            .and_then(|store| match store.load_agents() {
                Ok(profiles) => Some(profiles),
                Err(error) => {
                    startup_errors.push(error.to_string());
                    None
                }
            })
            .unwrap_or_else(default_agent_profiles);
        let mut app = Self {
            settings,
            store,
            profiles,
            agent_profiles,
            agent: AgentSession::default(),
            agent_drawer_ui: AgentDrawerUi::new(window, cx),
            recent_quick,
            tabs: Vec::new(),
            active_tab: None,
            panes: HashMap::new(),
            transport_channels: HashMap::new(),
            next_id: 1,
            shell: ShellState::new(window, cx),
            palette: None,
            modal_focus: cx.focus_handle(),
            modal: None,
            modal_queue: VecDeque::new(),
            toast: None,
            focus_mode: false,
            manual_picker: None,
        };
        app.shell.install(window, cx);
        app.install_agent_drawer(window, cx);
        cx.on_app_quit(|app, _| app.close_agent_on_quit()).detach();
        if !startup_errors.is_empty() {
            app.show_toast(startup_errors.join("\n"), None, cx);
        }
        app.focus_workspace(window, cx);
        app
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn active_pane(&self) -> Option<PaneId> {
        self.active_tab.map(|index| self.tabs[index].active)
    }

    fn tab_containing(&self, pane: PaneId) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.root.contains(pane))
    }

    fn update_transport_channels(
        &mut self,
        previous: Option<TransportId>,
        current: Option<TransportId>,
    ) {
        if previous == current {
            return;
        }
        if let Some(id) = previous
            && let std::collections::hash_map::Entry::Occupied(mut count) =
                self.transport_channels.entry(id)
        {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
            }
        }
        if let Some(id) = current {
            *self.transport_channels.entry(id).or_default() += 1;
        }
    }

    fn remove_pane(&mut self, id: PaneId) {
        self.invalidate_agent_for_pane(id);
        if let Some(pane) = self.panes.remove(&id) {
            self.update_transport_channels(pane.session.transport().map(SshTransport::id), None);
        }
    }

    fn focus_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shell.rail_popup = false;
        if self.modal.is_some() || self.palette.is_some() {
            return;
        }
        if let Some(pane) = self.active_pane().and_then(|id| self.panes.get(&id)) {
            pane.view.update(cx, |view, cx| view.focus(window, cx));
        } else {
            self.shell
                .quick
                .update(cx, |input, cx| input.focus(window, cx));
        }
    }

    fn quick_connect(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let target = match parse_quick_connect(text) {
            Ok(target) => target,
            Err(error) => {
                self.show_toast(error.to_string(), None, cx);
                return;
            }
        };
        let profile = self.profiles.iter().find(|profile| {
            profile.host.eq_ignore_ascii_case(&target.host)
                && profile.username == target.username
                && profile.port == target.port
        });
        let profile = profile.cloned().unwrap_or_else(|| {
            let mut profile =
                SessionProfile::new(target.host.clone(), target.host, target.username);
            profile.port = target.port;
            profile
        });
        self.connect_profile(profile, window, cx);
    }

    fn connect_profile(
        &mut self,
        profile: SessionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(warning) = &profile.import_warning {
            // The importer records advisory notes only for entries deemed connectable.
            tracing::debug!(session = %profile.name, %warning, "OpenSSH import note");
        }
        let keyring = KeyringCredentialStore::new();
        let auth = match &profile.auth {
            AuthConfig::Password { credential_id } => keyring
                .get_secret(credential_id)
                .map(|secret| secret.map(AuthMaterial::Password)),
            AuthConfig::PrivateKey {
                key_path,
                passphrase_credential_id,
            } => match passphrase_credential_id {
                Some(id) => keyring.get_secret(id).map(|secret| {
                    secret.map(|passphrase| AuthMaterial::PrivateKey {
                        path: key_path.clone(),
                        passphrase: Some(passphrase),
                    })
                }),
                None => Ok(Some(AuthMaterial::PrivateKey {
                    path: key_path.clone(),
                    passphrase: None,
                })),
            },
            AuthConfig::KeyboardInteractive => Ok(Some(AuthMaterial::KeyboardInteractive)),
            AuthConfig::Prompt => Ok(None),
        };
        match auth {
            Ok(Some(auth)) => self.start_connection(profile, auth, Placement::Tab, window, cx),
            Ok(None) => self.prompt_auth(profile, Placement::Tab, window, cx),
            Err(error) => {
                self.show_toast(error.to_string(), None, cx);
                self.prompt_auth(profile, Placement::Tab, window, cx);
            }
        }
    }

    fn start_connection(
        &mut self,
        profile: SessionProfile,
        auth: AuthMaterial,
        placement: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_pane(profile, auth, placement, None, window, cx);
    }

    fn open_pane(
        &mut self,
        profile: SessionProfile,
        auth: AuthMaterial,
        placement: Placement,
        transport: Option<SshTransport>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.next_id();
        let id = match placement {
            Placement::Tab => {
                let id = PaneId(generation);
                self.tabs.push(WorkspaceTab::new(id));
                self.active_tab = Some(self.tabs.len() - 1);
                id
            }
            Placement::TabAfter(source) => {
                let Some(index) = self.tab_containing(source) else {
                    return;
                };
                let id = PaneId(generation);
                self.tabs.insert(index + 1, WorkspaceTab::new(id));
                self.active_tab = Some(index + 1);
                id
            }
            Placement::Split { anchor, axis } => {
                let Some(index) = self.tab_containing(anchor) else {
                    return;
                };
                let tab = &mut self.tabs[index];
                tab.focus_pane(anchor);
                let id = PaneId(generation);
                if !tab.split(axis, id) {
                    return;
                }
                self.active_tab = Some(index);
                id
            }
            Placement::Reconnect(id) if self.panes.contains_key(&id) => {
                self.invalidate_agent_for_pane(id);
                self.remove_pane_prompts(id, window, cx);
                id
            }
            Placement::Reconnect(_) => return,
        };
        let (session, events) = if let Some(transport) = transport {
            let source = match placement {
                Placement::TabAfter(source) | Placement::Split { anchor: source, .. } => source,
                _ => unreachable!("a clone needs an existing source pane"),
            };
            let (cols, rows) = self.panes[&source].session.terminal.lock().grid_size();
            PaneSession::connect_cloned(transport, (cols as u32, rows as u32), &self.settings)
        } else {
            let resolved = match &auth {
                AuthMaterial::Password(secret) => ResolvedAuth::Password(secret.clone()),
                AuthMaterial::PrivateKey { path, passphrase } => ResolvedAuth::PrivateKey {
                    key_path: path.clone(),
                    passphrase: passphrase.clone(),
                },
                AuthMaterial::KeyboardInteractive => ResolvedAuth::KeyboardInteractive,
            };
            let mut config =
                SshConnectConfig::new(&profile.host, profile.port, &profile.username, resolved);
            config.keepalive_interval_secs = profile.keepalive_secs;
            if let Some(previous) = self.panes.get(&id) {
                let (cols, rows) = previous.session.terminal.lock().grid_size();
                config.cols = cols as u32;
                config.rows = rows as u32;
            }
            PaneSession::connect(config, &self.settings)
        };
        let view =
            cx.new(|cx| TerminalPane::new(session.terminal.lock().clone(), session.input(), cx));
        // Keep a clone's number across tab insertion, closure and reconnect.
        let instance = self
            .panes
            .get(&id)
            .map_or_else(|| self.next_instance(&profile.name), |pane| pane.instance);
        self.remove_pane(id);
        self.panes.insert(
            id,
            AppPane {
                profile,
                instance,
                auth,
                generation,
                session,
                view,
            },
        );
        self.focus_workspace(window, cx);
        cx.notify();

        cx.spawn_in(window, async move |app, cx| {
            while let Ok(event) = events.recv().await {
                let keep_receiving = cx
                    .update(|window, cx| {
                        app.update(cx, |app, cx| {
                            if !app.has_generation(id, generation) {
                                return false;
                            }
                            app.session_event(id, generation, event, window, cx);
                            for event in std::iter::from_fn(|| events.try_recv().ok()).take(63) {
                                app.session_event(id, generation, event, window, cx);
                            }
                            if let Some(pane) = app.panes.get(&id) {
                                pane.view.update(cx, |_, cx| cx.notify());
                            }
                            cx.notify();
                            true
                        })
                        .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if !keep_receiving {
                    break;
                }
            }
        })
        .detach();
    }

    fn has_generation(&self, pane: PaneId, generation: u64) -> bool {
        self.panes
            .get(&pane)
            .is_some_and(|pane| pane.generation == generation)
    }

    fn session_event(
        &mut self,
        id: PaneId,
        generation: u64,
        event: SessionEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_generation(id, generation) {
            return;
        }
        let Some(pane) = self.panes.get_mut(&id) else {
            return;
        };
        let previous_transport = pane.session.transport().map(SshTransport::id);
        pane.session.update(&event);
        let current_transport = pane.session.transport().map(SshTransport::id);
        let connected_profile = match event {
            SessionEvent::Connected(_) if !pane.session.is_clone => Some(pane.profile.clone()),
            _ => None,
        };
        self.update_transport_channels(previous_transport, current_transport);
        if current_transport.is_none() {
            self.invalidate_agent_for_pane(id);
        }
        match event {
            SessionEvent::Connected(_) if let Some(mut profile) = connected_profile => {
                profile.last_connected_at = Some(chrono::Utc::now());
                if let Some(saved) = self
                    .profiles
                    .iter_mut()
                    .find(|saved| saved.id == profile.id)
                {
                    saved.last_connected_at = profile.last_connected_at;
                    if let Some(error) = self
                        .store
                        .as_ref()
                        .and_then(|store| store.touch_last_connected(profile.id).err())
                    {
                        self.show_toast(error.to_string(), None, cx);
                    }
                } else {
                    self.recent_quick.retain(|item| {
                        item.host != profile.host
                            || item.username != profile.username
                            || item.port != profile.port
                    });
                    // The recent card can request fresh credentials after the connection is closed.
                    profile.auth = AuthConfig::Prompt;
                    self.recent_quick.insert(0, profile);
                    self.recent_quick.truncate(6);
                    if let Some(error) = self
                        .store
                        .as_ref()
                        .and_then(|store| store.save_recent_quick(&self.recent_quick).err())
                    {
                        self.show_toast(error.to_string(), None, cx);
                    }
                }
            }
            SessionEvent::HostKeyChallenge(challenge) => {
                self.prompt_host_key(id, generation, challenge, window, cx);
            }
            SessionEvent::KeyboardInteractiveChallenge(challenge) => {
                self.prompt_keyboard(id, generation, challenge, window, cx);
            }
            SessionEvent::SelectFiles(reply) => {
                if reply.is_closed() {
                    return;
                }
                let picker = upload_picker(window);
                cx.spawn_in(window, async move |_, _| {
                    let _ = reply.send(picker.await);
                })
                .detach();
            }
            SessionEvent::SelectDirectory(reply) => {
                if reply.is_closed() {
                    return;
                }
                let picker = download_picker(window, self.settings.default_download_dir.clone());
                cx.spawn_in(window, async move |_, _| {
                    let _ = reply.send(picker.await);
                })
                .detach();
            }
            SessionEvent::Conflict { info, responder } => {
                self.prompt_conflict(id, generation, info, responder, window, cx);
            }
            SessionEvent::TransferFinished {
                direction,
                status,
                paths,
            } => {
                self.remove_conflict_prompts(id, window, cx);
                let direction = match direction {
                    TransferDirection::Upload => "Upload",
                    TransferDirection::Download => "Download",
                };
                match status {
                    TransferStatus::Completed => {
                        self.show_toast(format!("{direction} complete"), paths.first().cloned(), cx)
                    }
                    TransferStatus::Cancelled => {
                        self.show_toast(format!("{direction} cancelled"), None, cx)
                    }
                    TransferStatus::Failed(error) => {
                        self.show_toast(format!("{direction} failed\n{error}"), None, cx)
                    }
                    _ => {}
                }
            }
            SessionEvent::Disconnected(_) => self.remove_stale_prompts(id, window, cx),
            _ => {}
        }
    }

    fn clone_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(source) = self.active_pane() {
            self.clone_pane(source, None, window, cx);
        }
    }

    fn clone_pane(
        &mut self,
        source: PaneId,
        split: Option<SplitAxis>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pane) = self.panes.get(&source) else {
            return false;
        };
        let Some(transport) = pane.session.transport().cloned() else {
            return false;
        };
        let placement = split.map_or(Placement::TabAfter(source), |axis| Placement::Split {
            anchor: source,
            axis,
        });
        self.open_pane(
            pane.profile.clone(),
            pane.auth.clone(),
            placement,
            Some(transport),
            window,
            cx,
        );
        true
    }

    fn split(&mut self, axis: SplitAxis, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.active_pane() else {
            self.open_quick(window, cx);
            return;
        };
        if self.clone_pane(id, Some(axis), window, cx) {
            return;
        }
        let pane = &self.panes[&id];
        self.start_connection(
            pane.profile.clone(),
            pane.auth.clone(),
            Placement::Split { anchor: id, axis },
            window,
            cx,
        );
    }

    fn connect_as_new_session(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pane) = self.panes.get(&id)
            && pane.session.is_clone
            && pane.session.channel_open_failure.is_some()
        {
            self.start_connection(
                pane.profile.clone(),
                pane.auth.clone(),
                Placement::Reconnect(id),
                window,
                cx,
            );
        }
    }

    fn reconnect(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.panes.get(&id) else {
            return;
        };
        let profile = pane.profile.clone();
        if !pane.session.steps.contains(&ConnectionPhase::Connected) {
            self.prompt_auth(profile, Placement::Reconnect(id), window, cx);
        } else {
            self.start_connection(
                profile,
                pane.auth.clone(),
                Placement::Reconnect(id),
                window,
                cx,
            );
        }
    }

    fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.active_tab else { return };
        let id = self.tabs[index].active;
        if self.tabs[index].close(id) {
            self.close_tab(index, window, cx);
        } else {
            self.remove_pane(id);
            self.remove_pane_prompts(id, window, cx);
            self.focus_workspace(window, cx);
            cx.notify();
        }
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(index);
        self.active_tab = self.active_tab.and_then(|active| {
            (!self.tabs.is_empty()).then(|| match active.cmp(&index) {
                std::cmp::Ordering::Less => active,
                std::cmp::Ordering::Equal => active.min(self.tabs.len() - 1),
                std::cmp::Ordering::Greater => active - 1,
            })
        });
        for id in tab.root.panes() {
            self.remove_pane(id);
            self.remove_pane_prompts(id, window, cx);
        }
        self.focus_workspace(window, cx);
        cx.notify();
    }

    fn select_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.tabs.len() {
            self.active_tab = Some(index);
            self.focus_workspace(window, cx);
            cx.notify();
        }
    }

    fn select_pane(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.tab_containing(pane) {
            self.tabs[index].focus_pane(pane);
            self.select_tab(index, window, cx);
        }
    }

    fn focus_direction(
        &mut self,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.active_tab
            && self.tabs[index].focus(direction)
        {
            self.focus_workspace(window, cx);
            cx.notify();
        }
    }

    fn rail_visible(&self) -> bool {
        if self.shell.compact {
            self.shell.rail_popup
        } else {
            self.settings.sidebar_visible && !self.focus_mode
        }
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shell.compact {
            self.shell.rail_popup = !self.shell.rail_popup;
            if self.shell.rail_popup {
                self.shell.rail_previous_focus = window.focused(cx);
                self.shell.rail_search_focus(cx).focus(window, cx);
            } else if let Some(previous) = self.shell.rail_previous_focus.take()
                && previous.is_rendered(window)
            {
                previous.focus(window, cx);
            } else {
                self.focus_workspace(window, cx);
            }
        } else if self.focus_mode {
            self.focus_mode = false;
        } else {
            self.settings.sidebar_visible = !self.settings.sidebar_visible;
            self.save_settings(cx);
            if !self.settings.sidebar_visible {
                self.focus_workspace(window, cx);
            }
        }
        cx.notify();
    }

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(error) = self
            .store
            .as_ref()
            .and_then(|store| store.save_settings(&self.settings).err())
        {
            self.show_toast(error.to_string(), None, cx);
        }
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        self.settings.theme = match self.settings.theme {
            ThemeChoice::ObsidianSlate => ThemeChoice::PorcelainMist,
            ThemeChoice::PorcelainMist => ThemeChoice::ObsidianSlate,
        };
        apply_rssh_theme(self.settings.theme, cx);
        self.save_settings(cx);
        cx.notify();
    }

    fn zoom(&mut self, amount: i8, cx: &mut Context<Self>) {
        let size = if amount == 0 {
            13.5
        } else {
            (self.settings.terminal_font_size + f32::from(amount)).clamp(8.0, 36.0)
        };
        if size != self.settings.terminal_font_size {
            self.settings.terminal_font_size = size;
            self.save_settings(cx);
            cx.notify();
        }
    }

    fn show_toast(&mut self, message: String, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let id = self.next_id();
        let lifetime = if path.is_some() { 12 } else { 6 };
        self.toast = Some(Toast { id, message, path });
        cx.notify();
        let timer = cx
            .background_executor()
            .timer(Duration::from_secs(lifetime));
        cx.spawn(async move |app, cx| {
            timer.await;
            let _ = app.update(cx, |app, cx| {
                if app.toast.as_ref().is_some_and(|toast| toast.id == id) {
                    app.dismiss_toast(cx);
                }
            });
        })
        .detach();
    }

    fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        self.toast = None;
        cx.notify();
    }

    fn reveal_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let path = display_path(path);
        #[cfg(target_os = "windows")]
        let result = {
            let mut argument = std::ffi::OsString::from("/select,");
            argument.push(&path);
            std::process::Command::new("explorer.exe")
                .arg(argument)
                .spawn()
        };
        #[cfg(target_os = "macos")]
        let result = std::process::Command::new("open")
            .arg("-R")
            .arg(&path)
            .spawn();
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let result = std::process::Command::new("xdg-open")
            .arg(path.parent().unwrap_or(&path))
            .spawn();
        if let Err(error) = result {
            self.show_toast(error.to_string(), None, cx);
        }
    }

    fn copy_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(
            display_path(path).to_string_lossy().into_owned(),
        ));
    }

    fn manual_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.connected_pane(cx) else {
            return;
        };
        let generation = self.panes[&id].generation;
        if self.panes[&id].session.transfer.is_some() || self.manual_picker.is_some() {
            return;
        }
        self.manual_picker = Some((id, generation));
        let picker = upload_picker(window);
        cx.spawn_in(window, async move |app, cx| {
            let files = picker.await;
            let _ = cx.update(|_, cx| {
                app.update(cx, |app, cx| {
                    app.manual_picker = None;
                    if !files.is_empty()
                        && app.has_generation(id, generation)
                        && !app.panes[&id].session.queue_upload(files)
                    {
                        app.show_toast("Could not queue this upload".into(), None, cx);
                    }
                })
            });
        })
        .detach();
    }

    fn manual_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.connected_pane(cx) else {
            return;
        };
        let generation = self.panes[&id].generation;
        if self.panes[&id].session.transfer.is_some() || self.manual_picker.is_some() {
            return;
        }
        let starting_dir = self.settings.default_download_dir.clone();
        if self.settings.always_use_download_dir
            && starting_dir.as_ref().is_some_and(|path| path.is_dir())
        {
            self.prepare_download(id, cx);
            return;
        }
        self.manual_picker = Some((id, generation));
        let picker = download_picker(window, starting_dir);
        cx.spawn_in(window, async move |app, cx| {
            let directory = picker.await;
            let _ = cx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.manual_picker = None;
                    if let Some(path) = directory
                        && app.has_generation(id, generation)
                    {
                        if app.panes[&id].session.set_next_download_directory(path) {
                            app.prepare_download(id, cx);
                            app.focus_workspace(window, cx);
                        }
                    }
                })
            });
        })
        .detach();
    }

    fn prepare_download(&mut self, id: PaneId, cx: &mut Context<Self>) {
        if self.panes[&id].session.send_input(b"sz ".to_vec()) {
            self.show_toast(
                "Enter a remote file path after sz, then press Enter".into(),
                None,
                cx,
            );
        }
    }

    fn connected_pane(&mut self, cx: &mut Context<Self>) -> Option<PaneId> {
        let id = self
            .active_pane()
            .filter(|id| self.panes[id].session.phase == ConnectionPhase::Connected);
        if id.is_none() {
            self.show_toast("Connect to a host to transfer files".into(), None, cx);
        }
        id
    }

    fn cancel_transfer(&mut self, id: PaneId, cx: &mut Context<Self>) {
        if let Some(pane) = self.panes.get(&id)
            && pane.session.cancel_transfer()
        {
            cx.notify();
        }
    }

    fn import_openssh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |app, cx| {
            let result = runtime()
                .spawn_blocking(|| OpenSshImporter::new().import_default())
                .await;
            let _ = cx.update(|window, cx| {
                app.update(cx, |app, cx| match result {
                    Ok(Ok(report)) => app.finish_import(report, window, cx),
                    Ok(Err(error)) => app.show_toast(error.to_string(), None, cx),
                    Err(error) => app.show_toast(error.to_string(), None, cx),
                })
            });
        })
        .detach();
    }

    fn handle_key(&mut self, keystroke: &Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        let key = keystroke.key.as_str();
        let m = keystroke.modifiers;
        if m.platform || m.function {
            return;
        }
        let handled = if self.handle_session_tab_menu_key(keystroke, window, cx) {
            true
        } else if is_agent_drawer_shortcut(keystroke) {
            if self.modal.is_none() {
                self.palette = None;
                self.toggle_agent_drawer(window, cx);
            }
            true
        } else if self.modal.is_some() {
            self.handle_modal_key(key, m.control, m.shift, window, cx)
        } else if self.palette.is_some() {
            self.handle_palette_key(key, m.control, m.shift, window, cx)
        } else {
            match (m.control, m.alt, m.shift, key) {
                (true, false, false, "k") | (true, false, true, "p") => {
                    self.open_palette(window, cx)
                }
                (true, false, false, "b") => self.toggle_sidebar(window, cx),
                (true, false, true, "t") => self.open_quick(window, cx),
                (true, false, true, "n") => self.clone_active(window, cx),
                (true, false, false, "w") => self.close_active(window, cx),
                (true, false, true, "d") => self.split(SplitAxis::Horizontal, window, cx),
                (true, false, true, "e") => self.split(SplitAxis::Vertical, window, cx),
                (false, true, false, "left") => self.focus_direction(Direction::Left, window, cx),
                (false, true, false, "right") => self.focus_direction(Direction::Right, window, cx),
                (false, true, false, "up") => self.focus_direction(Direction::Up, window, cx),
                (false, true, false, "down") => self.focus_direction(Direction::Down, window, cx),
                (true, false, shift, "tab") if !self.tabs.is_empty() => {
                    let step = if shift { self.tabs.len() - 1 } else { 1 };
                    self.select_tab(
                        (self.active_tab.unwrap_or(0) + step) % self.tabs.len(),
                        window,
                        cx,
                    );
                }
                (true, false, false, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9") => {
                    self.select_tab(usize::from(key.as_bytes()[0] - b'1'), window, cx);
                }
                (true, false, _, "f") if self.active_pane().is_some() => {
                    let pane = &self.panes[&self.active_pane().unwrap()];
                    pane.view
                        .update(cx, |view, cx| view.toggle_search(window, cx));
                }
                (true, false, true, "u") => self.manual_upload(window, cx),
                (true, false, true, "y") => self.manual_download(window, cx),
                (true, false, _, "=" | "+" | "equal") => self.zoom(1, cx),
                (true, false, false, "-" | "minus") => self.zoom(-1, cx),
                (true, false, false, "0") => self.zoom(0, cx),
                (false, false, false, "escape") if self.shell.rail_popup => {
                    self.toggle_sidebar(window, cx)
                }
                (false, false, false, "escape") if self.close_agent_drawer_popup(window, cx) => {}
                (false, false, false, "escape")
                    if self.agent.open
                        && self.agent_drawer_ui.focus.contains_focused(window, cx)
                        && self.cancel_agent_turn(cx) => {}
                (true, false, _, "c" | "C")
                    if self.agent_drawer_ui.timeline_focus.is_focused(window) =>
                {
                    let text = TextSelection::selected_text(window, cx);
                    if !text.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
                (false, false, false, "escape") | (true, false, false, "c") => {
                    let Some(id) = self.active_pane() else { return };
                    let pane = &self.panes[&id];
                    let terminal = pane.view.read(cx);
                    let focused = terminal.has_keyboard_focus(window);
                    let closed_search = key == "escape"
                        && (focused || terminal.search_focused(window, cx))
                        && pane
                            .view
                            .update(cx, |view, cx| view.close_search(window, cx));
                    if !(closed_search || focused && pane.session.cancel_transfer()) {
                        return;
                    }
                }
                _ => return,
            }
            true
        };
        if handled {
            window.prevent_default();
            cx.stop_propagation();
        }
    }
}

fn display_path(path: PathBuf) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        use std::{
            ffi::OsString,
            path::{Component, Prefix},
        };
        let mut components = path.components();
        if let Some(Component::Prefix(prefix)) = components.next() {
            let normal = match prefix.kind() {
                Prefix::VerbatimDisk(letter) => {
                    Some(OsString::from(format!("{}:", char::from(letter))))
                }
                Prefix::VerbatimUNC(server, share) => {
                    let mut normal = OsString::from(r"\\");
                    normal.push(server);
                    normal.push(r"\");
                    normal.push(share);
                    Some(normal)
                }
                _ => None,
            };
            if let Some(mut normal) = normal {
                normal.push(components.as_path());
                return normal.into();
            }
        }
    }
    path
}

fn upload_picker(window: &Window) -> impl Future<Output = Vec<PathBuf>> + use<> {
    let picker = rfd::AsyncFileDialog::new()
        .set_parent(window)
        .set_title("Upload files with ZMODEM");
    async move {
        picker
            .pick_files()
            .await
            .unwrap_or_default()
            .iter()
            .map(|file| file.path().to_owned())
            .collect()
    }
}

fn download_picker(
    window: &Window,
    starting_dir: Option<PathBuf>,
) -> impl Future<Output = Option<PathBuf>> + use<> {
    folder_picker(window, "Download folder", starting_dir)
}

fn folder_picker(
    window: &Window,
    title: &str,
    initial_dir: Option<PathBuf>,
) -> impl Future<Output = Option<PathBuf>> + use<> {
    let mut picker = rfd::AsyncFileDialog::new()
        .set_parent(window)
        .set_title(title);
    if let Some(directory) = initial_dir.filter(|path| path.is_dir()) {
        picker = picker.set_directory(directory);
    }
    async move {
        picker
            .pick_folder()
            .await
            .map(|file| file.path().to_owned())
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = RsshTokens::new(self.settings.theme);
        let workspace_width = f32::from(window.viewport_size().width);
        let terminal_width = f32::from(rssh_terminal::TerminalElement::width_for_columns(
            80,
            &self.settings.terminal_font_family,
            px(self.settings.terminal_font_size),
            self.settings.terminal_ligatures,
            window,
            cx,
        ))
        .ceil();
        let drawer_width = self.agent_drawer_width(workspace_width, terminal_width);
        // Windows can give a hidden or newly opened GPUI window a zero-size
        // viewport before its first resize. Preserve normal Tab order until then.
        // Keep the resizer mounted until mouse-up so crossing the threshold
        // during a drag cannot drop its capture or lose the saved width.
        if self.shell.rail_drag_start.is_none() {
            self.shell.compact = workspace_width > 0.
                && workspace_width - drawer_width - self.session_rail_width() < terminal_width;
        }
        if !self.shell.compact || self.modal.is_some() || self.palette.is_some() {
            self.shell.rail_popup = false;
        }
        if !self.shell.rail_popup {
            self.shell.rail_previous_focus = None;
        }
        if !self.rail_visible() && self.shell.rail_search_focus(cx).is_focused(window) {
            self.focus_workspace(window, cx);
        }
        let title = self.render_title_bar(window, cx).into_any_element();
        let rail =
            (self.rail_visible() && !self.shell.compact).then(|| self.render_rail(window, cx));
        let popup = self.shell.rail_popup.then(|| {
            div()
                .id("floating-session-rail")
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(px(self.session_rail_width()))
                .occlude()
                .shadow_lg()
                .on_mouse_down_out(cx.listener(
                    |app, event: &gpui_kit::MouseDownEvent, window, cx| {
                        if event.position.y >= px(38.) && app.shell.rail_popup {
                            app.toggle_sidebar(window, cx);
                        }
                    },
                ))
                .child(self.render_rail(window, cx))
        });
        let content = if self.active_tab.is_some() {
            self.terminal_workspace(window, cx)
        } else {
            self.render_launchpad(window, cx).into_any_element()
        };
        let footer = self.render_footer(window, cx);
        let transfers = self.render_transfer_overlays(workspace_width - drawer_width, cx);
        let modal = self.render_modal(window, cx);
        let palette = self.render_palette(window, cx);
        let agent_drawer = self
            .agent
            .open
            .then(|| self.render_agent_drawer(drawer_width, window, cx));
        div()
            .id("rssh")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .font(theme::ui_font(cx))
            .text_size(px(13.))
            .text_color(tokens.text_primary)
            .bg(tokens.bg_app)
            .child(title)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .children(rail)
                    .child(
                        div()
                            .relative()
                            .size_full()
                            .min_w(px(0.))
                            .flex_1()
                            .overflow_hidden()
                            .bg(tokens.bg_canvas)
                            .child(content),
                    )
                    .children(agent_drawer)
                    .children(popup),
            )
            .child(footer)
            .children(palette)
            .children(modal)
            .child(transfers)
    }
}

fn init_ui(theme: ThemeChoice, cx: &mut App) {
    gpui_kit::init(cx);
    TerminalPane::bind_keys(cx);
    apply_rssh_theme(theme, cx);
}

fn install_key_interceptor(handle: AnyWindowHandle, view: &Entity<AppView>, cx: &mut App) {
    let view = view.downgrade();
    cx.intercept_keystrokes(move |event, window, cx| {
        if window.window_handle().window_id() == handle.window_id() {
            let _ = view.update(cx, |view, cx| view.handle_key(&event.keystroke, window, cx));
        }
    })
    .detach();
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let mut errors = Vec::new();
    let (diagnostic_warnings, warnings) = async_channel::bounded(1);
    if let Err(error) = rssh_config::diagnostics::initialize(move |error| {
        let _ = diagnostic_warnings.try_send(error);
    }) {
        errors.push(error.to_string());
    }
    let store = ConfigStore::new()
        .map_err(|error| errors.push(error.to_string()))
        .ok();
    let mut settings = AppSettings::default();
    let mut profiles = Vec::new();
    let mut recent_quick = Vec::new();
    if let Some(store) = &store {
        match store.load_settings() {
            Ok(value) => settings = value,
            Err(error) => errors.push(error.to_string()),
        }
        match store.load_sessions() {
            Ok(value) => profiles = value,
            Err(error) => errors.push(error.to_string()),
        }
        match store.load_recent_quick() {
            Ok(value) => recent_quick = value,
            Err(error) => errors.push(error.to_string()),
        }
    }
    settings.sidebar_width = settings.sidebar_width.clamp(200.0, 340.0);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx| {
            init_ui(settings.theme, cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1100.), px(720.)),
                    cx,
                ))),
                window_min_size: Some(size(px(650.), px(420.))),
                ..TitleBar::window_options()
            };
            match gpui_kit::open_window(options, cx, |window, cx| {
                window.set_window_title("RSSH");
                #[cfg(target_os = "windows")]
                window.on_window_should_close(cx, |window, _| {
                    // Let GPUI release the window and its native resources together.
                    window.remove_window();
                    false
                });
                cx.new(|cx| {
                    AppView::new(store, settings, profiles, recent_quick, errors, window, cx)
                })
            }) {
                Ok((handle, entity)) => {
                    install_key_interceptor(handle, &entity, cx);
                    entity.update(cx, |_, cx| {
                        cx.spawn(async move |app, cx| {
                            while let Ok(error) = warnings.recv().await {
                                if app
                                    .update(cx, |app, cx| {
                                        app.show_toast(error.to_string(), None, cx)
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        })
                        .detach();
                    });
                    cx.activate(true);
                }
                Err(error) => {
                    tracing::error!(%error, "Could not open RSSH");
                    cx.quit();
                }
            }
        });
}

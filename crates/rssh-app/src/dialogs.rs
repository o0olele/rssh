use std::path::PathBuf;

use chrono::{DateTime, Local, Utc};
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, IconName, Selectable as _, Sizable as _, Size};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Div, Entity, FocusHandle, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px, relative,
};
use rssh_config::{
    AuthConfig, CredentialStore as _, ImportReport, KeyringCredentialStore, SessionProfile,
    ThemeChoice,
};
use rssh_ssh::{HostKeyChallenge, HostKeyDecision, KeyboardInteractiveChallenge};
use rssh_zmodem::{ConflictAction, ConflictDecision, ConflictInfo};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::{
    AppView, AuthMaterial, Placement, download_picker, layout::PaneId, shell::profile_color,
    theme::RsshTokens,
};

mod agent_settings;
#[cfg(test)]
pub(crate) use agent_settings::SettingsAssets;

pub(crate) use agent_settings::resolve_agent_secret_env;
use agent_settings::{AgentSettingsAction, SettingsModal};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthKind {
    Prompt,
    Password,
    PrivateKey,
    KeyboardInteractive,
}

impl AuthKind {
    fn from_config(auth: &AuthConfig) -> Self {
        match auth {
            AuthConfig::Prompt => Self::Prompt,
            AuthConfig::Password { .. } => Self::Password,
            AuthConfig::PrivateKey { .. } => Self::PrivateKey,
            AuthConfig::KeyboardInteractive => Self::KeyboardInteractive,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Prompt => "Ask on connect",
            Self::Password => "Password",
            Self::PrivateKey => "Private key",
            Self::KeyboardInteractive => "Keyboard interactive",
        }
    }
}

pub(crate) struct Authentication {
    profile: SessionProfile,
    placement: Placement,
    form: AuthFields,
}

struct AuthFields {
    kind: AuthKind,
    key: Entity<InputState>,
    secret: Entity<InputState>,
    remember: bool,
}

impl AuthFields {
    fn new(
        profile: Option<&SessionProfile>,
        prompt: bool,
        window: &mut Window,
        cx: &mut Context<AppView>,
    ) -> Self {
        let mut kind = profile.map_or(AuthKind::Prompt, |profile| {
            AuthKind::from_config(&profile.auth)
        });
        if prompt && kind == AuthKind::Prompt {
            kind = AuthKind::Password;
        }
        let path = profile.and_then(|profile| match &profile.auth {
            AuthConfig::PrivateKey { key_path, .. } => Some(key_path.display().to_string()),
            _ => None,
        });
        Self {
            kind,
            key: field(
                "Path to private key",
                path.unwrap_or_default(),
                false,
                window,
                cx,
            ),
            secret: field("Enter secret", String::new(), true, window, cx),
            remember: !prompt,
        }
    }
}

pub(crate) struct SessionEditor {
    original: Option<SessionProfile>,
    name: Entity<InputState>,
    host: Entity<InputState>,
    username: Entity<InputState>,
    port: Entity<InputState>,
    group: Entity<InputState>,
    color: Entity<InputState>,
    form: AuthFields,
}

pub(crate) enum Modal {
    Quick(Entity<InputState>),
    Authentication(Box<Authentication>),
    Edit(Box<SessionEditor>),
    Delete(SessionProfile),
    Settings(SettingsModal),
    Import(ImportReport),
    HostKey {
        pane: PaneId,
        generation: u64,
        challenge: HostKeyChallenge,
        recovery_focus: Option<[FocusHandle; 2]>,
    },
    Keyboard {
        pane: PaneId,
        generation: u64,
        challenge: KeyboardInteractiveChallenge,
        fields: Vec<Entity<InputState>>,
    },
    Conflict {
        pane: PaneId,
        generation: u64,
        info: ConflictInfo,
        responder: oneshot::Sender<ConflictDecision>,
        apply_to_all: bool,
    },
}

impl Modal {
    fn owner(&self) -> Option<PaneId> {
        match self {
            Self::HostKey { pane, .. }
            | Self::Keyboard { pane, .. }
            | Self::Conflict { pane, .. } => Some(*pane),
            Self::Authentication(auth) => match auth.placement {
                Placement::Reconnect(pane) | Placement::Split { anchor: pane, .. } => Some(pane),
                Placement::Tab | Placement::TabAfter(_) => None,
            },
            _ => None,
        }
    }

    fn valid(&self, app: &AppView) -> bool {
        match self {
            Self::HostKey {
                pane,
                generation,
                challenge,
                ..
            } => app.has_generation(*pane, *generation) && !challenge.responder.is_closed(),
            Self::Keyboard {
                pane,
                generation,
                challenge,
                ..
            } => app.has_generation(*pane, *generation) && !challenge.responder.is_closed(),
            Self::Conflict {
                pane,
                generation,
                responder,
                ..
            } => app.has_generation(*pane, *generation) && !responder.is_closed(),
            _ => true,
        }
    }

    fn initial_field(&self) -> Option<Entity<InputState>> {
        match self {
            Self::Quick(input) => Some(input.clone()),
            Self::Authentication(auth) => match auth.form.kind {
                AuthKind::Password => Some(auth.form.secret.clone()),
                AuthKind::PrivateKey => Some(auth.form.key.clone()),
                _ => None,
            },
            Self::Edit(edit) => Some(edit.name.clone()),
            Self::Keyboard { fields, .. } => fields.first().cloned(),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Submit {
    Main,
    Trust(HostKeyDecision),
    Conflict(ConflictAction),
    Dismiss,
    SetAuth(AuthKind),
    Remember,
    BrowseKey,
    ChooseDownloads,
    FixedDownloads(bool),
    Theme(ThemeChoice),
    Ligatures(bool),
    SettingsTab(bool),
    Agent(AgentSettingsAction),
    Batch,
}

fn changed_host_key_shortcut(key: &str, control: bool, shift: bool) -> Option<Submit> {
    match (key, control, shift) {
        ("escape", false, _) | ("enter", false, false) => {
            Some(Submit::Trust(HostKeyDecision::Reject))
        }
        _ => None,
    }
}

impl AppView {
    pub(crate) fn open_quick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() && self.modal.is_none() {
            self.focus_workspace(window, cx);
        } else {
            let input = field("user@host -p 22", String::new(), false, window, cx);
            self.present(Modal::Quick(input), window, cx);
        }
    }

    pub(crate) fn edit_session(
        &mut self,
        profile: Option<SessionProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let p = profile.as_ref();
        let editor = SessionEditor {
            name: field(
                "Name",
                p.map(|p| p.name.clone()).unwrap_or_default(),
                false,
                window,
                cx,
            ),
            host: field(
                "Host",
                p.map(|p| p.host.clone()).unwrap_or_default(),
                false,
                window,
                cx,
            ),
            username: field(
                "Username",
                p.map(|p| p.username.clone()).unwrap_or_default(),
                false,
                window,
                cx,
            ),
            port: field(
                "Port",
                p.map_or(22, |p| p.port).to_string(),
                false,
                window,
                cx,
            ),
            group: field(
                "Optional group",
                p.and_then(|p| p.group.clone()).unwrap_or_default(),
                false,
                window,
                cx,
            ),
            color: field(
                "Optional #RRGGBB or emerald, cobalt, amber, violet, coral",
                p.and_then(|p| p.color_tag.clone()).unwrap_or_default(),
                false,
                window,
                cx,
            ),
            form: AuthFields::new(p, false, window, cx),
            original: profile,
        };
        self.present(Modal::Edit(Box::new(editor)), window, cx);
    }

    pub(crate) fn delete_session(
        &mut self,
        profile: SessionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.present(Modal::Delete(profile), window, cx);
    }

    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.present(Modal::Settings(SettingsModal::default()), window, cx);
    }

    pub(crate) fn prompt_auth(
        &mut self,
        profile: SessionProfile,
        placement: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = AuthFields::new(Some(&profile), true, window, cx);
        self.present(
            Modal::Authentication(Box::new(Authentication {
                profile,
                placement,
                form,
            })),
            window,
            cx,
        );
    }

    pub(crate) fn prompt_host_key(
        &mut self,
        pane: PaneId,
        generation: u64,
        challenge: HostKeyChallenge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if challenge.responder.is_closed() {
            return;
        }
        self.present(
            Modal::HostKey {
                pane,
                generation,
                recovery_focus: challenge
                    .is_changed
                    .then(|| [cx.focus_handle(), cx.focus_handle()]),
                challenge,
            },
            window,
            cx,
        );
    }

    pub(crate) fn prompt_keyboard(
        &mut self,
        pane: PaneId,
        generation: u64,
        challenge: KeyboardInteractiveChallenge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fields = challenge
            .prompts
            .iter()
            .map(|prompt| field("", String::new(), !prompt.echo, window, cx))
            .collect();
        self.present(
            Modal::Keyboard {
                pane,
                generation,
                challenge,
                fields,
            },
            window,
            cx,
        );
    }

    pub(crate) fn prompt_conflict(
        &mut self,
        pane: PaneId,
        generation: u64,
        info: ConflictInfo,
        responder: oneshot::Sender<ConflictDecision>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.present(
            Modal::Conflict {
                pane,
                generation,
                info,
                responder,
                apply_to_all: false,
            },
            window,
            cx,
        );
    }

    pub(crate) fn finish_import(
        &mut self,
        mut report: ImportReport,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = &self.store else {
            self.show_toast("Session storage is unavailable".into(), None, cx);
            return;
        };
        let mut saved = Vec::new();
        for profile in std::mem::take(&mut report.imported) {
            if self.profiles.iter().any(|existing| {
                existing.name == profile.name
                    && existing.host.eq_ignore_ascii_case(&profile.host)
                    && existing.port == profile.port
                    && existing.username == profile.username
            }) {
                report.warnings.push(rssh_config::ImportDiagnostic {
                    alias: Some(profile.name),
                    message: "A matching session already exists".into(),
                });
                continue;
            }
            match store.create_session(&profile) {
                Ok(()) => {
                    self.profiles.push(profile.clone());
                    saved.push(profile);
                }
                Err(error) => report.warnings.push(rssh_config::ImportDiagnostic {
                    alias: Some(profile.name),
                    message: error.to_string(),
                }),
            }
        }
        report.imported = saved;
        self.present(Modal::Import(report), window, cx);
    }

    fn present(&mut self, modal: Modal, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() {
            self.modal_queue.push_back(modal);
            return;
        }
        self.palette = None;
        self.modal = Some(modal);
        self.focus_modal(window, cx);
        cx.notify();
    }

    fn focus_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = self.modal.as_ref().and_then(Modal::initial_field) {
            input.update(cx, |input, cx| input.focus(window, cx));
        } else {
            window.focus(&self.modal_focus, cx);
        }
    }

    fn next_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = None;
        while let Some(next) = self.modal_queue.pop_front() {
            if next.valid(self) {
                self.present(next, window, cx);
                return;
            }
        }
        self.focus_workspace(window, cx);
        cx.notify();
    }

    fn remove_prompts(
        &mut self,
        predicate: impl Fn(&Modal) -> bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal_queue.retain(|modal| !predicate(modal));
        if self.modal.as_ref().is_some_and(predicate) {
            self.next_modal(window, cx);
        }
    }

    pub(crate) fn remove_pane_prompts(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remove_prompts(|modal| modal.owner() == Some(pane), window, cx);
    }

    pub(crate) fn remove_conflict_prompts(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remove_prompts(
            |modal| matches!(modal, Modal::Conflict { pane: id, .. } if *id == pane),
            window,
            cx,
        );
    }

    pub(crate) fn remove_stale_prompts(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remove_prompts(
            |modal| modal.owner() == Some(pane) && !matches!(modal, Modal::Authentication(_)),
            window,
            cx,
        );
    }

    pub(crate) fn handle_modal_key(
        &mut self,
        key: &str,
        control: bool,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(Modal::HostKey {
            recovery_focus: Some([accept_once, replace]),
            ..
        }) = &self.modal
        {
            if let Some(action) = changed_host_key_shortcut(key, control, shift) {
                self.submit_modal(action, window, cx);
                return true;
            }
            if key == "tab" && !control {
                let choices = [&self.modal_focus, accept_once, replace];
                let current = choices
                    .iter()
                    .position(|focus| focus.is_focused(window))
                    .unwrap_or(0);
                let step = if shift { choices.len() - 1 } else { 1 };
                window.focus(choices[(current + step) % choices.len()], cx);
                return true;
            }
        }
        if (key == "escape" && !control)
            || (control
                && !shift
                && key == "c"
                && matches!(self.modal, Some(Modal::Conflict { .. })))
        {
            if let Some(Modal::Conflict { pane, .. }) = self.modal {
                self.cancel_transfer(pane, cx);
            }
            self.submit_modal(Submit::Dismiss, window, cx);
            return true;
        }
        if key == "enter"
            && !control
            && !shift
            && matches!(
                self.modal,
                Some(
                    Modal::Quick(_)
                        | Modal::Authentication(_)
                        | Modal::Edit(_)
                        | Modal::Keyboard { .. }
                )
            )
        {
            self.submit_modal(Submit::Main, window, cx);
            return true;
        }
        // Global shortcuts stay behind the active modal.
        false
    }

    fn submit_modal(&mut self, action: Submit, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            Submit::SetAuth(kind) => {
                if let Some(fields) = self.auth_fields_mut() {
                    fields.kind = kind;
                    fields
                        .secret
                        .update(cx, |input, cx| input.set_value("", window, cx));
                }
                if matches!(self.modal, Some(Modal::Authentication(_))) {
                    self.focus_modal(window, cx);
                }
                cx.notify();
                return;
            }
            Submit::Remember => {
                if let Some(form) = self.auth_fields_mut() {
                    form.remember = !form.remember;
                    cx.notify();
                }
                return;
            }
            Submit::BrowseKey => {
                if let Some(form) = self.auth_fields_mut() {
                    let input = form.key.downgrade();
                    let picker = rfd::AsyncFileDialog::new()
                        .set_parent(window)
                        .set_title("SSH private key");
                    cx.spawn_in(window, async move |_, cx| {
                        if let Some(file) = picker.pick_file().await {
                            let _ = cx.update(|window, cx| {
                                let _ = input.update(cx, |input, cx| {
                                    input.set_value(file.path().display().to_string(), window, cx);
                                    input.focus(window, cx);
                                });
                            });
                        }
                    })
                    .detach();
                }
                return;
            }
            Submit::ChooseDownloads => {
                let picker = download_picker(window, self.settings.default_download_dir.clone());
                cx.spawn_in(window, async move |app, cx| {
                    if let Some(path) = picker.await {
                        let _ = cx.update(|_, cx| {
                            app.update(cx, |app, cx| {
                                app.settings.default_download_dir = Some(path);
                                app.update_download_settings(cx);
                            })
                        });
                    }
                })
                .detach();
                return;
            }
            Submit::FixedDownloads(enabled) => {
                self.settings.always_use_download_dir = enabled;
                self.update_download_settings(cx);
                return;
            }
            Submit::Theme(choice) => {
                if self.settings.theme != choice {
                    self.toggle_theme(cx);
                }
                return;
            }
            Submit::Ligatures(enabled) => {
                self.settings.terminal_ligatures = enabled;
                self.save_settings(cx);
                cx.notify();
                return;
            }
            Submit::SettingsTab(agents) => {
                self.select_settings_tab(agents, window, cx);
                return;
            }
            Submit::Agent(action) => {
                self.update_agent_settings(action, window, cx);
                return;
            }
            Submit::Batch => {
                if let Some(Modal::Conflict { apply_to_all, .. }) = &mut self.modal {
                    *apply_to_all = !*apply_to_all;
                    cx.notify();
                }
                return;
            }
            _ => {}
        }
        let Some(modal) = self.modal.take() else {
            return;
        };
        match (modal, action) {
            (Modal::Quick(input), Submit::Main) => {
                let destination = input.read(cx).value();
                if let Err(error) = rssh_config::parse_quick_connect(&destination) {
                    self.modal = Some(Modal::Quick(input));
                    self.show_toast(error.to_string(), None, cx);
                    return;
                }
                self.next_modal(window, cx);
                self.quick_connect(destination.as_ref(), window, cx);
                return;
            }
            (Modal::Authentication(mut auth), Submit::Main) => {
                match self.resolve_temporary_auth(&mut auth, cx) {
                    Ok(material) => {
                        self.next_modal(window, cx);
                        self.start_connection(auth.profile, material, auth.placement, window, cx);
                    }
                    Err(error) => {
                        self.modal = Some(Modal::Authentication(auth));
                        self.show_toast(error, None, cx);
                    }
                }
                return;
            }
            (Modal::Edit(edit), Submit::Main) => {
                if let Err(error) = self.save_editor(&edit, cx) {
                    self.modal = Some(Modal::Edit(edit));
                    self.show_toast(error, None, cx);
                    return;
                }
            }
            (Modal::Delete(profile), Submit::Main) => {
                if let Err(error) = self.remove_session(&profile, cx) {
                    if self.profiles.iter().any(|p| p.id == profile.id) {
                        self.modal = Some(Modal::Delete(profile));
                        self.show_toast(error, None, cx);
                        return;
                    }
                    self.show_toast(error, None, cx);
                }
            }
            (Modal::HostKey { challenge, .. }, Submit::Trust(decision)) => {
                let _ = challenge.responder.send(decision);
            }
            (Modal::HostKey { challenge, .. }, _) => {
                let _ = challenge.responder.send(HostKeyDecision::Reject);
            }
            (
                Modal::Keyboard {
                    challenge, fields, ..
                },
                Submit::Main,
            ) => {
                let _ = challenge
                    .responder
                    .send(fields.iter().map(|input| read(input, cx)).collect());
            }
            (
                Modal::Conflict {
                    responder,
                    apply_to_all,
                    ..
                },
                Submit::Conflict(action),
            ) => {
                let _ = responder.send(ConflictDecision {
                    action,
                    apply_to_all,
                });
            }
            _ => {}
        }
        self.next_modal(window, cx);
    }

    fn auth_fields_mut(&mut self) -> Option<&mut AuthFields> {
        match self.modal.as_mut()? {
            Modal::Authentication(auth) => Some(&mut auth.form),
            Modal::Edit(edit) => Some(&mut edit.form),
            _ => None,
        }
    }

    fn update_download_settings(&mut self, cx: &mut Context<Self>) {
        self.save_settings(cx);
        for pane in self.panes.values() {
            pane.session.update_download_settings(&self.settings);
        }
        cx.notify();
    }

    fn resolve_temporary_auth(
        &mut self,
        auth: &mut Authentication,
        cx: &mut Context<Self>,
    ) -> Result<AuthMaterial, String> {
        let secret = read(&auth.form.secret, cx);
        let material = match auth.form.kind {
            AuthKind::Password => AuthMaterial::Password(secret),
            AuthKind::PrivateKey => AuthMaterial::PrivateKey {
                path: key_path(&auth.form, cx)?,
                passphrase: (!secret.is_empty()).then_some(secret),
            },
            AuthKind::KeyboardInteractive => AuthMaterial::KeyboardInteractive,
            AuthKind::Prompt => return Err("Choose an authentication method".into()),
        };
        if auth.form.remember {
            let existing = self
                .profiles
                .iter()
                .find(|profile| profile.id == auth.profile.id)
                .cloned();
            if existing.is_none() {
                self.save_profile(auth.profile.clone(), None, Some(&material), cx)?;
            } else {
                self.save_profile(auth.profile.clone(), existing.as_ref(), Some(&material), cx)?;
            }
            if let Some(saved) = self.profiles.iter().find(|p| p.id == auth.profile.id) {
                auth.profile = saved.clone();
            }
        }
        Ok(material)
    }

    fn save_editor(
        &mut self,
        editor: &SessionEditor,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let name = read(&editor.name, cx).trim().to_owned();
        let host = read(&editor.host, cx).trim().to_owned();
        let username = read(&editor.username, cx).trim().to_owned();
        if name.is_empty() || host.is_empty() || username.is_empty() {
            return Err("Enter a name, host, and username".into());
        }
        if host.starts_with('-')
            || host.chars().any(char::is_whitespace)
            || username.chars().any(char::is_whitespace)
        {
            return Err("Enter a valid host and username".into());
        }
        let port = read(&editor.port, cx)
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&port| port != 0)
            .ok_or_else(|| "Enter a port from 1 to 65535".to_string())?;
        let mut profile = editor
            .original
            .clone()
            .unwrap_or_else(|| SessionProfile::new(&name, &host, &username));
        profile.name = name;
        profile.host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        profile.username = username;
        profile.port = port;
        profile.group = nonempty(read(&editor.group, cx));
        profile.color_tag = nonempty(read(&editor.color, cx));
        if profile
            .color_tag
            .as_deref()
            .is_some_and(|tag| profile_color(tag).is_none())
        {
            return Err("Enter #RRGGBB or emerald, cobalt, amber, violet, coral".into());
        }
        let secret = read(&editor.form.secret, cx);
        let material = match editor.form.kind {
            AuthKind::Prompt => {
                profile.auth = AuthConfig::Prompt;
                None
            }
            AuthKind::Password
                if secret.is_empty() && matches!(profile.auth, AuthConfig::Password { .. }) =>
            {
                None
            }
            AuthKind::Password => {
                if secret.is_empty() {
                    return Err("Enter a password or choose Ask on connect".into());
                }
                Some(AuthMaterial::Password(secret))
            }
            AuthKind::PrivateKey => {
                let path = key_path(&editor.form, cx)?;
                if secret.is_empty()
                    && matches!(&profile.auth, AuthConfig::PrivateKey { key_path, .. } if *key_path == path)
                {
                    None
                } else {
                    Some(AuthMaterial::PrivateKey {
                        path,
                        passphrase: (!secret.is_empty()).then_some(secret),
                    })
                }
            }
            AuthKind::KeyboardInteractive => Some(AuthMaterial::KeyboardInteractive),
        };
        self.save_profile(profile, editor.original.as_ref(), material.as_ref(), cx)
    }

    fn save_profile(
        &mut self,
        mut profile: SessionProfile,
        old: Option<&SessionProfile>,
        material: Option<&AuthMaterial>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| "Session storage is unavailable".to_string())?;
        let keyring = KeyringCredentialStore::new();
        let mut added = None;
        if let Some(material) = material {
            let mut save_secret = |secret: &str| -> Result<String, String> {
                let id = Uuid::new_v4().to_string();
                keyring
                    .set_secret(&id, secret)
                    .map_err(|error| error.to_string())?;
                added = Some(id.clone());
                Ok(id)
            };
            profile.auth = match material {
                AuthMaterial::Password(secret) => AuthConfig::Password {
                    credential_id: save_secret(secret)?,
                },
                AuthMaterial::PrivateKey { path, passphrase } => AuthConfig::PrivateKey {
                    key_path: path.clone(),
                    passphrase_credential_id: passphrase.as_deref().map(save_secret).transpose()?,
                },
                AuthMaterial::KeyboardInteractive => AuthConfig::KeyboardInteractive,
            };
        }
        let persisted = if old.is_some() {
            store.update_session(&profile)
        } else {
            store.create_session(&profile)
        };
        if let Err(error) = persisted {
            if let Some(added) = added
                && let Err(cleanup) = keyring.delete_secret(&added)
            {
                return Err(format!("{error}\nCredential cleanup failed: {cleanup}"));
            }
            return Err(error.to_string());
        }
        let old_credential = old
            .and_then(|previous| credential_id(&previous.auth))
            .filter(|id| Some(*id) != credential_id(&profile.auth));
        if let Some(entry) = self.profiles.iter_mut().find(|p| p.id == profile.id) {
            profile.last_connected_at = entry.last_connected_at.max(profile.last_connected_at);
            *entry = profile;
        } else {
            self.profiles.push(profile);
        }
        if let Some(id) = old_credential
            && let Err(error) = keyring.delete_secret(id)
        {
            self.show_toast(error.to_string(), None, cx);
        }
        cx.notify();
        Ok(())
    }

    fn remove_session(
        &mut self,
        profile: &SessionProfile,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.store
            .as_ref()
            .ok_or_else(|| "Session storage is unavailable".to_string())?
            .delete_session(profile.id)
            .map_err(|error| error.to_string())?;
        self.profiles.retain(|item| item.id != profile.id);
        cx.notify();
        if let Some(id) = credential_id(&profile.auth) {
            KeyringCredentialStore::new()
                .delete_secret(id)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub(crate) fn render_modal(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let modal = self.modal.as_ref()?;
        let t = RsshTokens::new(self.settings.theme);
        let recovery_focus = match modal {
            Modal::HostKey { recovery_focus, .. } => recovery_focus.as_ref(),
            _ => None,
        };
        let (title, content, actions) = match modal {
            Modal::Quick(input) => (
                "Quick Connect",
                div().child(Input::new(input).aria_label("SSH destination")),
                vec![("Cancel", Submit::Dismiss), ("Connect", Submit::Main)],
            ),
            Modal::Authentication(auth) => {
                let target = format!(
                    "{}@{}:{}",
                    auth.profile.username, auth.profile.host, auth.profile.port
                );
                (
                    "Authentication",
                    stack()
                        .child(target)
                        .child(auth_fields(&auth.form, true, t, cx)),
                    vec![("Cancel", Submit::Dismiss), ("Connect", Submit::Main)],
                )
            }
            Modal::Edit(edit) => (
                if edit.original.is_some() {
                    "Edit session"
                } else {
                    "New session"
                },
                stack()
                    .child(labeled("Name", &edit.name))
                    .child(row(
                        labeled("Host", &edit.host),
                        labeled("Port", &edit.port).max_w(px(92.)),
                    ))
                    .child(labeled("Username", &edit.username))
                    .child(row(
                        labeled("Group", &edit.group),
                        labeled("Color tag", &edit.color),
                    ))
                    .child(auth_fields(&edit.form, false, t, cx)),
                vec![("Cancel", Submit::Dismiss), ("Save", Submit::Main)],
            ),
            Modal::Delete(profile) => (
                "Delete session",
                div().child(format!("Remove {} and its saved credential?", profile.name)),
                vec![("Cancel", Submit::Dismiss), ("Delete", Submit::Main)],
            ),
            Modal::Settings(settings) => {
                return Some(self.render_settings(settings, t, cx));
            }
            Modal::Import(report) => {
                let mut body = stack().child(format!(
                    "{} imported  ·  {} warnings  ·  {} blocked",
                    report.imported.len(),
                    report.warnings.len(),
                    report.blocked.len(),
                ));
                for profile in &report.imported {
                    body = body.child(format!(
                        "{}  ·  {}@{}:{}",
                        profile.name, profile.username, profile.host, profile.port
                    ));
                }
                for entry in &report.warnings {
                    body = body.child(div().text_color(t.text_secondary).child(format!(
                        "{}  {}",
                        entry.alias.as_deref().unwrap_or("OpenSSH"),
                        entry.message
                    )));
                }
                for entry in &report.blocked {
                    body = body.child(div().text_color(t.status_error).child(format!(
                        "{}  {}",
                        entry.alias.as_deref().unwrap_or("OpenSSH"),
                        entry.message
                    )));
                }
                ("OpenSSH import", body, vec![("Done", Submit::Dismiss)])
            }
            Modal::HostKey { challenge, .. } if challenge.is_changed => {
                let mono = cx.theme().mono_font_family.clone();
                let content = stack()
                    .child(
                        div()
                            .px(px(12.))
                            .py(px(8.))
                            .rounded(px(6.))
                            .bg(t.status_error)
                            .text_color(cx.theme().danger_foreground)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Possible man-in-the-middle (MITM) attack. Verify the new fingerprint with the host administrator before connecting."),
                    )
                    .child(
                        stack()
                            .gap(px(4.))
                            .child(div().text_color(t.text_secondary).child("Host"))
                            .child(host_key_endpoint(challenge)),
                    )
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("SHA-256 fingerprints"))
                    .child(host_key_comparison(
                        "Previously trusted key",
                        challenge.expected_algorithm.as_deref().unwrap_or("Unavailable"),
                        challenge.expected_fingerprint.as_deref().unwrap_or("Unavailable"),
                        mono.clone(),
                        t,
                    ))
                    .child(host_key_comparison(
                        "New key",
                        &challenge.info.algorithm,
                        &challenge.info.fingerprint,
                        mono,
                        t,
                    ));
                (
                    "Host key changed",
                    content,
                    vec![
                        ("Accept Once", Submit::Trust(HostKeyDecision::AcceptOnce)),
                        (
                            "Replace Host Key",
                            Submit::Trust(HostKeyDecision::ReplaceAndTrust),
                        ),
                        ("Abort Connection", Submit::Trust(HostKeyDecision::Reject)),
                    ],
                )
            }
            Modal::HostKey { challenge, .. } => {
                let content = stack()
                    .child(
                        div()
                            .px(px(12.))
                            .py(px(8.))
                            .rounded(px(6.))
                            .bg(t.status_connecting.opacity(0.14))
                            .text_color(t.status_connecting)
                            .child("Verify this fingerprint with the host administrator before connecting."),
                    )
                    .child(row(
                        stack()
                            .gap(px(4.))
                            .child("Host")
                            .child(host_key_endpoint(challenge)),
                        stack()
                            .gap(px(4.))
                            .child("Algorithm")
                            .child(challenge.info.algorithm.clone()),
                    ))
                    .child("SHA-256 fingerprint")
                    .child(fingerprint(
                        challenge.info.fingerprint.clone(),
                        cx.theme().mono_font_family.clone(),
                        t,
                    ));
                (
                    "Verify host key",
                    content,
                    vec![
                        ("Cancel", Submit::Trust(HostKeyDecision::Reject)),
                        ("Accept Once", Submit::Trust(HostKeyDecision::AcceptOnce)),
                        (
                            "Trust & Connect",
                            Submit::Trust(HostKeyDecision::AcceptAndTrust),
                        ),
                    ],
                )
            }
            Modal::Keyboard {
                challenge, fields, ..
            } => {
                let mut content = stack();
                if !challenge.name.is_empty() {
                    content = content.child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(challenge.name.clone()),
                    );
                }
                if !challenge.instructions.is_empty() {
                    content = content.child(
                        div()
                            .text_color(t.text_secondary)
                            .child(challenge.instructions.clone()),
                    );
                }
                for (prompt, input) in challenge.prompts.iter().zip(fields) {
                    content = content.child(labeled(prompt.prompt.clone(), input));
                }
                (
                    "Keyboard-Interactive",
                    content,
                    vec![("Cancel", Submit::Dismiss), ("Continue", Submit::Main)],
                )
            }
            Modal::Conflict {
                info, apply_to_all, ..
            } => (
                "File already exists",
                stack()
                    .child(info.file_name.clone())
                    .child(row(
                        metadata("Local", Some(info.local_size), info.local_modified, t),
                        metadata("Remote", info.remote_size, info.remote_modified, t),
                    ))
                    .child(check(
                        "conflict-batch",
                        "Apply to all in batch",
                        *apply_to_all,
                        Submit::Batch,
                        t,
                        cx,
                    )),
                vec![
                    ("Overwrite", Submit::Conflict(ConflictAction::Overwrite)),
                    ("Resume", Submit::Conflict(ConflictAction::Resume)),
                    ("Rename", Submit::Conflict(ConflictAction::Rename)),
                    ("Skip", Submit::Conflict(ConflictAction::Skip)),
                ],
            ),
        };
        let count = actions.len();
        let footer = div().flex().flex_wrap().justify_end().gap(px(8.)).children(
            actions
                .into_iter()
                .enumerate()
                .map(|(index, (label, action))| {
                    button(
                        ("modal-action", index),
                        label,
                        action,
                        index + 1 == count,
                        t,
                        cx,
                    )
                    .when_some(
                        recovery_focus,
                        |button, [accept_once, replace]| {
                            let (focus, replacement) = match action {
                                Submit::Trust(HostKeyDecision::AcceptOnce) => (accept_once, false),
                                Submit::Trust(HostKeyDecision::ReplaceAndTrust) => (replace, true),
                                _ => (&self.modal_focus, false),
                            };
                            button
                                .track_focus(focus)
                                .role(Role::Button)
                                .aria_label(label)
                                .rounded(px(16.))
                                .border_1()
                                .border_color(t.border_subtle)
                                .focus(move |style| {
                                    if replacement {
                                        style
                                            .border_color(t.status_error)
                                            .bg(t.status_error.opacity(0.18))
                                    } else {
                                        style.border_color(t.accent_primary)
                                    }
                                })
                                .when(replacement, |button| {
                                    button.bg(t.bg_elevated).border_color(t.status_error)
                                })
                        },
                    )
                }),
        );
        Some(
            div()
                .id("modal-scrim")
                .absolute()
                .inset_0()
                .occlude()
                .when(recovery_focus.is_none(), |scrim| {
                    scrim.track_focus(&self.modal_focus)
                })
                .flex()
                .items_center()
                .justify_center()
                .bg(t.bg_canvas.opacity(0.64))
                .child(
                    div()
                        .id("modal-panel")
                        .occlude()
                        .w(px(520.))
                        .max_w(relative(0.92))
                        .max_h(relative(0.9))
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        .p(px(20.))
                        .rounded(px(12.))
                        .border_1()
                        .border_color(t.border_subtle)
                        .bg(t.bg_elevated)
                        .child(
                            div()
                                .text_size(px(16.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title.to_owned()),
                        )
                        .child(
                            div()
                                .id("modal-body")
                                .overflow_y_scroll()
                                .min_h(px(0.))
                                .child(content),
                        )
                        .child(footer),
                )
                .into_any_element(),
        )
    }

    fn render_settings(
        &self,
        settings: &SettingsModal,
        t: RsshTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let header = div()
            .h(px(52.0))
            .flex_shrink_0()
            .px(px(20.0))
            .border_b_1()
            .border_color(t.border_subtle)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_primary)
                            .child("Settings"),
                    )
                    .child(settings.tabs(t, cx)),
            )
            .child(
                Button::new("settings-close")
                    .ghost()
                    .with_size(Size::Small)
                    .size(px(28.0))
                    .rounded(px(6.0))
                    .icon(IconName::Close)
                    .accessibility_label("Close Settings")
                    .tooltip("Close · Esc")
                    .on_click(cx.listener(|app, _, window, cx| {
                        app.submit_modal(Submit::Dismiss, window, cx);
                    })),
            );
        let content = match settings.visible_agents() {
            Some(agents) => agents.render(self, t, cx).into_any_element(),
            None => self.render_general_settings(t, cx).into_any_element(),
        };
        div()
            .id("modal-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .track_focus(&self.modal_focus)
            .flex()
            .items_center()
            .justify_center()
            .bg(t.bg_canvas.opacity(0.68))
            .child(
                div()
                    .id("modal-panel")
                    .role(Role::Dialog)
                    .aria_label("Settings")
                    .occlude()
                    .w(px(780.0))
                    .max_w(relative(0.92))
                    .h(px(620.0))
                    .max_h(relative(0.88))
                    .bg(t.bg_elevated)
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(t.border_subtle_solid)
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(content),
            )
            .into_any_element()
    }

    fn render_general_settings(&self, t: RsshTokens, cx: &mut Context<Self>) -> Stateful<Div> {
        let themes = [
            ("Obsidian Slate", ThemeChoice::ObsidianSlate),
            ("Porcelain Mist", ThemeChoice::PorcelainMist),
        ];
        let theme_choice = settings_segment_track(t)
            .border_1()
            .border_color(t.border_subtle)
            .children(
                themes
                    .into_iter()
                    .enumerate()
                    .map(|(index, (name, choice))| {
                        let selected = self.settings.theme == choice;
                        settings_segment(
                            ("theme-choice", index),
                            name,
                            Submit::Theme(choice),
                            selected,
                            Some(RsshTokens::new(choice).bg_canvas),
                            t,
                            cx,
                        )
                        .when(selected, |segment| segment.shadow_xs())
                    }),
            );
        let path = self
            .settings
            .default_download_dir
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "Ask every time".into());
        let choose_folder = Button::new("download-folder")
            .secondary()
            .with_size(Size::Small)
            .label("Choose…")
            .on_click(cx.listener(|app, _, window, cx| {
                app.submit_modal(Submit::ChooseDownloads, window, cx);
            }));
        let ligatures = Switch::new("terminal-ligatures")
            .with_size(Size::Small)
            .accessibility_label("Terminal font ligatures")
            .checked(self.settings.terminal_ligatures)
            .on_change(cx.listener(|app, checked: &bool, window, cx| {
                app.submit_modal(Submit::Ligatures(*checked), window, cx);
            }));
        let fixed_downloads = Switch::new("fixed-downloads")
            .with_size(Size::Small)
            .accessibility_label("Always use the download folder")
            .checked(self.settings.always_use_download_dir)
            .on_change(cx.listener(|app, checked: &bool, window, cx| {
                app.submit_modal(Submit::FixedDownloads(*checked), window, cx);
            }));
        let is_dark = cx.theme().is_dark();
        let appearance = settings_row()
            .flex_wrap()
            .child(settings_label(
                "Theme",
                div().child("Choose interface surface palette"),
                t,
            ))
            .child(theme_choice);
        let terminal = settings_row()
            .child(settings_label(
                "Terminal font ligatures",
                div().child("Enable programming ligatures in terminal font"),
                t,
            ))
            .child(ligatures);
        let transfers = div()
            .child(
                settings_row()
                    .child(settings_label(
                        "Download folder",
                        div()
                            .font_family(cx.theme().mono_font_family.clone())
                            .truncate()
                            .child(path),
                        t,
                    ))
                    .child(choose_folder),
            )
            .child(
                settings_row()
                    .border_t_1()
                    .border_color(t.border_subtle)
                    .child(settings_label(
                        "Always use the download folder",
                        div().child("Skip save dialog on incoming sz transfers"),
                        t,
                    ))
                    .child(fixed_downloads),
            );
        div()
            .id("modal-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .max_w(px(580.0))
                    .mx_auto()
                    .py(px(20.0))
                    .px(px(24.0))
                    .flex()
                    .flex_col()
                    .gap(px(20.0))
                    .child(settings_group("APPEARANCE", appearance, is_dark, t))
                    .child(settings_group("TERMINAL", terminal, is_dark, t))
                    .child(settings_group("TRANSFERS", transfers, is_dark, t)),
            )
    }
}

fn settings_tabs(show_agents: bool, t: RsshTokens, cx: &Context<AppView>) -> Div {
    settings_segment_track(t)
        .child(settings_segment(
            "settings-general",
            "General",
            Submit::SettingsTab(false),
            !show_agents,
            None,
            t,
            cx,
        ))
        .child(settings_segment(
            "settings-agents",
            "Agents",
            Submit::SettingsTab(true),
            show_agents,
            None,
            t,
            cx,
        ))
}

fn settings_segment_track(t: RsshTokens) -> Div {
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(2.0))
        .bg(t.bg_app)
        .p(px(3.0))
        .rounded(px(8.0))
}

fn settings_segment(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    action: Submit,
    selected: bool,
    swatch: Option<Hsla>,
    t: RsshTokens,
    cx: &Context<AppView>,
) -> Button {
    let selected_bg = if cx.theme().is_dark() {
        t.bg_active
    } else {
        t.bg_elevated
    };
    Button::new(id)
        .custom(
            ButtonCustomVariant::new(cx)
                .foreground(if selected {
                    t.text_primary
                } else {
                    t.text_secondary
                })
                .hover_foreground(t.text_primary),
        )
        .selected(selected)
        .toggled(selected)
        .with_size(Size::Small)
        .rounded(px(6.0))
        .border_1()
        .border_color(cx.theme().transparent)
        .when(selected, |segment| {
            segment.bg(selected_bg).border_color(t.border_subtle)
        })
        .font_weight(FontWeight::MEDIUM)
        .accessibility_label(label)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .when_some(swatch, |content, color| {
                    content.child(
                        div()
                            .size(px(8.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .border_1()
                            .border_color(t.border_subtle)
                            .bg(color),
                    )
                })
                .child(label),
        )
        .on_click(cx.listener(move |app, _, window, cx| {
            app.submit_modal(action, window, cx);
        }))
}

fn settings_group(title: &'static str, content: Div, is_dark: bool, t: RsshTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            // GPUI does not expose letter spacing. The gap is 0.04em at 11px.
            div()
                .id(title)
                .role(Role::Heading)
                .aria_label(title)
                .flex()
                .gap(px(0.44))
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.text_muted)
                .children(title.chars().map(|letter| letter.to_string())),
        )
        .child(
            div()
                .bg(if is_dark { t.bg_sidebar } else { t.bg_app })
                .rounded(px(10.0))
                .border_1()
                .border_color(t.border_subtle)
                .child(content),
        )
}

fn settings_row() -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(12.0))
}

fn settings_label(title: &'static str, subtitle: Div, t: RsshTokens) -> Div {
    div()
        .min_w_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.text_primary)
                .child(title),
        )
        .child(subtitle.text_size(px(11.5)).text_color(t.text_secondary))
}

fn field(
    placeholder: &str,
    initial: String,
    masked: bool,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder.to_owned())
            .default_value(initial)
            .masked(masked)
    })
}

fn read(input: &Entity<InputState>, cx: &Context<AppView>) -> String {
    input.read(cx).unmask_value().to_string()
}

fn nonempty(text: String) -> Option<String> {
    (!text.trim().is_empty()).then(|| text.trim().to_owned())
}

fn key_path(form: &AuthFields, cx: &Context<AppView>) -> Result<PathBuf, String> {
    let path = nonempty(read(&form.key, cx)).map(PathBuf::from);
    path.filter(|path| path.is_file())
        .ok_or_else(|| "Choose a private key file".into())
}

fn credential_id(auth: &AuthConfig) -> Option<&str> {
    match auth {
        AuthConfig::Password { credential_id } => Some(credential_id),
        AuthConfig::PrivateKey {
            passphrase_credential_id,
            ..
        } => passphrase_credential_id.as_deref(),
        _ => None,
    }
}

fn stack() -> Div {
    div().flex().flex_col().gap(px(12.))
}

fn row(left: impl IntoElement, right: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .child(left)
        .child(right)
}

fn labeled(label: impl Into<gpui_kit::SharedString>, input: &Entity<InputState>) -> Div {
    let label = label.into();
    stack()
        .min_w(px(0.))
        .flex_1()
        .gap(px(4.))
        .child(label.clone())
        .child(Input::new(input).aria_label(label))
}

fn button(
    id: impl Into<gpui_kit::ElementId>,
    label: impl Into<gpui_kit::SharedString>,
    action: Submit,
    primary: bool,
    t: RsshTokens,
    cx: &Context<AppView>,
) -> gpui_kit::Stateful<Div> {
    let hover = match action {
        Submit::Trust(HostKeyDecision::ReplaceAndTrust) => t.status_error.opacity(0.10),
        _ => t.bg_active,
    };
    div()
        .id(id)
        .flex()
        .items_center()
        .min_h(px(28.))
        .px(px(10.))
        .py(px(4.))
        .rounded(px(6.))
        .cursor_pointer()
        .bg(if primary { t.accent_subtle } else { t.bg_hover })
        .text_color(if primary {
            t.accent_primary
        } else {
            t.text_primary
        })
        .hover(move |style| style.bg(hover))
        .on_click(cx.listener(move |view, _, window, cx| view.submit_modal(action, window, cx)))
        .child(label.into())
}

fn check(
    id: &'static str,
    label: &'static str,
    checked: bool,
    action: Submit,
    t: RsshTokens,
    cx: &Context<AppView>,
) -> gpui_kit::Stateful<Div> {
    let icon = div()
        .size(px(14.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .border_1()
        .border_color(if checked {
            t.accent_primary
        } else {
            t.text_muted
        })
        .text_size(px(10.))
        .text_color(t.accent_primary)
        .child(if checked { "✓" } else { "" });
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .on_click(cx.listener(move |view, _, window, cx| view.submit_modal(action, window, cx)))
        .child(icon)
        .child(label)
}

fn auth_fields(form: &AuthFields, temporary: bool, t: RsshTokens, cx: &Context<AppView>) -> Div {
    let choices = [
        AuthKind::Prompt,
        AuthKind::Password,
        AuthKind::PrivateKey,
        AuthKind::KeyboardInteractive,
    ];
    let methods = div().flex().flex_wrap().gap(px(8.)).children(
        choices
            .into_iter()
            .enumerate()
            .filter(|(_, kind)| !temporary || *kind != AuthKind::Prompt)
            .map(|(i, kind)| {
                button(
                    ("auth-method", i),
                    kind.label(),
                    Submit::SetAuth(kind),
                    form.kind == kind,
                    t,
                    cx,
                )
            }),
    );
    let mut body = stack().child(methods);
    if form.kind == AuthKind::PrivateKey {
        body = body.child(row(
            labeled("Private key", &form.key),
            button("browse-key", "Browse", Submit::BrowseKey, false, t, cx),
        ));
    }
    if matches!(form.kind, AuthKind::PrivateKey | AuthKind::Password) {
        let label = if form.kind == AuthKind::Password {
            "Password"
        } else {
            "Passphrase (optional)"
        };
        body = body.child(labeled(label, &form.secret));
    }
    if temporary {
        body = body.child(check(
            "remember-auth",
            "Save session and authentication",
            form.remember,
            Submit::Remember,
            t,
            cx,
        ));
    }
    body
}

fn host_key_endpoint(challenge: &HostKeyChallenge) -> String {
    let host = &challenge.host;
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{}", challenge.port)
    } else {
        format!("{host}:{}", challenge.port)
    }
}

fn host_key_comparison(
    label: &str,
    algorithm: &str,
    value: &str,
    mono: SharedString,
    t: RsshTokens,
) -> Div {
    stack()
        .gap(px(4.))
        .child(
            div()
                .text_color(t.text_secondary)
                .child(format!("{label} · {algorithm}")),
        )
        .child(fingerprint(value.to_owned(), mono, t))
}

fn fingerprint(value: String, mono: SharedString, t: RsshTokens) -> Div {
    div()
        .font_family(mono)
        .text_size(px(12.))
        .px(px(12.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(t.bg_canvas)
        .child(value)
}

fn metadata(
    label: &'static str,
    size: Option<u64>,
    modified: Option<DateTime<Utc>>,
    t: RsshTokens,
) -> Div {
    stack()
        .flex_1()
        .gap(px(4.))
        .p(px(12.))
        .rounded(px(6.))
        .bg(t.bg_canvas)
        .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
        .child(
            size.map(|n| format!("{n} bytes"))
                .unwrap_or_else(|| "Size unavailable".into()),
        )
        .child(
            modified
                .map(|time| {
                    time.with_timezone(&Local)
                        .format("%Y-%m-%d %H:%M:%S %Z")
                        .to_string()
                })
                .unwrap_or_else(|| "Modified time unavailable".into()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_host_key_enter_and_escape_reject() {
        for key in ["enter", "escape"] {
            assert!(matches!(
                changed_host_key_shortcut(key, false, false),
                Some(Submit::Trust(HostKeyDecision::Reject))
            ));
        }
    }
}

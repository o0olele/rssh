use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gpui_kit::assets::{IconName as AssetIconName, icon_assets};
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, InteractiveElementExt as _,
    Selectable as _, Sizable as _,
};
use gpui_kit::{
    AppContext as _, AssetSource as _, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement as _, ParentElement as _, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use rssh_acp::{AgentHandshakeReport, ModelOption, probe_agent_handshake};
use rssh_config::{
    AgentAdapterKind, AgentIsolationMode, AgentProfile, AppSettings, ConfigStore, CredentialStore,
    KeyringCredentialStore, default_agent_profiles,
};
use uuid::Uuid;

use super::{AppView, Modal, RsshTokens, Submit, field, nonempty, read, stack};
use crate::agent_drawer::{ModelPickerRow, model_picker_rows};
use crate::session_manager::runtime;

icon_assets!(pub(crate) SettingsAssets, [Lock]);

#[derive(Default)]
pub(crate) struct SettingsModal {
    show_agents: bool,
    agents: Option<Box<AgentSettings>>,
}

impl SettingsModal {
    pub(super) fn tabs(&self, t: RsshTokens, cx: &Context<AppView>) -> Div {
        super::settings_tabs(self.show_agents, t, cx)
    }

    pub(super) fn visible_agents(&self) -> Option<&AgentSettings> {
        self.agents.as_deref().filter(|_| self.show_agents)
    }
}

#[derive(Clone, Copy)]
pub(super) enum AgentSettingsAction {
    Select(Uuid),
    Add,
    SetAdapter(AgentAdapterKind),
    AddArgument,
    RemoveArgument(usize),
    AddEnvironment(bool),
    RemoveEnvironment(usize),
    SetLocalToolsDisabled(bool),
    Save,
    ConfirmRemoval,
    CancelRemoval,
    RemoveOrReset,
    SetDefault(Option<Uuid>),
    SetIsolation(AgentIsolationMode),
    SetRemoteReadsAutoApproval(bool),
    Probe,
}

pub(super) struct AgentSettings {
    editor: Option<AgentEditor>,
    form_scroll: ScrollHandle,
    model_scroll: ScrollHandle,
    stderr_scroll: ScrollHandle,
    confirming_removal: bool,
    feedback: Option<(String, bool)>,
    probe: Option<HandshakeStatus>,
}

impl AgentSettings {
    fn new(profile: Option<AgentProfile>, window: &mut Window, cx: &mut Context<AppView>) -> Self {
        Self {
            editor: profile.map(|profile| AgentEditor::new(profile, window, cx)),
            form_scroll: ScrollHandle::new(),
            model_scroll: ScrollHandle::new(),
            stderr_scroll: ScrollHandle::new(),
            confirming_removal: false,
            feedback: None,
            probe: None,
        }
    }

    fn select(
        &mut self,
        profile: Option<AgentProfile>,
        window: &mut Window,
        cx: &mut Context<AppView>,
    ) {
        if self.editor.as_ref().map(|editor| editor.profile.id) != profile.as_ref().map(|p| p.id) {
            self.form_scroll = ScrollHandle::new();
            self.model_scroll = ScrollHandle::new();
        }
        if self
            .probe
            .as_ref()
            .is_some_and(|probe| Some(probe.profile_id()) != profile.as_ref().map(|p| p.id))
        {
            self.clear_probe();
        }
        self.editor = profile.map(|profile| AgentEditor::new(profile, window, cx));
        self.confirming_removal = false;
        self.feedback = None;
    }

    fn clear_probe(&mut self) {
        if let Some(HandshakeStatus::Running { task, .. }) = self.probe.take() {
            task.abort();
        }
        self.stderr_scroll.set_offset(Default::default());
    }

    fn finish_probe(
        &mut self,
        request_id: Uuid,
        profile_id: Uuid,
        result: Result<AgentHandshakeReport, String>,
    ) -> bool {
        if !matches!(
            self.probe,
            Some(HandshakeStatus::Running { request_id: active_request, profile_id: active_profile, .. })
                if active_request == request_id && active_profile == profile_id
        ) {
            return false;
        }
        self.probe = Some(HandshakeStatus::Finished { profile_id, result });
        self.form_scroll.scroll_to_bottom();
        true
    }
}

impl Drop for AgentSettings {
    fn drop(&mut self) {
        self.clear_probe();
    }
}

enum HandshakeStatus {
    Running {
        request_id: Uuid,
        profile_id: Uuid,
        task: tokio::task::AbortHandle,
    },
    Finished {
        profile_id: Uuid,
        result: Result<AgentHandshakeReport, String>,
    },
}

impl HandshakeStatus {
    fn profile_id(&self) -> Uuid {
        match self {
            Self::Running { profile_id, .. } | Self::Finished { profile_id, .. } => *profile_id,
        }
    }
}

struct AgentEditor {
    profile: AgentProfile,
    name: AgentField<InputState>,
    default_model: AgentField<InputState>,
    command: AgentField<InputState>,
    args: Vec<AgentField<TextareaState>>,
    environment: Vec<EnvironmentField>,
}

struct AgentField<State: 'static> {
    state: Entity<State>,
    _change: Subscription,
}

impl<State: EventEmitter<InputEvent>> AgentField<State> {
    fn new(state: Entity<State>, cx: &mut Context<AppView>) -> Self {
        let change = cx.subscribe(&state, |app, _, event, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(settings) = app.agent_settings_mut()
            {
                settings.clear_probe();
                cx.notify();
            }
        });
        Self {
            state,
            _change: change,
        }
    }
}

struct EnvironmentField {
    name: AgentField<InputState>,
    value: EnvironmentValue,
}

enum EnvironmentValue {
    Plain(AgentField<TextareaState>),
    Sensitive {
        input: AgentField<InputState>,
        credential_id: Option<String>,
    },
}

impl EnvironmentField {
    fn new(
        name: String,
        value: String,
        sensitive: bool,
        credential_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<AppView>,
    ) -> Self {
        let value = if sensitive {
            let placeholder = if credential_id.is_some() {
                "Stored · enter to replace"
            } else {
                "Value"
            };
            EnvironmentValue::Sensitive {
                input: agent_input(placeholder, value, true, window, cx),
                credential_id,
            }
        } else {
            EnvironmentValue::Plain(textarea_field("Value", value, window, cx))
        };
        Self {
            name: agent_input("Variable name", name, false, window, cx),
            value,
        }
    }
}

impl AgentEditor {
    fn new(profile: AgentProfile, window: &mut Window, cx: &mut Context<AppView>) -> Self {
        let name = agent_input("Profile name", profile.name.clone(), false, window, cx);
        let default_model = agent_input(
            "Model identifier",
            profile.default_model.clone().unwrap_or_default(),
            false,
            window,
            cx,
        );
        let command = agent_input(
            "Executable or path",
            profile.command.clone(),
            false,
            window,
            cx,
        );
        let args = profile
            .args
            .iter()
            .map(|arg| textarea_field("Argument", arg.clone(), window, cx))
            .collect();
        let mut environment = Vec::new();
        for (key, value) in &profile.env {
            environment.push(EnvironmentField::new(
                key.clone(),
                value.clone(),
                false,
                None,
                window,
                cx,
            ));
        }
        for (key, id) in &profile.secret_env_refs {
            environment.push(EnvironmentField::new(
                key.clone(),
                String::new(),
                true,
                Some(id.clone()),
                window,
                cx,
            ));
        }
        Self {
            profile,
            name,
            default_model,
            command,
            args,
            environment,
        }
    }

    fn draft(&self, cx: &Context<AppView>) -> Result<ProfileDraft, String> {
        let mut profile = self.profile.clone();
        profile.name = nonempty(read(&self.name.state, cx)).ok_or("Enter a profile name")?;
        profile.default_model = nonempty(read(&self.default_model.state, cx));
        profile.command =
            nonempty(read(&self.command.state, cx)).ok_or("Enter an executable or path")?;
        profile.args = self
            .args
            .iter()
            .map(|arg| arg.state.read(cx).unmask_value().to_string())
            .collect();
        if profile.command.contains('\0') || profile.args.iter().any(|arg| arg.contains('\0')) {
            return Err("The command and arguments cannot contain NUL characters".into());
        }
        profile.env.clear();
        profile.secret_env_refs.clear();
        let mut keys = BTreeSet::new();
        let mut secret_env = BTreeMap::new();
        for field in &self.environment {
            let key = nonempty(read(&field.name.state, cx))
                .ok_or("Enter a name for each environment variable")?;
            let value = match &field.value {
                EnvironmentValue::Plain(input) => input.state.read(cx).unmask_value().to_string(),
                EnvironmentValue::Sensitive { input, .. } => read(&input.state, cx),
            };
            if key.contains(['=', '\0']) || value.contains('\0') {
                return Err(
                    "Environment names cannot contain '=' or NUL, and values cannot contain NUL"
                        .into(),
                );
            }
            let normalized = if cfg!(windows) {
                key.to_ascii_uppercase()
            } else {
                key.clone()
            };
            if !keys.insert(normalized) {
                return Err(format!("Environment variable {key} occurs more than once"));
            }
            match &field.value {
                EnvironmentValue::Sensitive {
                    credential_id: Some(id),
                    ..
                } if value.is_empty() => {
                    profile.secret_env_refs.insert(key, id.clone());
                }
                EnvironmentValue::Sensitive { .. } => {
                    secret_env.insert(key, value);
                }
                EnvironmentValue::Plain(_) => {
                    profile.env.insert(key, value);
                }
            }
        }
        Ok(ProfileDraft {
            profile,
            secret_env,
        })
    }

    fn is_dirty(&self, saved: Option<&AgentProfile>, cx: &Context<AppView>) -> bool {
        saved.is_none_or(|saved| {
            self.draft(cx).map_or(true, |draft| {
                draft.profile != *saved || !draft.secret_env.is_empty()
            })
        })
    }
}

struct ProfileDraft {
    profile: AgentProfile,
    secret_env: BTreeMap<String, String>,
}

pub(crate) fn resolve_agent_secret_env(
    profile: &AgentProfile,
    credentials: &dyn CredentialStore,
) -> Result<BTreeMap<String, String>, String> {
    profile
        .secret_env_refs
        .iter()
        .map(|(name, id)| {
            let secret = credentials
                .get_secret(id)
                .map_err(|error| {
                    format!("Could not read {name} from the credential store: {error}")
                })?
                .ok_or_else(|| format!("The saved credential for {name} is missing"))?;
            Ok((name.clone(), secret))
        })
        .collect()
}

fn save_agent_profile(
    store: &ConfigStore,
    profiles: &[AgentProfile],
    ProfileDraft {
        mut profile,
        secret_env,
    }: ProfileDraft,
    credentials: &dyn CredentialStore,
) -> Result<(Vec<AgentProfile>, Option<String>), String> {
    let mut added = Vec::new();
    let result = (|| {
        for (name, secret) in secret_env {
            profile
                .set_secret_env(credentials, &name, &secret)
                .map_err(|error| error.to_string())?;
            added.push(profile.secret_env_refs[&name].clone());
        }
        let mut profiles = profiles.to_vec();
        let previous = if let Some(entry) = profiles.iter_mut().find(|entry| entry.id == profile.id)
        {
            std::mem::replace(entry, profile).secret_env_refs
        } else {
            profiles.push(profile);
            BTreeMap::new()
        };
        persist_agent_profiles(store, profiles, previous.values(), credentials)
    })();
    if let Err(error) = result {
        let cleanup_errors: Vec<_> = added
            .iter()
            .filter_map(|id| credentials.delete_secret(id).err())
            .collect();
        if let Some(cleanup) = cleanup_errors.first() {
            return Err(format!("{error}\nCredential cleanup failed: {cleanup}"));
        }
        return Err(error);
    }
    result
}

fn persist_agent_profiles<'a>(
    store: &ConfigStore,
    profiles: Vec<AgentProfile>,
    previous: impl IntoIterator<Item = &'a String>,
    credentials: &dyn CredentialStore,
) -> Result<(Vec<AgentProfile>, Option<String>), String> {
    store
        .save_agents(&profiles)
        .map_err(|error| error.to_string())?;
    let cleanup_error = store
        .delete_unused_agent_credentials(credentials, previous.into_iter().map(String::as_str))
        .err()
        .map(|error| format!("Saved profiles. Credential cleanup failed: {error}"));
    Ok((profiles, cleanup_error))
}

fn remove_or_reset_profile(
    store: &ConfigStore,
    profiles: &[AgentProfile],
    id: Uuid,
    credentials: &dyn CredentialStore,
) -> Result<(Vec<AgentProfile>, Option<String>), String> {
    let mut profiles = profiles.to_vec();
    let index = profiles
        .iter()
        .position(|entry| entry.id == id)
        .ok_or("This profile is no longer saved")?;
    let previous = if profiles[index].builtin_preset {
        let preset = default_agent_profiles()
            .into_iter()
            .find(|preset| preset.id == id)
            .ok_or("The original preset is unavailable")?;
        std::mem::replace(&mut profiles[index], preset)
    } else {
        profiles.remove(index)
    };
    persist_agent_profiles(
        store,
        profiles,
        previous.secret_env_refs.values(),
        credentials,
    )
}

impl AppView {
    pub(crate) fn open_agent_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.modal, Some(Modal::Settings(_))) {
            self.select_settings_tab(true, window, cx);
            return;
        }
        let profile = self
            .settings
            .resolve_default_agent_profile(&self.agent_profiles)
            .cloned();
        self.present(
            Modal::Settings(SettingsModal {
                show_agents: true,
                agents: Some(Box::new(AgentSettings::new(profile, window, cx))),
            }),
            window,
            cx,
        );
    }

    pub(super) fn select_settings_tab(
        &mut self,
        show_agents: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(Modal::Settings(settings)) = &mut self.modal {
            if show_agents && settings.agents.is_none() {
                let profile = self
                    .settings
                    .resolve_default_agent_profile(&self.agent_profiles)
                    .cloned();
                settings.agents = Some(Box::new(AgentSettings::new(profile, window, cx)));
            }
            settings.show_agents = show_agents;
            window.focus(&self.modal_focus, cx);
            cx.notify();
        }
    }

    fn agent_settings_mut(&mut self) -> Option<&mut AgentSettings> {
        match self.modal.as_mut()? {
            Modal::Settings(settings) => settings.agents.as_deref_mut(),
            _ => None,
        }
    }

    pub(super) fn update_agent_settings(
        &mut self,
        action: AgentSettingsAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use AgentSettingsAction::*;
        if !matches!(&self.modal, Some(Modal::Settings(settings)) if settings.show_agents) {
            return;
        }
        match action {
            Select(id) | SetDefault(Some(id))
                if !self.agent_profiles.iter().any(|profile| profile.id == id) =>
            {
                return;
            }
            SetDefault(id) => {
                self.settings.default_agent_profile_id = id;
                self.save_settings(cx);
            }
            SetIsolation(mode) => {
                self.settings.agent_default_isolation_mode = mode;
                self.save_settings(cx);
            }
            SetRemoteReadsAutoApproval(enabled) => {
                if self.settings.agent_auto_approve_remote_reads != enabled {
                    self.settings.agent_auto_approve_remote_reads = enabled;
                    self.save_settings(cx);
                    self.invalidate_agent_session();
                }
            }
            Save => self.save_agent_editor(window, cx),
            RemoveOrReset => self.remove_or_reset_agent_editor(window, cx),
            Probe => self.probe_agent_editor(window, cx),
            _ => self.edit_agent_settings(action, window, cx),
        }
        cx.notify();
    }

    fn edit_agent_settings(
        &mut self,
        action: AgentSettingsAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use AgentSettingsAction::*;
        let selected = match action {
            Select(id) => self
                .agent_profiles
                .iter()
                .find(|profile| profile.id == id)
                .cloned(),
            Add => Some(AgentProfile::new("New Agent", AgentAdapterKind::Custom, "")),
            _ => None,
        };
        let Some(settings) = self.agent_settings_mut() else {
            return;
        };
        if let Some(profile) = selected {
            if matches!(action, Add)
                || settings
                    .editor
                    .as_ref()
                    .is_none_or(|editor| editor.profile.id != profile.id)
            {
                settings.select(Some(profile), window, cx);
            }
            return;
        }
        let Some(editor) = &mut settings.editor else {
            return;
        };
        match action {
            SetAdapter(kind) if editor.profile.adapter_kind != kind => {
                editor.profile.adapter_kind = kind;
            }
            AddArgument => editor
                .args
                .push(textarea_field("Argument", String::new(), window, cx)),
            RemoveArgument(index) if index < editor.args.len() => {
                editor.args.remove(index);
            }
            AddEnvironment(sensitive) => editor.environment.push(EnvironmentField::new(
                String::new(),
                String::new(),
                sensitive,
                None,
                window,
                cx,
            )),
            RemoveEnvironment(index) if index < editor.environment.len() => {
                editor.environment.remove(index);
            }
            SetLocalToolsDisabled(disabled)
                if editor.profile.disable_builtin_local_tools != disabled =>
            {
                editor.profile.disable_builtin_local_tools = disabled
            }
            ConfirmRemoval => {
                settings.confirming_removal = true;
                return;
            }
            CancelRemoval => {
                settings.confirming_removal = false;
                return;
            }
            _ => return,
        }
        settings.clear_probe();
    }

    fn save_agent_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self
            .agent_settings_mut()
            .and_then(|settings| settings.editor.as_ref())
        else {
            return;
        };
        let id = editor.profile.id;
        let draft = editor.draft(cx);
        let result = draft.and_then(|draft| {
            let store = self.store.as_ref().ok_or("Agent storage is unavailable")?;
            save_agent_profile(
                store,
                &self.agent_profiles,
                draft,
                &KeyringCredentialStore::new(),
            )
        });
        self.finish_agent_profile_edit(id, result, window, cx);
    }

    fn remove_or_reset_agent_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self
            .agent_settings_mut()
            .filter(|settings| settings.confirming_removal)
            .and_then(|settings| settings.editor.as_ref().map(|editor| editor.profile.id))
        else {
            return;
        };
        let result = self
            .store
            .as_ref()
            .ok_or_else(|| "Agent storage is unavailable".to_owned())
            .and_then(|store| {
                remove_or_reset_profile(
                    store,
                    &self.agent_profiles,
                    id,
                    &KeyringCredentialStore::new(),
                )
            });
        if result.is_ok()
            && let Some(settings) = self.agent_settings_mut()
        {
            settings.clear_probe();
        }
        self.finish_agent_profile_edit(id, result, window, cx);
    }

    fn finish_agent_profile_edit(
        &mut self,
        id: Uuid,
        result: Result<(Vec<AgentProfile>, Option<String>), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (profiles, cleanup_error) = match result {
            Ok(result) => result,
            Err(error) => {
                if let Some(settings) = self.agent_settings_mut() {
                    settings.feedback = Some((error, true));
                }
                return;
            }
        };
        let selected = profiles.iter().find(|profile| profile.id == id);
        if let Some(previous) = self.agent_profiles.iter().find(|profile| profile.id == id) {
            let launch_changed = selected.is_none_or(|selected| {
                let mut launch_profile = selected.clone();
                launch_profile.name.clone_from(&previous.name);
                launch_profile
                    .default_model
                    .clone_from(&previous.default_model);
                &launch_profile != previous
            });
            if launch_changed {
                self.agent.forget_discovered_models(id);
            }
            let renamed = selected.is_some_and(|profile| profile.name != previous.name);
            if self.agent.profile_id == Some(id) && (launch_changed || renamed) {
                self.invalidate_agent_session();
            }
        }
        if selected.is_none() && self.settings.default_agent_profile_id == Some(id) {
            self.settings.default_agent_profile_id = None;
            self.save_settings(cx);
        }
        let deleted = selected.is_none();
        let active = selected
            .or_else(|| self.settings.resolve_default_agent_profile(&profiles))
            .cloned();
        self.agent_profiles = profiles;
        if let Some(settings) = self.agent_settings_mut() {
            settings.select(active, window, cx);
            settings.feedback = Some(match cleanup_error {
                Some(error) => (error, true),
                None if deleted => ("Profile deleted".into(), false),
                None => ("Saved".into(), false),
            });
        }
    }

    #[cfg(all(test, target_os = "windows"))]
    pub(crate) fn agent_default_model_input_for_test(&self) -> Option<Entity<InputState>> {
        let Some(Modal::Settings(settings)) = &self.modal else {
            return None;
        };
        let editor = settings.visible_agents()?.editor.as_ref()?;
        Some(editor.default_model.state.clone())
    }

    #[cfg(all(test, target_os = "windows"))]
    pub(crate) fn save_agent_profile_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_agent_settings(AgentSettingsAction::Save, window, cx);
    }

    fn probe_agent_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(settings) = self.agent_settings_mut() else {
            return;
        };
        if matches!(settings.probe, Some(HandshakeStatus::Running { .. })) {
            return;
        }
        let Some(editor) = &settings.editor else {
            return;
        };
        let draft = editor.draft(cx);
        settings.clear_probe();
        let draft = match draft {
            Ok(draft) => draft,
            Err(error) => {
                settings.feedback = Some((error, true));
                return;
            }
        };
        let profile_id = draft.profile.id;
        let request_id = Uuid::new_v4();
        settings.feedback = None;
        let task = runtime().spawn(test_handshake(draft));
        settings.probe = Some(HandshakeStatus::Running {
            request_id,
            profile_id,
            task: task.abort_handle(),
        });
        cx.spawn_in(window, async move |app, cx| {
            let result = task.await.unwrap_or_else(|error| Err(error.to_string()));
            let _ = cx.update(|_, cx| {
                app.update(cx, |app, cx| {
                    if app.agent_settings_mut().is_some_and(|settings| {
                        settings.finish_probe(request_id, profile_id, result)
                    }) {
                        cx.notify();
                    }
                })
            });
        })
        .detach();
    }
}

async fn test_handshake(draft: ProfileDraft) -> Result<AgentHandshakeReport, String> {
    let (profile, secret_env) = tokio::task::spawn_blocking(move || {
        let mut secret_env =
            resolve_agent_secret_env(&draft.profile, &KeyringCredentialStore::new())?;
        secret_env.extend(draft.secret_env);
        Ok::<_, String>((draft.profile, secret_env))
    })
    .await
    .map_err(|error| error.to_string())??;
    let result = probe_agent_handshake(&profile, secret_env.clone(), Duration::from_secs(30)).await;
    let mut secrets: Vec<_> = secret_env
        .values()
        .filter(|secret| !secret.is_empty())
        .collect();
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    result
        .map(|mut report| {
            report.agent_name = report.agent_name.map(|name| redact(name, &secrets));
            report.agent_version = report
                .agent_version
                .map(|version| redact(version, &secrets));
            report.stderr_tail = redact(report.stderr_tail, &secrets);
            report
        })
        .map_err(|error| redact(error.to_string(), &secrets))
}

fn redact(mut text: String, secrets: &[&String]) -> String {
    for secret in secrets {
        text = text.replace(secret.as_str(), "[REDACTED]");
    }
    text
}

const ADAPTERS: [(AgentAdapterKind, &str); 4] = [
    (AgentAdapterKind::Custom, "Custom ACP"),
    (AgentAdapterKind::DeepSeekHarness, "DeepSeek Harness"),
    (AgentAdapterKind::CodexAcp, "Codex ACP"),
    (AgentAdapterKind::ClaudeAgentAcp, "Claude Code ACP"),
];

const ISOLATION_MODES: [(AgentIsolationMode, &str); 2] = [
    (AgentIsolationMode::StrictRemote, "Strict"),
    (AgentIsolationMode::Hybrid, "Hybrid"),
];

impl AgentSettings {
    pub(super) fn render(&self, app: &AppView, t: RsshTokens, cx: &Context<AppView>) -> Div {
        let selected = self.editor.as_ref().map(|editor| editor.profile.id);
        let saved = app
            .agent_profiles
            .iter()
            .find(|profile| Some(profile.id) == selected);
        let default_id = app
            .settings
            .default_agent_profile_id
            .filter(|id| app.agent_profiles.iter().any(|profile| profile.id == *id));
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(self.sidebar(app, selected, default_id, t, cx))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .gap(px(0.))
                    .overflow_hidden()
                    .bg(t.bg_elevated)
                    .child(match &self.editor {
                        Some(editor) => self.detail(editor, saved, default_id, app, t, cx),
                        None => stack()
                            .p(px(20.))
                            .text_color(t.text_muted)
                            .child("Create an agent profile to get started.")
                            .children(self.feedback.as_ref().map(|(message, error)| {
                                div()
                                    .text_size(px(12.))
                                    .text_color(if *error {
                                        t.status_error
                                    } else {
                                        t.status_connected
                                    })
                                    .child(message.clone())
                            })),
                    }),
            )
    }

    fn sidebar(
        &self,
        app: &AppView,
        selected: Option<Uuid>,
        default_id: Option<Uuid>,
        t: RsshTokens,
        cx: &Context<AppView>,
    ) -> Div {
        use AgentSettingsAction::*;
        let profiles = &app.agent_profiles;
        let new_profile = self.editor.as_ref().filter(|editor| {
            !profiles
                .iter()
                .any(|profile| profile.id == editor.profile.id)
        });
        let profiles_list = stack()
            .id("agent-settings-profiles")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(8.))
            .py(px(4.))
            .gap(px(2.))
            .children(profiles.iter().enumerate().map(|(index, profile)| {
                let is_selected = selected == Some(profile.id);
                let is_default = default_id == Some(profile.id);
                let badge = if is_default {
                    Some(
                        profile_badge()
                            .bg(t.accent_subtle)
                            .text_color(t.accent_primary)
                            .child("Default"),
                    )
                } else if profile.builtin_preset {
                    Some(profile_badge().text_color(t.text_muted).child("Preset"))
                } else {
                    None
                };
                let accessibility_label = match (is_default, profile.builtin_preset) {
                    (true, _) => format!("{} · Default", profile.name),
                    (false, true) => format!("{} · Preset", profile.name),
                    _ => profile.name.clone(),
                };
                agent_action(("agent-settings-profile", index), Select(profile.id), cx)
                    .custom(
                        ButtonCustomVariant::new(cx)
                            .hover(t.bg_hover)
                            .active(t.bg_active),
                    )
                    .with_size(px(13.))
                    .w_full()
                    .p(px(0.))
                    .rounded(px(7.))
                    .bg(if is_selected {
                        t.bg_active
                    } else {
                        cx.theme().transparent
                    })
                    .cursor_pointer()
                    .accessibility_label(accessibility_label)
                    .child(profile_item(profile, badge, is_selected, t))
            }))
            .children(new_profile.map(|editor| {
                profile_item(
                    &editor.profile,
                    Some(
                        profile_badge()
                            .text_color(t.status_connecting)
                            .child("Unsaved"),
                    ),
                    true,
                    t,
                )
                .rounded(px(7.))
                .bg(t.bg_active)
            }));

        stack()
            .w(px(228.))
            .flex_shrink_0()
            .gap(px(0.))
            .bg(if cx.theme().is_dark() {
                t.bg_sidebar
            } else {
                t.bg_app
            })
            .border_r_1()
            .border_color(t.border_subtle)
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .px(px(12.))
                    .py(px(10.))
                    .child(section_caption("PROFILES", 11., t))
                    .child(
                        agent_button("agent-settings-add", "+ New", Add, cx)
                            .ghost()
                            .h(px(24.)),
                    ),
            )
            .child(profiles_list)
            .child(Self::preferences(
                &app.settings,
                profiles,
                default_id,
                t,
                cx,
            ))
    }

    fn preferences(
        settings: &AppSettings,
        profiles: &[AgentProfile],
        default_id: Option<Uuid>,
        t: RsshTokens,
        cx: &Context<AppView>,
    ) -> Div {
        use AgentSettingsAction::*;
        let default_profile = profiles
            .iter()
            .find(|profile| Some(profile.id) == default_id);
        let default_name =
            default_profile.map_or("First available", |profile| profile.name.as_str());
        let isolation_help = "Preselects the isolation option in the agent drawer. New sessions start in Strict Remote.";
        stack()
            .flex_shrink_0()
            .gap(px(10.))
            .p(px(12.))
            .border_t_1()
            .border_color(t.border_subtle)
            .text_size(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_caption("GLOBAL DEFAULTS", 10.5, t))
                    .child(
                        div()
                            .id("agent-global-defaults-instant")
                            .text_size(px(10.))
                            .text_color(t.text_muted)
                            .tooltip(|window, cx| {
                                Tooltip::new("Global defaults save immediately").build(window, cx)
                            })
                            .child("Instant"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        stack()
                            .min_w_0()
                            .gap(px(2.))
                            .child("Default profile")
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(t.text_muted)
                                    .child(default_name.to_owned()),
                            ),
                    )
                    .children(default_profile.map(|_| {
                        agent_button("agent-default-auto", "Auto", SetDefault(None), cx)
                            .ghost()
                            .tooltip("Use the first available profile")
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child("Default isolation")
                    .child(
                        super::settings_segment_track(t).children(
                            ISOLATION_MODES.into_iter().enumerate().map(
                                |(index, (mode, label))| {
                                    super::settings_segment(
                                        ("agent-default-mode", index),
                                        label,
                                        Submit::Agent(SetIsolation(mode)),
                                        settings.agent_default_isolation_mode == mode,
                                        None,
                                        t,
                                        cx,
                                    )
                                    .compact()
                                    .tooltip(isolation_help)
                                },
                            ),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child("Auto-approve remote reads")
                    .child(agent_switch(
                        "agent-approve-reads",
                        "Auto-approve remote reads",
                        settings.agent_auto_approve_remote_reads,
                        SetRemoteReadsAutoApproval,
                        cx,
                    )),
            )
    }

    fn detail(
        &self,
        editor: &AgentEditor,
        saved: Option<&AgentProfile>,
        default_id: Option<Uuid>,
        app: &AppView,
        t: RsshTokens,
        cx: &Context<AppView>,
    ) -> Div {
        let profile = &editor.profile;
        let name = nonempty(read(&editor.name.state, cx)).unwrap_or_else(|| profile.name.clone());
        let dirty = editor.is_dirty(saved, cx);
        let models = saved
            .filter(|saved| saved.adapter_kind == profile.adapter_kind)
            .and_then(|saved| app.agent.discovered_models(saved.id))
            .map_or(&[][..], |catalog| catalog.options.as_slice());
        let probe = self
            .probe
            .as_ref()
            .filter(|probe| probe.profile_id() == profile.id);
        let running = matches!(probe, Some(HandshakeStatus::Running { .. }));
        let is_dark = cx.theme().is_dark();

        stack()
            .flex_1()
            .min_h_0()
            .gap(px(0.))
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(20.))
                    .py(px(12.))
                    .border_b_1()
                    .border_color(t.border_subtle)
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.text_primary)
                                    .child(name),
                            )
                            .child(profile_badge().bg(t.bg_app).text_color(t.text_muted).child(
                                if profile.builtin_preset {
                                    "Preset"
                                } else {
                                    "Custom"
                                },
                            ))
                            .children(dirty.then(|| {
                                profile_badge()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_color(t.text_secondary)
                                    .child(
                                        div()
                                            .size(px(5.))
                                            .rounded_full()
                                            .bg(t.status_connecting.opacity(0.8)),
                                    )
                                    .child("Unsaved")
                            })),
                    )
                    .children(saved.map(|saved| self.profile_actions(saved, default_id, t, cx))),
            )
            .child(
                stack()
                    .id(format!("agent-settings-form-{}", profile.id))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.form_scroll)
                    .px(px(20.))
                    .py(px(16.))
                    .gap(px(18.))
                    .text_size(px(12.))
                    .child(form_group(
                        "IDENTITY & RUNTIME",
                        editor.identity(models, &self.model_scroll, t, cx),
                        is_dark,
                        t,
                    ))
                    .child(form_group(
                        "ARGUMENTS & ENVIRONMENT",
                        editor.arguments_and_environment(t, cx),
                        is_dark,
                        t,
                    ))
                    .child(form_group("SECURITY", editor.security(t, cx), is_dark, t))
                    .children(probe.map(|probe| {
                        form_group(
                            "ACP HANDSHAKE",
                            render_handshake(probe, &self.stderr_scroll, t, cx),
                            is_dark,
                            t,
                        )
                    })),
            )
            .child(self.footer(probe, running, dirty, t, cx))
    }

    fn profile_actions(
        &self,
        profile: &AgentProfile,
        default_id: Option<Uuid>,
        t: RsshTokens,
        cx: &Context<AppView>,
    ) -> Div {
        use AgentSettingsAction::*;
        let actions = div().flex().flex_shrink_0().items_center().gap(px(4.));
        let (label, confirm, description) = if profile.builtin_preset {
            (
                "Reset preset",
                "Confirm Reset",
                "Restore the original preset and remove its unused credentials",
            )
        } else {
            (
                "Delete",
                "Confirm Delete",
                "Delete this profile and its unused credentials",
            )
        };
        if self.confirming_removal {
            return actions
                .child(
                    agent_button("agent-settings-remove", confirm, RemoveOrReset, cx)
                        .danger()
                        .tooltip(description),
                )
                .child(
                    agent_button("agent-settings-cancel-removal", "Cancel", CancelRemoval, cx)
                        .ghost(),
                );
        }

        let remove = agent_button("agent-settings-confirm-removal", label, ConfirmRemoval, cx)
            .ghost()
            .tooltip(description);
        actions
            .children((default_id != Some(profile.id)).then(|| {
                agent_button(
                    "agent-default-selected",
                    "Set as Default",
                    SetDefault(Some(profile.id)),
                    cx,
                )
                .ghost()
            }))
            .child(if profile.builtin_preset {
                remove
            } else {
                remove.text_color(t.status_error)
            })
    }

    fn footer(
        &self,
        probe: Option<&HandshakeStatus>,
        running: bool,
        dirty: bool,
        t: RsshTokens,
        cx: &Context<AppView>,
    ) -> Div {
        use AgentSettingsAction::*;
        let feedback = self
            .feedback
            .as_ref()
            .filter(|(_, error)| *error || !dirty)
            .map(|(message, error)| (message.as_str(), *error))
            .or(match probe {
                Some(HandshakeStatus::Finished { result: Err(_), .. }) => {
                    Some(("Handshake failed", true))
                }
                _ => None,
            });
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .border_t_1()
            .border_color(t.border_subtle)
            .bg(t.bg_sidebar)
            .px(px(20.))
            .py(px(12.))
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        agent_button(
                            "agent-settings-probe",
                            if running {
                                "Testing…"
                            } else {
                                "Test ACP Handshake"
                            },
                            Probe,
                            cx,
                        )
                        .secondary()
                        .disabled(running),
                    )
                    .children(feedback.map(|(message, error)| {
                        let message = SharedString::from(message.to_owned());
                        div()
                            .id("agent-settings-feedback")
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(if error {
                                t.status_error
                            } else {
                                t.status_connected
                            })
                            .tooltip({
                                let message = message.clone();
                                move |window, cx| Tooltip::new(message.clone()).build(window, cx)
                            })
                            .child(message)
                    })),
            )
            .child(agent_button("agent-settings-save", "Save Profile", Save, cx).primary())
    }
}

fn profile_item(profile: &AgentProfile, badge: Option<Div>, selected: bool, t: RsshTokens) -> Div {
    let adapter = ADAPTERS
        .iter()
        .find(|(kind, _)| *kind == profile.adapter_kind)
        .map_or("", |(_, label)| *label);
    let subtitle = match &profile.default_model {
        Some(model) => format!("{adapter} · {model}"),
        None => adapter.to_owned(),
    };
    let name = SharedString::from(profile.name.clone());
    let subtitle = SharedString::from(subtitle);
    stack()
        .relative()
        .w_full()
        .min_w_0()
        .gap(px(2.))
        .px(px(10.))
        .py(px(8.))
        .children(selected.then(|| {
            div()
                .absolute()
                .left_0()
                .top(px(8.))
                .bottom(px(8.))
                .w(px(2.))
                .rounded_full()
                .bg(t.accent_primary)
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .id("profile-name")
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if selected {
                            t.text_primary
                        } else {
                            t.text_secondary
                        })
                        .tooltip({
                            let name = name.clone();
                            move |window, cx| Tooltip::new(name.clone()).build(window, cx)
                        })
                        .child(name),
                )
                .children(badge),
        )
        .child(
            div()
                .id("profile-adapter-model")
                .truncate()
                .text_size(px(11.))
                .text_color(t.text_muted)
                .tooltip({
                    let subtitle = subtitle.clone();
                    move |window, cx| Tooltip::new(subtitle.clone()).build(window, cx)
                })
                .child(subtitle),
        )
}

impl AgentEditor {
    fn identity(
        &self,
        models: &[ModelOption],
        model_scroll: &ScrollHandle,
        t: RsshTokens,
        cx: &Context<AppView>,
    ) -> Div {
        let mono = cx.theme().mono_font_family.clone();
        stack()
            .child(agent_field("Profile name", Input::new(&self.name.state), t))
            .child(
                stack()
                    .gap(px(5.))
                    .child(field_caption("Adapter", t))
                    .child(self.adapter_grid(t, cx)),
            )
            .child(agent_field(
                "Executable",
                Input::new(&self.command.state).font_family(mono),
                t,
            ))
            .child(self.render_default_model(models, model_scroll, t, cx))
    }

    fn adapter_grid(&self, t: RsshTokens, cx: &Context<AppView>) -> Div {
        let (selected_bg, idle_bg) = if cx.theme().is_dark() {
            (t.bg_active, t.bg_app)
        } else {
            (t.bg_elevated, t.bg_sidebar)
        };
        stack()
            .gap(px(6.))
            .children(
                ADAPTERS
                    .chunks_exact(2)
                    .enumerate()
                    .map(|(row_index, row)| {
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.))
                            .children(row.iter().enumerate().map(
                                |(column_index, &(kind, label))| {
                                    let index = row_index * 2 + column_index;
                                    let selected = self.profile.adapter_kind == kind;
                                    let fg = if selected {
                                        t.text_primary
                                    } else {
                                        t.text_secondary
                                    };
                                    let dot = div().size(px(7.)).flex_shrink_0().rounded_full();
                                    agent_action(
                                        ("agent-adapter-kind", index),
                                        AgentSettingsAction::SetAdapter(kind),
                                        cx,
                                    )
                                    .custom(
                                        ButtonCustomVariant::new(cx)
                                            .color(t.border_subtle)
                                            .foreground(fg)
                                            .hover_foreground(t.text_primary)
                                            .hover(t.bg_hover)
                                            .active(t.bg_active),
                                    )
                                    .selected(selected)
                                    .toggled(selected)
                                    .small()
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(32.))
                                    .px(px(10.))
                                    .rounded(px(7.))
                                    .border_1()
                                    .border_color(if selected {
                                        t.border_strong
                                    } else {
                                        t.border_subtle
                                    })
                                    .bg(if selected { selected_bg } else { idle_bg })
                                    .cursor_pointer()
                                    .accessibility_label(label)
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(if selected {
                                                dot.bg(t.accent_primary)
                                            } else {
                                                dot.border_1().border_color(t.border_subtle_solid)
                                            })
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(12.))
                                                    .font_weight(if selected {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::NORMAL
                                                    })
                                                    .child(label),
                                            ),
                                    )
                                },
                            ))
                    }),
            )
    }

    fn render_default_model(
        &self,
        models: &[ModelOption],
        scroll: &ScrollHandle,
        t: RsshTokens,
        cx: &Context<AppView>,
    ) -> Div {
        const NO_MODELS_HELP: &str = "Start a session with this profile to discover available models, or type a model ID above.";
        let model_input =
            Input::new(&self.default_model.state).font_family(cx.theme().mono_font_family.clone());
        let current = read(&self.default_model.state, cx);
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(if models.is_empty() {
                div()
                    .id("agent-default-model-empty")
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(t.text_muted)
                    .tooltip(|window, cx| Tooltip::new(NO_MODELS_HELP).build(window, cx))
                    .child(NO_MODELS_HELP)
                    .into_any_element()
            } else {
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_muted)
                    .child(format!("Discovered models ({})", models.len()))
                    .into_any_element()
            })
            .children((!current.is_empty()).then(|| {
                let input = self.default_model.state.clone();
                Button::new("agent-default-model-clear")
                    .label("Clear")
                    .ghost()
                    .small()
                    .compact()
                    .text_color(t.text_muted)
                    .on_click(move |_, window, cx| {
                        input.update(cx, |input, cx| input.replace_all("", window, cx));
                    })
            }));
        #[cfg(all(test, target_os = "windows"))]
        let header = header.on_children_prepainted(|bounds, _, _| {
            window_tests::CLEAR_MODEL_BOUNDS.set(bounds.get(1).copied());
        });
        let field = agent_field("Default model", model_input, t);
        if models.is_empty() {
            return field.child(header);
        }

        let rows = stack().gap(px(0.)).flex_shrink_0().children(
            model_picker_rows(models).into_iter().map(|row| match row {
                ModelPickerRow::Group(_, group) => div()
                    .px(px(6.))
                    .pt(px(4.))
                    .pb(px(2.))
                    .truncate()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_muted)
                    .child(group.to_uppercase())
                    .into_any_element(),
                ModelPickerRow::Option(index, model) => self
                    .model_option(index, model, current.trim(), t, cx)
                    .into_any_element(),
            }),
        );
        #[cfg(all(test, target_os = "windows"))]
        let rows = rows.on_children_prepainted(|bounds, _, _| {
            window_tests::LAST_MODEL_BOUNDS.set(bounds.last().copied());
        });

        field
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_muted)
                    .child("Optional · leave blank to use agent default"),
            )
            .child(header)
            .child(nested_scroll_area(
                "agent-default-model-options",
                div()
                    .max_h(px(136.))
                    .bg(t.bg_app)
                    .rounded(px(8.))
                    .border_1()
                    .border_color(t.border_subtle)
                    .p(px(5.))
                    .child(rows),
                scroll,
            ))
    }

    fn model_option(
        &self,
        index: usize,
        model: &ModelOption,
        current: &str,
        t: RsshTokens,
        cx: &Context<AppView>,
    ) -> Button {
        let input = self.default_model.state.clone();
        let value = model.value.clone();
        let selected = current == value.as_str();
        let fg = if selected {
            t.accent_primary
        } else {
            t.text_primary
        };
        let tooltip = model.group.as_ref().map_or_else(
            || model.label.clone(),
            |group| format!("{} · {group}", model.label),
        );
        let name = div()
            .min_w_0()
            .truncate()
            .text_size(px(12.))
            .font_family(cx.theme().mono_font_family.clone())
            .child(model.label.clone());
        let row = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(name)
            .children(selected.then(|| {
                Icon::new(IconName::Check)
                    .with_size(px(12.))
                    .flex_shrink_0()
                    .text_color(t.accent_primary)
            }));
        Button::new(("agent-default-model-option", index))
            .custom(
                ButtonCustomVariant::new(cx)
                    .foreground(fg)
                    .hover(t.bg_hover)
                    .active(t.bg_active),
            )
            .selected(selected)
            .toggled(selected)
            .small()
            .w_full()
            .h(px(26.))
            .px(px(8.))
            .rounded(px(6.))
            .bg(if selected {
                t.accent_subtle
            } else {
                cx.theme().transparent
            })
            .text_color(fg)
            .cursor_pointer()
            .accessibility_label(tooltip.clone())
            .tooltip(tooltip)
            .child(row)
            .on_click(move |_, window, cx| {
                input.update(cx, |input, cx| input.replace_all(value.clone(), window, cx));
            })
    }

    fn arguments_and_environment(&self, t: RsshTokens, cx: &Context<AppView>) -> Div {
        use AgentSettingsAction::*;
        let mono = cx.theme().mono_font_family.clone();
        stack()
            .child(
                stack()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(field_caption("Arguments", t))
                            .child(agent_add_button(
                                "agent-argument-add",
                                "+ Add",
                                AddArgument,
                                t,
                                cx,
                            )),
                    )
                    .children(
                        self.args
                            .is_empty()
                            .then(|| empty_rows("No CLI arguments", t)),
                    )
                    .children(self.args.iter().enumerate().map(|(index, arg)| {
                        let number = index + 1;
                        div()
                            .flex()
                            .items_start()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .min_w(px(24.))
                                    .pt(px(6.))
                                    .text_size(px(11.))
                                    .text_color(t.text_muted)
                                    .font_family(mono.clone())
                                    .child(format!("#{number}")),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Textarea::new(&arg.state)
                                        .aria_label(format!("Argument {number}"))
                                        .font_family(mono.clone()),
                                ),
                            )
                            .child(remove_row_button(
                                ("agent-argument-remove", index),
                                "Remove argument",
                                RemoveArgument(index),
                                cx,
                            ))
                    })),
            )
            .child(
                stack()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(field_caption("Environment & Secrets", t))
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .gap(px(4.))
                                    .child(agent_add_button(
                                        "agent-environment-add",
                                        "+ Variable",
                                        AddEnvironment(false),
                                        t,
                                        cx,
                                    ))
                                    .child(agent_add_button(
                                        "agent-secret-add",
                                        "+ Secret",
                                        AddEnvironment(true),
                                        t,
                                        cx,
                                    )),
                            ),
                    )
                    .children(
                        self.environment
                            .is_empty()
                            .then(|| empty_rows("No environment overrides", t)),
                    )
                    .children((!self.environment.is_empty()).then(|| {
                        div()
                            .flex()
                            .gap(px(8.))
                            .pr(px(32.))
                            .text_size(px(10.5))
                            .text_color(t.text_muted)
                            .child(div().w(px(150.)).flex_shrink_0().child("NAME"))
                            .child(div().flex_1().child("VALUE"))
                    }))
                    .children(
                        self.environment
                            .iter()
                            .enumerate()
                            .map(|(index, variable)| {
                                let value = match &variable.value {
                                    EnvironmentValue::Plain(input) => Textarea::new(&input.state)
                                        .aria_label("Value")
                                        .font_family(mono.clone())
                                        .into_any_element(),
                                    EnvironmentValue::Sensitive { input, .. } => {
                                        Input::new(&input.state)
                                            .small()
                                            .aria_label("Sensitive value")
                                            .font_family(mono.clone())
                                            .prefix(
                                                settings_lock()
                                                    .with_size(px(12.))
                                                    .text_color(t.text_muted),
                                            )
                                            .into_any_element()
                                    }
                                };
                                div()
                                    .flex()
                                    .items_start()
                                    .gap(px(8.))
                                    .child(
                                        div().w(px(150.)).flex_shrink_0().child(
                                            Input::new(&variable.name.state)
                                                .small()
                                                .aria_label("Variable name")
                                                .font_family(mono.clone()),
                                        ),
                                    )
                                    .child(div().flex_1().min_w_0().child(value))
                                    .child(remove_row_button(
                                        ("agent-environment-remove", index),
                                        "Remove environment variable",
                                        RemoveEnvironment(index),
                                        cx,
                                    ))
                            }),
                    ),
            )
    }

    fn security(&self, t: RsshTokens, cx: &Context<AppView>) -> Div {
        const LABEL: &str = "Disable built-in local tools when supported";
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                stack().gap(px(5.)).child(field_caption(LABEL, t)).child(
                    div()
                        .text_size(px(11.))
                        .text_color(t.text_muted)
                        .child("Recommended for Strict Remote isolation"),
                ),
            )
            .child(agent_switch(
                "agent-disable-local-tools",
                LABEL,
                self.profile.disable_builtin_local_tools,
                AgentSettingsAction::SetLocalToolsDisabled,
                cx,
            ))
    }
}

fn render_handshake(
    status: &HandshakeStatus,
    stderr_scroll: &ScrollHandle,
    t: RsshTokens,
    cx: &Context<AppView>,
) -> Div {
    let card = stack();
    let HandshakeStatus::Finished { result, .. } = status else {
        return card.child(div().text_color(t.text_muted).child("Testing…"));
    };
    match result {
        Ok(report) => {
            let name = report.agent_name.as_deref().unwrap_or("Unreported");
            let agent = report
                .agent_version
                .as_ref()
                .map_or_else(|| name.to_owned(), |version| format!("{name} · {version}"));
            card.child(div().flex().child(diagnostic_badge(
                "Connected",
                t.status_connected,
                t.status_connected.opacity(0.12),
            )))
            .child(diagnostic_row(
                "Protocol",
                div().child(report.protocol_version.to_string()),
                t,
            ))
            .child(diagnostic_row("Agent", div().min_w_0().child(agent), t))
            .child(diagnostic_row(
                "MCP",
                div().flex().flex_wrap().gap(px(4.)).children(
                    [
                        ("HTTP", report.supports_http_mcp),
                        ("SSE", report.supports_sse_mcp),
                    ]
                    .into_iter()
                    .map(|(transport, supported)| {
                        let (label, fg, bg) = if supported {
                            (
                                format!("{transport} supported"),
                                t.status_connected,
                                t.status_connected.opacity(0.12),
                            )
                        } else {
                            (format!("{transport} unavailable"), t.text_muted, t.bg_app)
                        };
                        diagnostic_badge(label, fg, bg)
                    }),
                ),
                t,
            ))
            .children(render_stderr(&report.stderr_tail, stderr_scroll, t, cx))
        }
        Err(error) => {
            let (message, stderr) = error.split_once("\nAgent stderr:\n").unwrap_or((error, ""));
            card.child(
                div()
                    .bg(t.status_error.opacity(0.10))
                    .rounded(px(6.))
                    .px(px(10.))
                    .py(px(8.))
                    .text_color(t.status_error)
                    .child(message.to_owned()),
            )
            .children(render_stderr(stderr, stderr_scroll, t, cx))
        }
    }
}

fn render_stderr(
    stderr: &str,
    scroll: &ScrollHandle,
    t: RsshTokens,
    cx: &Context<AppView>,
) -> Option<Div> {
    (!stderr.trim().is_empty()).then(|| {
        stack()
            .gap(px(4.))
            .child(div().text_color(t.text_muted).child("stderr"))
            .child(nested_scroll_area(
                "agent-handshake-stderr",
                div()
                    .max_h(px(140.))
                    .p(px(8.))
                    .pr(px(14.))
                    .bg(t.bg_canvas)
                    .rounded(px(6.))
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(11.5))
                    .child(div().flex_shrink_0().child(stderr.to_owned())),
                scroll,
            ))
    })
}

fn nested_scroll_area(
    id: &'static str,
    viewport: Div,
    scroll: &ScrollHandle,
) -> gpui_kit::Stateful<Div> {
    let transparent = gpui_kit::transparent_black();
    div()
        .id(id)
        .relative()
        .child(
            viewport
                .id("viewport")
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .lock_scroll_axis()
                .track_scroll(scroll)
                // GPUI's native handler updates this viewport before the bubble callback.
                .on_scroll(|_, _, cx| cx.stop_propagation()),
        )
        .child(
            div().absolute().inset_0().child(
                Scrollbar::vertical(scroll)
                    .mode(ScrollbarMode::Always)
                    .viewport_from_layout()
                    .styles(|styles| {
                        styles.track(|track| {
                            track
                                .width(px(10.))
                                .bg(transparent)
                                .border_color(transparent)
                        })
                    }),
            ),
        )
}

fn diagnostic_row(label: &'static str, value: Div, t: RsshTokens) -> Div {
    div()
        .flex()
        .items_start()
        .gap(px(8.))
        .child(
            div()
                .w(px(64.))
                .flex_shrink_0()
                .text_color(t.text_muted)
                .child(label),
        )
        .child(value)
}

fn diagnostic_badge(label: impl Into<SharedString>, fg: gpui_kit::Hsla, bg: gpui_kit::Hsla) -> Div {
    div()
        .px(px(6.))
        .py(px(2.))
        .rounded_full()
        .text_size(px(10.))
        .text_color(fg)
        .bg(bg)
        .child(label.into())
}

fn section_caption(label: &'static str, size: f32, t: RsshTokens) -> Div {
    div()
        .text_size(px(size))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(t.text_muted)
        .child(label)
}

fn form_group(label: &'static str, content: Div, is_dark: bool, t: RsshTokens) -> Div {
    super::settings_group(label, content.p(px(14.)), is_dark, t).flex_shrink_0()
}

fn profile_badge() -> Div {
    div()
        .flex_shrink_0()
        .text_size(px(10.))
        .font_weight(FontWeight::MEDIUM)
        .px(px(5.))
        .py(px(1.))
        .rounded(px(4.))
}

fn field_caption(label: &'static str, t: RsshTokens) -> Div {
    div()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.text_secondary)
        .child(label)
}

fn agent_field(label: &'static str, input: Input, t: RsshTokens) -> Div {
    stack()
        .gap(px(5.))
        .child(field_caption(label, t))
        .child(input.small().aria_label(label))
}

fn empty_rows(message: &'static str, t: RsshTokens) -> Div {
    div()
        .bg(t.bg_app)
        .rounded(px(6.))
        .border_1()
        .border_color(t.border_subtle)
        .px(px(10.))
        .py(px(8.))
        .text_size(px(11.5))
        .text_color(t.text_muted)
        .child(message)
}

fn agent_input(
    placeholder: &str,
    value: String,
    masked: bool,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> AgentField<InputState> {
    let state = field(placeholder, value, masked, window, cx);
    AgentField::new(state, cx)
}

fn textarea_field(
    placeholder: &'static str,
    value: String,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> AgentField<TextareaState> {
    let state = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(1, 4)
            .placeholder(placeholder)
            .default_value(value)
    });
    AgentField::new(state, cx)
}

fn settings_lock() -> Icon {
    let path = AssetIconName::Lock.path();
    let data = SettingsAssets
        .load(path.as_ref())
        .expect("load the bundled Settings lock icon")
        .expect("bundle the Settings lock icon");
    Icon::default().data(data.as_ref())
}

fn agent_action(
    id: impl Into<gpui_kit::ElementId>,
    action: AgentSettingsAction,
    cx: &Context<AppView>,
) -> Button {
    Button::new(id).on_click(
        cx.listener(move |view, _, window, cx| {
            view.submit_modal(Submit::Agent(action), window, cx)
        }),
    )
}

fn agent_button(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    action: AgentSettingsAction,
    cx: &Context<AppView>,
) -> Button {
    agent_action(id, action, cx).label(label).small().compact()
}

fn agent_add_button(
    id: &'static str,
    label: &'static str,
    action: AgentSettingsAction,
    t: RsshTokens,
    cx: &Context<AppView>,
) -> Button {
    agent_action(id, action, cx)
        .custom(
            ButtonCustomVariant::new(cx)
                .color(t.border_subtle)
                .foreground(t.text_secondary)
                .hover_foreground(t.text_primary)
                .hover(t.bg_hover)
                .active(t.bg_active),
        )
        .small()
        .compact()
        .h(px(24.))
        .px(px(8.))
        .rounded(px(6.))
        .bg(t.bg_elevated)
        .border_1()
        .border_color(t.border_subtle)
        .accessibility_label(label)
        .child(div().text_size(px(11.5)).child(label))
}

fn agent_switch(
    id: &'static str,
    label: &'static str,
    checked: bool,
    action: fn(bool) -> AgentSettingsAction,
    cx: &Context<AppView>,
) -> Switch {
    Switch::new(id)
        .small()
        .accessibility_label(label)
        .checked(checked)
        .on_change(cx.listener(move |view, requested: &bool, window, cx| {
            view.submit_modal(Submit::Agent(action(*requested)), window, cx)
        }))
}

fn remove_row_button(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    action: AgentSettingsAction,
    cx: &Context<AppView>,
) -> Button {
    agent_action(id, action, cx)
        .icon(IconName::Close)
        .accessibility_label(label)
        .tooltip(label)
        .ghost()
        .small()
        .size(px(24.))
        .rounded(px(6.))
}

#[cfg(all(test, target_os = "windows"))]
mod window_tests {
    use std::{cell::Cell, rc::Rc};

    use gpui_kit::{
        App, Bounds, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, PlatformInput, Point,
        ScrollDelta, ScrollEvent, point,
    };
    use rssh_acp::SessionModelCatalog;

    use super::*;
    use crate::window_tests::{run_in_test_process, with_window};

    thread_local! {
        pub(super) static CLEAR_MODEL_BOUNDS: Cell<Option<Bounds<Pixels>>> = const { Cell::new(None) };
        pub(super) static LAST_MODEL_BOUNDS: Cell<Option<Bounds<Pixels>>> = const { Cell::new(None) };
    }

    fn redraw(window: &mut Window, cx: &mut App) {
        window.refresh();
        window.draw(cx).clear(cx);
    }

    fn scroll(window: &mut Window, cx: &mut App, position: Point<Pixels>, lines: f32) {
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position,
                delta: ScrollDelta::Lines(point(0., lines)),
                ..Default::default()
            }),
            cx,
        );
        redraw(window, cx);
    }

    fn click(window: &mut Window, cx: &mut App, position: Point<Pixels>) {
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                position,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                position,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            }),
            cx,
        );
        redraw(window, cx);
    }

    #[test]
    fn default_model_list_scrolls_independently_and_supports_select_and_clear() {
        run_in_test_process(
            concat!(
                module_path!(),
                "::default_model_list_scrolls_independently_and_supports_select_and_clear"
            ),
            || {
                with_window(|app, window, cx| {
                    let options = ["Alpha", "Beta"]
                        .into_iter()
                        .cycle()
                        .take(21)
                        .enumerate()
                        .map(|(index, provider)| ModelOption {
                            value: format!("{provider}/model-{index}"),
                            label: format!("Model {index}"),
                            group: Some(provider.into()),
                            description: None,
                        })
                        .collect();
                    let (form, list, input) = app.update(cx, |app, cx| {
                        app.agent.profile_id = Some(app.agent_profile().unwrap().id);
                        app.agent.publish_models_for_test(SessionModelCatalog {
                            config_id: "model".into(),
                            current_value: String::new(),
                            options,
                        });
                        app.open_agent_settings(window, cx);
                        let settings = app.agent_settings_mut().unwrap();
                        (
                            settings.form_scroll.clone(),
                            settings.model_scroll.clone(),
                            settings
                                .editor
                                .as_ref()
                                .unwrap()
                                .default_model
                                .state
                                .clone(),
                        )
                    });
                    redraw(window, cx);

                    assert!(form.max_offset().y > px(0.), "form must be scrollable");
                    assert!(
                        list.max_offset().y > px(0.),
                        "models must overflow the list"
                    );
                    // Bring the whole model viewport into the form, with room for Clear.
                    let adjustment =
                        (list.bounds().bottom() - form.bounds().bottom() + px(12.)).max(px(12.));
                    form.set_offset(point(px(0.), -adjustment));
                    redraw(window, cx);
                    assert!(list.bounds().intersects(&form.bounds()));
                    let over_list = list.bounds().intersect(&form.bounds()).center();
                    let form_start = form.offset();
                    let list_start = list.offset().y;

                    scroll(window, cx, over_list, -3.);
                    assert!(list.offset().y < list_start);
                    assert_eq!(form.offset(), form_start);

                    scroll(window, cx, over_list, -100.);
                    let list_bottom = list.offset();
                    assert_eq!(list_bottom.y, -list.max_offset().y);
                    assert_eq!(form.offset(), form_start);
                    scroll(window, cx, over_list, -3.);
                    assert_eq!(list.offset(), list_bottom);
                    assert_eq!(
                        form.offset(),
                        form_start,
                        "wheel at list limit reached form"
                    );

                    let row = LAST_MODEL_BOUNDS
                        .get()
                        .expect("last model row was laid out");
                    assert!(list.bounds().contains(&row.center()));
                    assert!(form.bounds().contains(&row.center()));
                    click(window, cx, row.center());
                    // Alpha was discovered first and must be grouped before Beta,
                    // even though the final catalog entry is an Alpha model.
                    assert_eq!(input.read(cx).value().as_str(), "Beta/model-19");

                    let clear = CLEAR_MODEL_BOUNDS
                        .get()
                        .expect("Clear appeared after selection");
                    assert!(form.bounds().contains(&clear.center()));
                    click(window, cx, clear.center());
                    assert!(input.read(cx).value().is_empty());
                    assert!(CLEAR_MODEL_BOUNDS.get().is_none());

                    let over_form = point(form.bounds().left() + px(8.), over_list.y);
                    assert!(!list.bounds().contains(&over_form));
                    scroll(window, cx, over_form, 3.);
                    assert!(form.offset().y > form_start.y);
                    assert_eq!(list.offset(), list_bottom);
                });
            },
        );
    }

    #[test]
    fn switching_profiles_clears_handshake_and_rejects_late_completion() {
        run_in_test_process(
            concat!(
                module_path!(),
                "::switching_profiles_clears_handshake_and_rejects_late_completion"
            ),
            || {
                with_window(|app, window, cx| {
                    let (first, second) = app.update(cx, |app, cx| {
                        app.open_agent_settings(window, cx);
                        let first = app.agent_profiles[0].id;
                        let second = app.agent_profiles[1].id;
                        app.agent_settings_mut().unwrap().probe = Some(HandshakeStatus::Finished {
                            profile_id: first,
                            result: Err("first profile diagnostic".into()),
                        });
                        app.update_agent_settings(AgentSettingsAction::Select(second), window, cx);
                        let settings = app.agent_settings_mut().unwrap();
                        assert_eq!(settings.editor.as_ref().unwrap().profile.id, second);
                        assert!(settings.probe.is_none());
                        (first, second)
                    });

                    let pending = runtime().spawn(std::future::pending::<()>());
                    let stale_request = Uuid::new_v4();
                    app.update(cx, |app, cx| {
                        app.agent_settings_mut().unwrap().probe = Some(HandshakeStatus::Running {
                            request_id: stale_request,
                            profile_id: second,
                            task: pending.abort_handle(),
                        });
                        app.update_agent_settings(AgentSettingsAction::Select(first), window, cx);
                        let settings = app.agent_settings_mut().unwrap();
                        assert!(settings.probe.is_none());

                        let request_id = Uuid::new_v4();
                        settings.probe = Some(HandshakeStatus::Running {
                            request_id,
                            profile_id: first,
                            task: runtime().spawn(async {}).abort_handle(),
                        });
                        assert!(!settings.finish_probe(
                            stale_request,
                            second,
                            Err("late result".into())
                        ));
                        assert!(!settings.finish_probe(
                            request_id,
                            second,
                            Err("wrong profile".into())
                        ));
                        assert!(settings.finish_probe(
                            request_id,
                            first,
                            Err("current result".into())
                        ));
                        assert!(matches!(
                            settings.probe.as_ref(),
                            Some(HandshakeStatus::Finished { profile_id, result: Err(message) })
                                if *profile_id == first && message == "current result"
                        ));
                    });
                    let cancelled = runtime().block_on(async {
                        tokio::time::timeout(Duration::from_secs(2), pending)
                            .await
                            .expect("previous profile probe should stop")
                    });
                    assert!(cancelled.unwrap_err().is_cancelled());
                });
            },
        );
    }

    fn assert_dirty(app: &Entity<AppView>, cx: &mut App, expected: bool) {
        app.update(cx, |app, cx| {
            let Some(Modal::Settings(settings)) = &app.modal else {
                panic!("Settings is open");
            };
            let editor = settings.visible_agents().unwrap().editor.as_ref().unwrap();
            let saved = app
                .agent_profiles
                .iter()
                .find(|profile| profile.id == editor.profile.id);
            assert_eq!(editor.is_dirty(saved, cx), expected);
        });
    }

    #[test]
    fn profile_dirty_tracks_normalized_edits_secret_replacement_and_new_drafts() {
        run_in_test_process(
            concat!(
                module_path!(),
                "::profile_dirty_tracks_normalized_edits_secret_replacement_and_new_drafts"
            ),
            || {
                let cleared_after_edit = Rc::new(Cell::new(false));
                let observed_clear = cleared_after_edit.clone();
                with_window(move |app, window, cx| {
                    let (profile_id, command, original_command, secret) =
                        app.update(cx, |app, cx| {
                            app.agent_profiles[0]
                                .secret_env_refs
                                .insert("TOKEN".into(), "stored-token-reference".into());
                            app.open_agent_settings(window, cx);
                            let settings = app.agent_settings_mut().unwrap();
                            let editor = settings.editor.as_ref().unwrap();
                            let EnvironmentValue::Sensitive { input, .. } =
                                &editor.environment[0].value
                            else {
                                panic!("stored credential uses a masked field");
                            };
                            (
                                editor.profile.id,
                                editor.command.state.clone(),
                                editor.profile.command.clone(),
                                input.state.clone(),
                            )
                        });
                    window.refresh();
                    window.draw(cx).clear(cx);
                    assert_dirty(app, cx, false);
                    command.update(cx, |input, cx| input.replace_all("", window, cx));
                    assert_dirty(app, cx, true);

                    let padded = format!("  {original_command}  ");
                    command.update(cx, |input, cx| input.replace_all(padded, window, cx));
                    assert_dirty(app, cx, false);
                    secret.update(cx, |input, cx| {
                        input.replace_all("test replacement", window, cx)
                    });
                    assert_dirty(app, cx, true);
                    secret.update(cx, |input, cx| input.replace_all("", window, cx));
                    assert_dirty(app, cx, false);

                    app.update(cx, |app, cx| {
                        app.update_agent_settings(AgentSettingsAction::Add, window, cx);
                    });
                    assert_dirty(app, cx, true);
                    app.update(cx, |app, cx| {
                        app.update_agent_settings(
                            AgentSettingsAction::Select(profile_id),
                            window,
                            cx,
                        );
                    });
                    assert_dirty(app, cx, false);

                    let model = app.update(cx, |app, _| {
                        let settings = app.agent_settings_mut().unwrap();
                        settings.probe = Some(HandshakeStatus::Finished {
                            profile_id,
                            result: Err("previous diagnostic".into()),
                        });
                        settings
                            .editor
                            .as_ref()
                            .unwrap()
                            .default_model
                            .state
                            .clone()
                    });
                    model.update(cx, |input, cx| {
                        input.replace_all("provider/model", window, cx)
                    });
                    assert_dirty(app, cx, true);

                    // GPUI delivers InputEvent after the enclosing window update.
                    let app = app.clone();
                    cx.defer(move |cx| {
                        let cleared = matches!(
                            &app.read(cx).modal,
                            Some(Modal::Settings(settings))
                                if settings.visible_agents().is_some_and(|agents| agents.probe.is_none())
                        );
                        observed_clear.set(cleared);
                    });
                });
                assert!(
                    cleared_after_edit.get(),
                    "input change clears the old handshake"
                );
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use rssh_config::MemoryCredentialStore;

    use super::*;

    #[test]
    fn saving_agent_profiles_stores_references_and_cleans_replaced_or_deleted_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(dir.path().to_path_buf());
        let credentials = MemoryCredentialStore::new();
        let initial = store.load_agents().unwrap();
        let mut profile = AgentProfile::new("Example", AgentAdapterKind::Custom, "agent");
        profile.args = vec!["--option".into(), "has spaces".into(), String::new()];
        profile.env.insert("TRACE".into(), "yes".into());
        let id = profile.id;
        let draft = |profile, value: &str| ProfileDraft {
            profile,
            secret_env: BTreeMap::from([("API_KEY".into(), value.to_owned())]),
        };
        let (profiles, warning) = save_agent_profile(
            &store,
            &initial,
            draft(profile, "first-secret"),
            &credentials,
        )
        .unwrap();
        assert!(warning.is_none());
        let saved = profiles.last().unwrap();
        let previous = saved.secret_env_refs["API_KEY"].clone();
        assert_eq!(
            resolve_agent_secret_env(saved, &credentials).unwrap()["API_KEY"],
            "first-secret"
        );
        assert_eq!(profiles, store.load_agents().unwrap());
        let file = std::fs::read_to_string(store.agents_path()).unwrap();
        assert!(file.contains(&previous));
        assert!(!file.contains("first-secret"));

        let (profiles, warning) = save_agent_profile(
            &store,
            &profiles,
            draft(saved.clone(), "second-secret"),
            &credentials,
        )
        .unwrap();
        assert!(warning.is_none());
        let saved = profiles.last().unwrap();
        let current = saved.secret_env_refs["API_KEY"].clone();
        assert_ne!(current, previous);
        assert_eq!(credentials.get_secret(&previous).unwrap(), None);
        assert_eq!(
            resolve_agent_secret_env(saved, &credentials).unwrap()["API_KEY"],
            "second-secret"
        );
        assert!(
            !std::fs::read_to_string(store.agents_path())
                .unwrap()
                .contains("second-secret")
        );

        let (remaining, warning) =
            remove_or_reset_profile(&store, &profiles, id, &credentials).unwrap();
        assert!(warning.is_none());
        assert_eq!(remaining, initial);
        assert_eq!(credentials.get_secret(&current).unwrap(), None);
    }

    #[test]
    fn resetting_builtin_restores_original_fields_and_removes_unused_credential() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(dir.path().to_path_buf());
        let credentials = MemoryCredentialStore::new();
        let presets = store.load_agents().unwrap();
        let mut profile = presets[0].clone();
        profile.name = "Renamed preset".into();
        profile.command = "local-agent".into();
        let (profiles, _) = save_agent_profile(
            &store,
            &presets,
            ProfileDraft {
                profile,
                secret_env: BTreeMap::from([("API_KEY".into(), "preset-secret".into())]),
            },
            &credentials,
        )
        .unwrap();
        let credential_id = profiles[0].secret_env_refs["API_KEY"].clone();
        let (profiles, warning) =
            remove_or_reset_profile(&store, &profiles, presets[0].id, &credentials).unwrap();
        assert!(warning.is_none());
        assert_eq!(profiles, presets);
        assert_eq!(profiles, store.load_agents().unwrap());
        assert_eq!(credentials.get_secret(&credential_id).unwrap(), None);
    }

    #[test]
    fn agents_preferences_round_trip_from_legacy_settings() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(dir.path().to_path_buf());
        std::fs::write(
            dir.path().join("settings.toml"),
            "terminal_font_size = 15.0\n",
        )
        .unwrap();
        let mut settings = store.load_settings().unwrap();
        let profiles = store.load_agents().unwrap();
        assert_eq!(
            settings.resolve_default_agent_profile(&profiles),
            profiles.first()
        );
        assert_eq!(settings.clamped_agent_drawer_width(), 360.0);
        assert_eq!(
            settings.agent_default_isolation_mode,
            AgentIsolationMode::StrictRemote
        );
        assert!(settings.agent_auto_approve_remote_reads);

        settings.default_agent_profile_id = Some(profiles[1].id);
        settings.agent_default_isolation_mode = AgentIsolationMode::Hybrid;
        settings.agent_auto_approve_remote_reads = false;
        store.save_settings(&settings).unwrap();
        let saved = store.load_settings().unwrap();
        assert_eq!(saved, settings);
        assert_eq!(
            saved.resolve_default_agent_profile(&profiles),
            profiles.get(1)
        );
        assert_eq!(saved.terminal_font_size, 15.);
    }

    #[test]
    fn probe_redacts_echoed_credentials() {
        let secret = "secret-value".to_owned();
        let short = "secret".to_owned();
        assert_eq!(
            redact(
                "Agent: secret-value\nError: secret".into(),
                &[&secret, &short]
            ),
            "Agent: [REDACTED]\nError: [REDACTED]"
        );
    }
}

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use chrono::Utc;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    AgentProfile, AppSettings, AuthConfig, ConfigError, CredentialStore, SessionProfile,
    agent::{AGENT_ENV_CREDENTIAL_PREFIX, same_env_name},
    default_agent_profiles,
};

pub const DEFAULT_RECENT_SESSIONS_LIMIT: usize = 6;
const AGENTS_FILENAME: &str = "agents.toml";

/// Resolve the diagnostic directory, preferring local application data.
pub fn diagnostic_log_directory() -> Result<PathBuf, ConfigError> {
    diagnostic_log_directory_from(dirs::data_local_dir(), dirs::config_dir)
}

fn diagnostic_log_directory_from(
    local_data: Option<PathBuf>,
    config: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, ConfigError> {
    local_data
        .or_else(config)
        .map(|directory| directory.join("rssh").join("logs"))
        .ok_or(ConfigError::NoConfigDirectory)
}

#[derive(Clone, Debug)]
pub struct ConfigStore {
    dir: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
struct SessionFile {
    #[serde(default)]
    sessions: Vec<SessionProfile>,
}

#[derive(Serialize, Deserialize)]
struct AgentFile {
    #[serde(default)]
    agents: Vec<AgentProfile>,
}

impl Default for AgentFile {
    fn default() -> Self {
        Self {
            agents: default_agent_profiles(),
        }
    }
}

impl ConfigStore {
    pub fn new() -> Result<Self, ConfigError> {
        let path = dirs::config_dir().ok_or(ConfigError::NoConfigDirectory)?;
        Ok(Self::with_dir(path.join("rssh")))
    }

    pub fn with_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn load_sessions(&self) -> Result<Vec<SessionProfile>, ConfigError> {
        Ok(self.load::<SessionFile>("sessions.toml")?.sessions)
    }

    /// Replace the stored session list in one write.
    pub fn save_sessions(&self, sessions: &[SessionProfile]) -> Result<(), ConfigError> {
        let _lock = self.lock_sessions()?;
        self.write_sessions(sessions.to_vec())
    }

    pub fn load_settings(&self) -> Result<AppSettings, ConfigError> {
        self.load("settings.toml")
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<(), ConfigError> {
        self.save("settings.toml", settings)
    }

    pub fn agents_path(&self) -> PathBuf {
        self.dir.join(AGENTS_FILENAME)
    }

    pub fn load_agents(&self) -> Result<Vec<AgentProfile>, ConfigError> {
        Ok(self.load::<AgentFile>(AGENTS_FILENAME)?.agents)
    }

    pub fn save_agents(&self, profiles: &[AgentProfile]) -> Result<(), ConfigError> {
        for profile in profiles {
            for name in profile.secret_env_refs.keys() {
                if profile.env.keys().any(|key| same_env_name(key, name)) {
                    return Err(ConfigError::AgentEnvConflict {
                        profile_id: profile.id,
                        name: name.clone(),
                    });
                }
            }
        }
        let _lock = self.lock_file("agents.lock")?;
        self.save(
            AGENTS_FILENAME,
            &AgentFile {
                agents: profiles.to_vec(),
            },
        )
    }

    /// Deletes agent-managed credential IDs that no persisted profile references.
    /// After saving, pass the IDs removed from the environment or from deleted profiles.
    pub fn delete_unused_agent_credentials<'a>(
        &self,
        credentials: &dyn CredentialStore,
        credential_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), ConfigError> {
        let _lock = self.lock_file("agents.lock")?;
        let profiles = self.load_agents()?;
        let active_ids: BTreeSet<_> = profiles
            .iter()
            .flat_map(|profile| profile.secret_env_refs.values().map(String::as_str))
            .collect();
        for id in credential_ids {
            if id.starts_with(AGENT_ENV_CREDENTIAL_PREFIX) && !active_ids.contains(id) {
                credentials.delete_secret(id)?;
            }
        }
        Ok(())
    }

    pub fn load_recent_quick(&self) -> Result<Vec<SessionProfile>, ConfigError> {
        let mut file = self.load::<SessionFile>("recent-quick.toml")?;
        file.sessions.truncate(DEFAULT_RECENT_SESSIONS_LIMIT);
        for profile in &mut file.sessions {
            profile.auth = AuthConfig::Prompt;
        }
        Ok(file.sessions)
    }

    pub fn save_recent_quick(&self, profiles: &[SessionProfile]) -> Result<(), ConfigError> {
        let sessions = profiles
            .iter()
            .take(DEFAULT_RECENT_SESSIONS_LIMIT)
            .cloned()
            .map(|mut profile| {
                profile.auth = AuthConfig::Prompt;
                profile
            })
            .collect();
        self.save("recent-quick.toml", &SessionFile { sessions })
    }

    pub fn create_session(&self, profile: &SessionProfile) -> Result<(), ConfigError> {
        let _lock = self.lock_sessions()?;
        let mut sessions = self.load_sessions()?;
        if sessions.iter().any(|session| session.id == profile.id) {
            return Err(ConfigError::SessionAlreadyExists(profile.id));
        }
        sessions.push(profile.clone());
        self.write_sessions(sessions)
    }

    pub fn get_session(&self, id: Uuid) -> Result<Option<SessionProfile>, ConfigError> {
        Ok(self
            .load_sessions()?
            .into_iter()
            .find(|session| session.id == id))
    }

    pub fn update_session(&self, profile: &SessionProfile) -> Result<(), ConfigError> {
        let _lock = self.lock_sessions()?;
        let mut sessions = self.load_sessions()?;
        let entry = sessions
            .iter_mut()
            .find(|session| session.id == profile.id)
            .ok_or(ConfigError::SessionNotFound(profile.id))?;
        let updated = SessionProfile {
            created_at: entry.created_at,
            updated_at: Utc::now(),
            last_connected_at: entry.last_connected_at.max(profile.last_connected_at),
            ..profile.clone()
        };
        *entry = updated;
        self.write_sessions(sessions)
    }

    pub fn delete_session(&self, id: Uuid) -> Result<(), ConfigError> {
        let _lock = self.lock_sessions()?;
        let mut sessions = self.load_sessions()?;
        let position = sessions
            .iter()
            .position(|session| session.id == id)
            .ok_or(ConfigError::SessionNotFound(id))?;
        sessions.remove(position);
        self.write_sessions(sessions)
    }

    pub fn grouped_sessions(
        &self,
    ) -> Result<BTreeMap<Option<String>, Vec<SessionProfile>>, ConfigError> {
        let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for session in self.load_sessions()? {
            groups
                .entry(session.group.clone())
                .or_default()
                .push(session);
        }
        Ok(groups)
    }

    pub fn search_sessions(&self, query: &str) -> Result<Vec<SessionProfile>, ConfigError> {
        let query = query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        let mut sessions = self.load_sessions()?;
        if !words.is_empty() {
            sessions.retain(|session| matches_query(session, &words));
        }
        Ok(sessions)
    }

    /// Returns up to `limit` connected sessions in reverse chronological order.
    /// Pass `None` to use the default limit of six.
    pub fn recent_sessions(
        &self,
        limit: impl Into<Option<usize>>,
    ) -> Result<Vec<SessionProfile>, ConfigError> {
        let mut sessions = self.load_sessions()?;
        sessions.retain(|session| session.last_connected_at.is_some());
        sessions.sort_by_key(|session| std::cmp::Reverse(session.last_connected_at));
        sessions.truncate(limit.into().unwrap_or(DEFAULT_RECENT_SESSIONS_LIMIT));
        Ok(sessions)
    }

    pub fn touch_last_connected(&self, id: Uuid) -> Result<(), ConfigError> {
        let _lock = self.lock_sessions()?;
        let mut sessions = self.load_sessions()?;
        let entry = sessions
            .iter_mut()
            .find(|session| session.id == id)
            .ok_or(ConfigError::SessionNotFound(id))?;
        entry.last_connected_at = Some(Utc::now());
        self.write_sessions(sessions)
    }

    fn lock_sessions(&self) -> Result<File, ConfigError> {
        self.lock_file("sessions.lock")
    }

    fn lock_file(&self, filename: &str) -> Result<File, ConfigError> {
        fs::create_dir_all(&self.dir)?;
        // Keep a stable lock file because the data file is replaced by rename.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join(filename))?;
        lock.lock()?;
        Ok(lock)
    }

    fn write_sessions(&self, sessions: Vec<SessionProfile>) -> Result<(), ConfigError> {
        self.save("sessions.toml", &SessionFile { sessions })
    }

    fn load<T: DeserializeOwned + Default>(&self, filename: &str) -> Result<T, ConfigError> {
        let path = self.dir.join(filename);
        match fs::read_to_string(&path) {
            Ok(contents) => {
                toml::from_str(&contents).map_err(|source| ConfigError::Decode { path, source })
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn save(&self, filename: &str, value: &impl Serialize) -> Result<(), ConfigError> {
        let contents = toml::to_string_pretty(value)?;
        fs::create_dir_all(&self.dir)?;
        let dest = self.dir.join(filename);
        let temporary = self.dir.join(format!(".{filename}.{}.tmp", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let result = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        let result = result.and_then(|()| fs::rename(&temporary, dest));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        Ok(result?)
    }
}

fn matches_query(session: &SessionProfile, words: &[&str]) -> bool {
    let fields = [
        session.name.as_str(),
        &session.host,
        &session.username,
        session.group.as_deref().unwrap_or_default(),
        session.notes.as_deref().unwrap_or_default(),
    ]
    .map(str::to_lowercase);
    words.iter().all(|word| {
        fields.iter().any(|field| {
            let mut characters = field.chars();
            word.chars().all(|wanted| characters.any(|ch| ch == wanted))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AgentAdapterKind, AgentIsolationMode, AuthConfig, MemoryCredentialStore, ThemeChoice,
    };
    use chrono::TimeDelta;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!("rssh-config-{}", Uuid::new_v4()));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }

        fn store(&self) -> ConfigStore {
            ConfigStore::with_dir(self.0.clone())
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn diagnostic_logs_prefer_local_data_and_fall_back_to_config() {
        let local = PathBuf::from("Local");
        let config = PathBuf::from("Roaming");
        assert_eq!(
            diagnostic_log_directory_from(Some(local.clone()), || panic!("local data available"))
                .unwrap(),
            local.join("rssh").join("logs")
        );
        assert_eq!(
            diagnostic_log_directory_from(None, || Some(config.clone())).unwrap(),
            config.join("rssh").join("logs")
        );
        assert!(matches!(
            diagnostic_log_directory_from(None, || None),
            Err(ConfigError::NoConfigDirectory)
        ));
    }

    #[test]
    fn config_round_trips_over_existing_files() {
        let directory = TestDirectory::new();
        let store = directory.store();
        assert!(store.load_sessions().unwrap().is_empty());
        assert_eq!(store.load_settings().unwrap(), AppSettings::default());

        let mut profile = SessionProfile::new("Prod", "prod.example", "root");
        profile.auth = AuthConfig::Password {
            credential_id: "system-credential".into(),
        };
        store.save_sessions(std::slice::from_ref(&profile)).unwrap();
        assert_eq!(directory.store().load_sessions().unwrap(), [profile]);
        store.save_sessions(&[]).unwrap();
        assert!(directory.store().load_sessions().unwrap().is_empty());

        let mut settings = AppSettings {
            theme: ThemeChoice::PorcelainMist,
            ..AppSettings::default()
        };
        store.save_settings(&settings).unwrap();
        settings.theme = ThemeChoice::ObsidianSlate;
        settings.sidebar_visible = false;
        settings.default_download_dir = Some(directory.0.clone());
        store.save_settings(&settings).unwrap();
        assert_eq!(directory.store().load_settings().unwrap(), settings);
        assert!(fs::read_dir(&directory.0).unwrap().all(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                != Some("tmp")
        }));
    }

    #[test]
    fn missing_optional_values_and_settings_get_defaults() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(directory.0.join("settings.toml"), "sidebar_width = 280.0\n").unwrap();
        assert_eq!(
            store.load_settings().unwrap(),
            AppSettings {
                sidebar_width: 280.0,
                ..AppSettings::default()
            }
        );

        let profile = SessionProfile::new("Server", "example.org", "user");
        let contents = toml::to_string(&SessionFile {
            sessions: vec![profile],
        })
        .unwrap();
        let contents = contents
            .lines()
            .filter(|line| !line.starts_with("port =") && !line.starts_with("keepalive_secs ="))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(directory.0.join("sessions.toml"), contents).unwrap();
        let loaded = store.load_sessions().unwrap();
        assert_eq!(loaded[0].port, 22);
        assert_eq!(loaded[0].keepalive_secs, 30);
        assert_eq!(loaded[0].group, None);
    }

    #[test]
    fn legacy_settings_get_agent_defaults() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(
            directory.0.join("settings.toml"),
            "theme = 'porcelain_mist'\nterminal_font_size = 16.0\nsidebar_width = 280.0\n",
        )
        .unwrap();

        let mut settings = store.load_settings().unwrap();
        assert_eq!(settings.theme, ThemeChoice::PorcelainMist);
        assert_eq!(settings.terminal_font_size, 16.0);
        assert_eq!(settings.sidebar_width, 280.0);
        assert_eq!(settings.default_agent_profile_id, None);
        assert_eq!(settings.agent_drawer_width, 360.0);
        assert_eq!(
            settings.agent_default_isolation_mode,
            AgentIsolationMode::StrictRemote
        );
        assert!(settings.agent_auto_approve_remote_reads);

        let profiles = store.load_agents().unwrap();
        assert_eq!(
            settings.resolve_default_agent_profile(&profiles),
            profiles.first()
        );
        assert_eq!(settings.resolve_default_agent_profile(&[]), None);
        settings.default_agent_profile_id = Some(Uuid::nil());
        assert_eq!(
            settings.resolve_default_agent_profile(&profiles),
            profiles.first()
        );
        settings.default_agent_profile_id = Some(profiles[1].id);
        assert_eq!(
            settings.resolve_default_agent_profile(&profiles),
            profiles.get(1)
        );
        assert_eq!(settings.clamped_agent_drawer_width(), 360.0);
        settings.agent_drawer_width = 120.0;
        assert_eq!(settings.clamped_agent_drawer_width(), 280.0);
        settings.agent_drawer_width = 900.0;
        assert_eq!(settings.clamped_agent_drawer_width(), 560.0);
        settings.agent_drawer_width = f32::NAN;
        assert_eq!(settings.clamped_agent_drawer_width(), 360.0);

        settings.agent_drawer_width = 450.0;
        settings.agent_default_isolation_mode = AgentIsolationMode::Hybrid;
        settings.agent_auto_approve_remote_reads = false;
        store.save_settings(&settings).unwrap();
        assert_eq!(store.load_settings().unwrap(), settings);
    }

    #[test]
    fn agent_presets_and_custom_profiles_round_trip() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let mut profiles = store.load_agents().unwrap();
        assert_eq!(profiles, default_agent_profiles());
        assert_eq!(profiles.len(), 3);
        assert_eq!(
            profiles
                .iter()
                .map(|profile| profile.id)
                .collect::<BTreeSet<_>>()
                .len(),
            3
        );
        assert!(profiles.iter().all(|profile| profile.builtin_preset));
        assert!(!store.agents_path().exists());
        assert_eq!(profiles[0].adapter_kind, AgentAdapterKind::DeepSeekHarness);
        assert_eq!(profiles[0].command, "dsh");
        assert_eq!(profiles[0].args, ["--profile", "acp"]);
        assert_eq!(profiles[1].adapter_kind, AgentAdapterKind::CodexAcp);
        assert_eq!(profiles[1].command, "npx");
        assert_eq!(profiles[1].args, ["-y", "@agentclientprotocol/codex-acp"]);
        assert_eq!(profiles[2].adapter_kind, AgentAdapterKind::ClaudeAgentAcp);
        assert_eq!(profiles[2].command, "npx");
        assert_eq!(
            profiles[2].args,
            ["-y", "@agentclientprotocol/claude-agent-acp"]
        );
        assert!(profiles[2].disable_builtin_local_tools);

        store.save_agents(&profiles).unwrap();
        let contents = fs::read_to_string(store.agents_path()).unwrap();
        fs::write(
            store.agents_path(),
            contents
                .lines()
                .filter(|line| !line.starts_with("disable_builtin_local_tools"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        assert_eq!(store.load_agents().unwrap(), profiles);

        profiles[0].name = "My DeepSeek Harness".into();
        profiles[2].disable_builtin_local_tools = false;
        let mut custom = AgentProfile::new("Custom ACP", AgentAdapterKind::Custom, "acp-agent");
        custom.args.push("--stdio".into());
        custom.env.insert("LOG_LEVEL".into(), "info".into());
        profiles.push(custom);
        store.save_agents(&profiles).unwrap();
        assert_eq!(directory.store().load_agents().unwrap(), profiles);

        store.save_agents(&[]).unwrap();
        assert!(store.load_agents().unwrap().is_empty());
    }

    #[test]
    fn legacy_agent_profiles_default_to_the_adapters_model() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(
            store.agents_path(),
            r#"
[[agents]]
id = "d0b62ebe-1647-4ee1-b06c-c2db9222073e"
name = "My DeepSeek Harness"
adapter_kind = "deep-seek-harness"
command = "dsh"
args = ["--profile", "acp"]
"#,
        )
        .unwrap();

        let mut profiles = store.load_agents().unwrap();
        assert_eq!(profiles[0].default_model, None);
        store.save_agents(&profiles).unwrap();
        assert_eq!(store.load_agents().unwrap(), profiles);

        profiles[0].default_model = Some("deepseek-official/deepseek-flash".into());
        store.save_agents(&profiles).unwrap();
        assert_eq!(store.load_agents().unwrap(), profiles);
    }

    #[test]
    fn agent_credentials_store_references_and_clean_up_removed_entries() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let credentials = MemoryCredentialStore::new();
        let name = "API_TOKEN";
        let first_secret = "sensitive-value-for-test";
        let mut profile = AgentProfile::new("Custom", AgentAdapterKind::Custom, "acp-agent");
        profile.env.insert(name.into(), first_secret.into());
        assert_eq!(
            profile
                .set_secret_env(&credentials, name, first_secret)
                .unwrap(),
            None
        );
        let original_id = profile.secret_env_refs[name].clone();
        assert!(!profile.env.contains_key(name));
        store.save_agents(std::slice::from_ref(&profile)).unwrap();
        let contents = fs::read_to_string(store.agents_path()).unwrap();
        assert!(contents.contains(&original_id));
        assert!(!contents.contains(first_secret));
        let mut profiles = store.load_agents().unwrap();
        assert_eq!(
            profiles[0]
                .get_secret_env(&credentials, name)
                .unwrap()
                .as_deref(),
            Some(first_secret)
        );

        let next_secret = "replacement-sensitive-value";
        let removed_id = profiles[0]
            .set_secret_env(&credentials, name, next_secret)
            .unwrap()
            .unwrap();
        assert_eq!(removed_id, original_id);
        let next_id = profiles[0].secret_env_refs[name].clone();
        assert_ne!(original_id, next_id);
        store
            .delete_unused_agent_credentials(&credentials, [original_id.as_str()])
            .unwrap();
        assert_eq!(
            credentials.get_secret(&original_id).unwrap().as_deref(),
            Some(first_secret)
        );

        store.save_agents(&profiles).unwrap();
        store
            .delete_unused_agent_credentials(&credentials, [original_id.as_str()])
            .unwrap();
        assert_eq!(credentials.get_secret(&original_id).unwrap(), None);

        let mut other = AgentProfile::new("Other", AgentAdapterKind::Custom, "other-agent");
        other.secret_env_refs.insert(name.into(), next_id.clone());
        profiles.push(other);
        profiles[0].secret_env_refs.remove(name);
        store.save_agents(&profiles).unwrap();
        store
            .delete_unused_agent_credentials(&credentials, [next_id.as_str()])
            .unwrap();
        assert_eq!(
            credentials.get_secret(&next_id).unwrap().as_deref(),
            Some(next_secret)
        );
        assert!(
            !fs::read_to_string(store.agents_path())
                .unwrap()
                .contains(next_secret)
        );

        profiles.pop();
        store.save_agents(&profiles).unwrap();
        store
            .delete_unused_agent_credentials(&credentials, [next_id.as_str()])
            .unwrap();
        assert_eq!(credentials.get_secret(&next_id).unwrap(), None);
    }

    #[test]
    fn saving_agents_rejects_plaintext_for_a_secret_environment_variable() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let mut profile = AgentProfile::new("Custom", AgentAdapterKind::Custom, "acp-agent");
        profile
            .secret_env_refs
            .insert("API_TOKEN".into(), "credential-id".into());
        let env_key = if cfg!(windows) {
            "api_token"
        } else {
            "API_TOKEN"
        };
        profile
            .env
            .insert(env_key.into(), "sensitive-value-for-test".into());
        assert!(matches!(
            store.save_agents(&[profile]),
            Err(ConfigError::AgentEnvConflict { .. })
        ));
        assert!(!store.agents_path().exists());
    }

    #[test]
    fn quick_connect_history_is_limited_and_omits_credentials() {
        let directory = TestDirectory::new();
        let store = directory.store();
        assert!(store.load_recent_quick().unwrap().is_empty());
        let mut entry = SessionProfile::new("Temporary", "host.example", "user");
        entry.auth = AuthConfig::Password {
            credential_id: "private-reference".into(),
        };
        store.save_recent_quick(&vec![entry.clone(); 7]).unwrap();

        let history = directory.store().load_recent_quick().unwrap();
        assert_eq!(history.len(), DEFAULT_RECENT_SESSIONS_LIMIT);
        assert_eq!(history[0].id, entry.id);
        assert_eq!(history[0].auth, AuthConfig::Prompt);
        assert!(
            !fs::read_to_string(directory.0.join("recent-quick.toml"))
                .unwrap()
                .contains("private-reference")
        );
        assert!(store.load_sessions().unwrap().is_empty());
    }

    #[test]
    fn failed_replacement_cleans_up_temporary_file() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::create_dir(directory.0.join("settings.toml")).unwrap();
        assert!(store.save_settings(&AppSettings::default()).is_err());
        assert!(directory.0.join("settings.toml").is_dir());
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    }

    #[test]
    fn session_crud_grouping_and_search() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let mut profile = SessionProfile::new("Production Server", "prod.example", "operator");
        profile.group = Some("Infra".into());
        let id = profile.id;
        store.create_session(&profile).unwrap();
        let other = SessionProfile::new("Dev", "dev.example", "developer");
        store.create_session(&other).unwrap();
        assert!(matches!(
            store.create_session(&profile),
            Err(ConfigError::SessionAlreadyExists(_))
        ));
        assert_eq!(store.get_session(id).unwrap(), Some(profile.clone()));
        assert_eq!(store.search_sessions("PRD opr").unwrap(), [profile.clone()]);
        assert_eq!(store.search_sessions(" ").unwrap().len(), 2);
        let groups = store.grouped_sessions().unwrap();
        assert_eq!(groups[&Some("Infra".into())], [profile.clone()]);
        assert_eq!(groups[&None], [other]);

        profile.name = "Production Bastion".into();
        store.update_session(&profile).unwrap();
        let actual = store.get_session(id).unwrap().unwrap();
        assert_eq!(actual.name, profile.name);
        assert_eq!(actual.created_at, profile.created_at);
        assert!(actual.updated_at >= profile.updated_at);
        store.delete_session(id).unwrap();
        assert!(store.get_session(id).unwrap().is_none());
        assert!(matches!(
            store.update_session(&profile),
            Err(ConfigError::SessionNotFound(_))
        ));
    }

    #[test]
    fn recent_sessions_are_ordered_limited_and_touch_updates_the_timestamp() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let now = Utc::now();
        let mut profiles: Vec<_> = (0..8)
            .map(|index| {
                let mut profile = SessionProfile::new(index.to_string(), "example.org", "user");
                profile.last_connected_at = Some(now - TimeDelta::seconds(10 + index));
                profile
            })
            .collect();
        let untouched = SessionProfile::new("Never connected", "example.org", "user");
        profiles.push(untouched.clone());
        store.save_sessions(&profiles).unwrap();

        assert_eq!(store.recent_sessions(None).unwrap(), profiles[..6]);
        assert_eq!(store.recent_sessions(1).unwrap(), profiles[..1]);
        assert!(store.recent_sessions(0).unwrap().is_empty());
        store.touch_last_connected(untouched.id).unwrap();
        store.update_session(&untouched).unwrap();
        let recent = &store.recent_sessions(1).unwrap()[0];
        assert_eq!(recent.id, untouched.id);
        assert!(recent.last_connected_at.unwrap() >= now);
    }

    #[test]
    fn concurrent_creates_keep_both_sessions() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for name in ["Local", "Remote"] {
                let store = store.clone();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    store
                        .create_session(&SessionProfile::new(name, "host", "user"))
                        .unwrap();
                });
            }
        });
        assert_eq!(store.load_sessions().unwrap().len(), 2);
    }
}

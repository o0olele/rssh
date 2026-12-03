use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{AgentIsolationMode, AgentProfile};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProfile {
    pub id: Uuid,
    pub name: String,
    pub group: Option<String>,
    pub color_tag: Option<String>,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub username: String,
    pub auth: AuthConfig,
    #[serde(default = "default_keepalive_secs")]
    pub keepalive_secs: u64,
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_connected_at: Option<DateTime<Utc>>,
    pub import_warning: Option<String>,
}

impl SessionProfile {
    pub fn new(
        name: impl Into<String>,
        host: impl Into<String>,
        username: impl Into<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            group: None,
            color_tag: None,
            host: host.into(),
            port: default_port(),
            username: username.into(),
            auth: AuthConfig::Prompt,
            keepalive_secs: default_keepalive_secs(),
            notes: None,
            created_at: now,
            updated_at: now,
            last_connected_at: None,
            import_warning: None,
        }
    }
}

fn default_port() -> u16 {
    22
}

fn default_keepalive_secs() -> u64 {
    30
}

/// The configuration stores system credential identifiers for saved secrets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthConfig {
    Password {
        credential_id: String,
    },
    PrivateKey {
        key_path: PathBuf,
        passphrase_credential_id: Option<String>,
    },
    KeyboardInteractive,
    #[default]
    Prompt,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeChoice {
    #[default]
    ObsidianSlate,
    PorcelainMist,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub theme: ThemeChoice,
    pub terminal_font_family: String,
    pub terminal_font_size: f32,
    pub terminal_line_height: f32,
    pub terminal_ligatures: bool,
    pub default_download_dir: Option<PathBuf>,
    pub always_use_download_dir: bool,
    pub sidebar_visible: bool,
    pub sidebar_width: f32,
    #[serde(default)]
    pub default_agent_profile_id: Option<Uuid>,
    #[serde(default = "default_agent_drawer_width")]
    pub agent_drawer_width: f32,
    #[serde(default)]
    pub agent_default_isolation_mode: AgentIsolationMode,
    #[serde(default = "default_agent_auto_approve_remote_reads")]
    pub agent_auto_approve_remote_reads: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::default(),
            terminal_font_family: "JetBrains Mono".into(),
            terminal_font_size: 13.5,
            terminal_line_height: 1.38,
            terminal_ligatures: false,
            default_download_dir: None,
            always_use_download_dir: false,
            sidebar_visible: true,
            sidebar_width: 248.0,
            default_agent_profile_id: None,
            agent_drawer_width: default_agent_drawer_width(),
            agent_default_isolation_mode: AgentIsolationMode::default(),
            agent_auto_approve_remote_reads: default_agent_auto_approve_remote_reads(),
        }
    }
}

impl AppSettings {
    pub fn resolve_default_agent_profile<'a>(
        &self,
        profiles: &'a [AgentProfile],
    ) -> Option<&'a AgentProfile> {
        self.default_agent_profile_id
            .and_then(|id| profiles.iter().find(|profile| profile.id == id))
            .or_else(|| profiles.first())
    }

    pub fn clamped_agent_drawer_width(&self) -> f32 {
        if self.agent_drawer_width.is_nan() {
            return default_agent_drawer_width();
        }
        self.agent_drawer_width.clamp(280.0, 560.0)
    }
}

fn default_agent_drawer_width() -> f32 {
    360.0
}

fn default_agent_auto_approve_remote_reads() -> bool {
    true
}

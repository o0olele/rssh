//! Session and agent configuration, OpenSSH imports, and credential storage.

mod agent;
mod credentials;
pub mod diagnostics;
mod model;
mod openssh;
mod quick_connect;
mod store;

pub use agent::{AgentAdapterKind, AgentIsolationMode, AgentProfile, default_agent_profiles};
pub use credentials::{
    CredentialError, CredentialStore, KeyringCredentialStore, MemoryCredentialStore,
};
pub use model::{AppSettings, AuthConfig, SessionProfile, ThemeChoice};
pub use openssh::{ImportDiagnostic, ImportReport, OpenSshImporter};
pub use quick_connect::{QuickConnectTarget, parse_quick_connect};
pub use store::{ConfigStore, DEFAULT_RECENT_SESSIONS_LIMIT, diagnostic_log_directory};

use std::{io, path::PathBuf};

use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("the system configuration directory is unavailable")]
    NoConfigDirectory,
    #[error("the home directory is unavailable")]
    NoHomeDirectory,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("could not read {path}: {source}")]
    Decode {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("could not encode configuration: {0}")]
    Encode(#[from] toml::ser::Error),
    #[error("session {0} already exists")]
    SessionAlreadyExists(Uuid),
    #[error("session {0} was not found")]
    SessionNotFound(Uuid),
    #[error(
        "agent profile {profile_id} stores environment variable {name} as both plain text and a credential reference"
    )]
    AgentEnvConflict { profile_id: Uuid, name: String },
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error("invalid Quick Connect target: {0}")]
    InvalidQuickConnect(&'static str),
    #[error("could not import OpenSSH configuration at {path}: {message}")]
    OpenSshImport { path: PathBuf, message: String },
}

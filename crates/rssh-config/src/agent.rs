use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{CredentialError, CredentialStore};

const DEEPSEEK_HARNESS_PRESET_ID: Uuid = Uuid::from_u128(0xd0b62ebe_1647_4ee1_b06c_c2db9222073e);
const CODEX_ACP_PRESET_ID: Uuid = Uuid::from_u128(0x6221d81b_5ab6_429d_844f_232da912f251);
const CLAUDE_AGENT_ACP_PRESET_ID: Uuid = Uuid::from_u128(0x90d5fcfe_d0f3_489f_89f6_b36255bc25d9);
pub(crate) const AGENT_ENV_CREDENTIAL_PREFIX: &str = "agent-env:";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentAdapterKind {
    DeepSeekHarness,
    CodexAcp,
    ClaudeAgentAcp,
    Custom,
}

impl AgentAdapterKind {
    fn defaults_to_disabled_builtin_local_tools(self) -> bool {
        self == Self::ClaudeAgentAcp
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentIsolationMode {
    #[default]
    StrictRemote,
    Hybrid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "AgentProfileFile")]
pub struct AgentProfile {
    pub id: Uuid,
    pub name: String,
    pub adapter_kind: AgentAdapterKind,
    pub command: String,
    pub args: Vec<String>,
    /// Preferred ACP model. An omitted or empty value uses the adapter's default.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Non-sensitive environment variables to pass to the adapter.
    pub env: BTreeMap<String, String>,
    /// Environment variable names mapped to credential-store IDs.
    pub secret_env_refs: BTreeMap<String, String>,
    pub disable_builtin_local_tools: bool,
    pub builtin_preset: bool,
}

impl AgentProfile {
    pub fn new(
        name: impl Into<String>,
        adapter_kind: AgentAdapterKind,
        command: impl Into<String>,
    ) -> Self {
        Self::with_id(Uuid::new_v4(), name.into(), adapter_kind, command.into())
    }

    fn with_id(id: Uuid, name: String, adapter_kind: AgentAdapterKind, command: String) -> Self {
        Self {
            id,
            name,
            adapter_kind,
            command,
            args: Vec::new(),
            default_model: None,
            env: BTreeMap::new(),
            secret_env_refs: BTreeMap::new(),
            disable_builtin_local_tools: adapter_kind.defaults_to_disabled_builtin_local_tools(),
            builtin_preset: false,
        }
    }

    /// Stores the value under a fresh ID and records its reference in the profile.
    /// The returned previous ID can be cleaned up after saving the updated profile.
    pub fn set_secret_env(
        &mut self,
        credentials: &dyn CredentialStore,
        name: &str,
        secret: &str,
    ) -> Result<Option<String>, CredentialError> {
        let id = format!(
            "{AGENT_ENV_CREDENTIAL_PREFIX}{}:{}",
            self.id,
            Uuid::new_v4()
        );
        credentials.set_secret(&id, secret)?;
        self.env.retain(|key, _| !same_env_name(key, name));
        let previous = self
            .secret_env_refs
            .keys()
            .find(|key| same_env_name(key, name))
            .cloned()
            .and_then(|key| self.secret_env_refs.remove(&key));
        self.secret_env_refs.insert(name.into(), id);
        Ok(previous)
    }

    pub fn get_secret_env(
        &self,
        credentials: &dyn CredentialStore,
        name: &str,
    ) -> Result<Option<String>, CredentialError> {
        match self
            .secret_env_refs
            .iter()
            .find(|(key, _)| same_env_name(key, name))
        {
            Some((_, id)) => credentials.get_secret(id),
            None => Ok(None),
        }
    }
}

// The omitted tools setting defaults according to the selected adapter.
#[derive(Deserialize)]
struct AgentProfileFile {
    id: Uuid,
    name: String,
    adapter_kind: AgentAdapterKind,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    secret_env_refs: BTreeMap<String, String>,
    disable_builtin_local_tools: Option<bool>,
    #[serde(default)]
    builtin_preset: bool,
}

impl From<AgentProfileFile> for AgentProfile {
    fn from(file: AgentProfileFile) -> Self {
        Self {
            id: file.id,
            name: file.name,
            adapter_kind: file.adapter_kind,
            command: file.command,
            args: file.args,
            default_model: file.default_model,
            env: file.env,
            secret_env_refs: file.secret_env_refs,
            disable_builtin_local_tools: file
                .disable_builtin_local_tools
                .unwrap_or_else(|| file.adapter_kind.defaults_to_disabled_builtin_local_tools()),
            builtin_preset: file.builtin_preset,
        }
    }
}

pub fn default_agent_profiles() -> Vec<AgentProfile> {
    use AgentAdapterKind::{ClaudeAgentAcp, CodexAcp, DeepSeekHarness};

    [
        (
            DEEPSEEK_HARNESS_PRESET_ID,
            "DeepSeek Harness (ACP)",
            DeepSeekHarness,
            "dsh",
            ["--profile", "acp"],
        ),
        (
            CODEX_ACP_PRESET_ID,
            "Codex (ACP Adapter)",
            CodexAcp,
            "npx",
            ["-y", "@agentclientprotocol/codex-acp"],
        ),
        (
            CLAUDE_AGENT_ACP_PRESET_ID,
            "Claude Code (ACP Adapter)",
            ClaudeAgentAcp,
            "npx",
            ["-y", "@agentclientprotocol/claude-agent-acp"],
        ),
    ]
    .into_iter()
    .map(|(id, name, adapter_kind, command, args)| {
        let mut profile = AgentProfile::with_id(id, name.into(), adapter_kind, command.into());
        profile.args = args.into_iter().map(str::to_owned).collect();
        profile.builtin_preset = true;
        profile
    })
    .collect()
}

pub(crate) fn same_env_name(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

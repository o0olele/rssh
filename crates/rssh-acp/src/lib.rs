//! Local ACP agent sessions bound to an authenticated RSSH connection.

mod bridge;
mod dsh;
mod mcp;
mod policy;
mod process;
mod session;
mod tool_details;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

pub use agent_client_protocol_schema::v1::{ContentBlock, StopReason, ToolCallStatus};
use rssh_config::{AgentIsolationMode, AgentProfile};
use rssh_ssh::SshTransport;
use serde::{Deserialize, Serialize};
pub use session::{AcpSessionHandle, probe_agent_handshake};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TargetBinding {
    pub pane_id: u64,
    pub generation: u64,
    pub ssh_session_id: String,
    pub host_label: String,
    pub host: String,
    pub port: u16,
    pub username: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionBinding {
    pub target: TargetBinding,
    pub agent_session_id: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TerminalSnapshotScope {
    Visible,
    Recent,
    Selection,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TerminalSnapshotResult {
    pub text: String,
    pub summary: Option<String>,
    pub truncated: bool,
}

/// Access to the pane captured by `AcpSessionConfig`. Methods must return
/// promptly. The caller must validate the pane's generation when applying any
/// staged command on its UI thread.
pub trait TerminalBridge: Send + Sync {
    fn snapshot(
        &self,
        scope: TerminalSnapshotScope,
        max_lines: usize,
    ) -> Result<TerminalSnapshotResult, String>;

    fn stage_command(
        &self,
        command: String,
        reason: Option<String>,
        binding: &SessionBinding,
    ) -> Result<(), String>;
}

pub struct AcpSessionConfig {
    pub profile: AgentProfile,
    pub secret_env: BTreeMap<String, String>,
    pub isolation_mode: AgentIsolationMode,
    pub hybrid_local_cwd: Option<PathBuf>,
    pub auto_approve_remote_reads: bool,
    pub target: TargetBinding,
    pub transport: SshTransport,
    pub terminal_bridge: Arc<dyn TerminalBridge>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentHandshakeReport {
    pub protocol_version: u16,
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    pub supports_http_mcp: bool,
    pub supports_sse_mcp: bool,
    pub stderr_tail: String,
}

/// One model advertised by the adapter for this session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOption {
    pub value: String,
    pub label: String,
    pub group: Option<String>,
    pub description: Option<String>,
}

/// The model selection option and adapter-confirmed value for this session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionModelCatalog {
    pub config_id: String,
    pub current_value: String,
    pub options: Vec<ModelOption>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpSessionState {
    Starting,
    Ready,
    Running,
    Cancelling,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalScope {
    Local,
    Remote { host_label: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    AllowOnce,
    AllowForSession,
    Deny,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub request_id: u64,
    pub binding: SessionBinding,
    pub scope: ApprovalScope,
    pub tool_name: String,
    pub description: String,
}

#[derive(Clone, Debug)]
pub enum AcpUiEvent {
    StateChanged(AcpSessionState),
    /// An empty current value and option list indicate that the agent removed the selector.
    ModelsUpdated(SessionModelCatalog),
    AgentMessageChunk(String),
    AgentThoughtChunk(String),
    TurnFinished {
        stop_reason: StopReason,
    },
    ToolCallUpdated {
        tool_call_id: String,
        title: Option<String>,
        status: Option<ToolCallStatus>,
    },
    ApprovalRequested(ApprovalRequest),
    ApprovalResolved {
        request_id: u64,
        decision: ApprovalDecision,
    },
    LocalToolBlocked {
        tool_name: String,
        reason: String,
    },
    StageCommandReady {
        command: String,
        reason: Option<String>,
        binding: SessionBinding,
    },
    DiagnosticStderr(String),
    Error(String),
}

#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    #[error("Could not start the local agent: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("ACP v1 is required; the agent returned protocol version {received}")]
    ProtocolVersion { received: String },
    #[error("Incompatible ACP agent capabilities: {0}")]
    Capabilities(String),
    #[error("{0} timed out")]
    Timeout(&'static str),
    #[error("ACP protocol error: {0}")]
    Protocol(String),
    #[error("Could not prepare the agent session directory: {0}")]
    Directory(#[source] std::io::Error),
    #[error("Hybrid mode requires an explicitly selected absolute local directory")]
    HybridDirectoryRequired,
    #[error("The ACP session or prompt is no longer active")]
    Inactive,
    #[error("SSH transport closed")]
    TransportClosed,
    #[error("The ACP session is busy or not ready")]
    NotReady,
    #[error("This approval request has expired")]
    ExpiredApproval,
    #[error("Permission denied")]
    PermissionDenied,
    #[error("Invalid tool arguments: {0}")]
    InvalidArguments(String),
    #[error("Unknown or released ACP terminal handle")]
    UnknownTerminal,
    #[error("The ACP session has too many active terminals or pending approvals")]
    ResourceLimit,
    #[error("{0}")]
    Ssh(#[from] rssh_ssh::SshError),
    #[error("Terminal bridge error: {0}")]
    Terminal(String),
    #[error("Could not start the local MCP endpoint: {0}")]
    Mcp(#[source] std::io::Error),
}

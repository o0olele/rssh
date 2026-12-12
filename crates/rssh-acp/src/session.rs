use std::collections::BTreeMap;
use std::future::ready;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as acp;
use agent_client_protocol::{
    Agent, Builder, ByteStreams, Client, ConnectionTo, PreparedRequest, UntypedMessage,
};
use parking_lot::Mutex;
use rssh_config::diagnostics::AgentDiagnosticSource;
use rssh_config::{AgentAdapterKind, AgentIsolationMode, AgentProfile};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};
use tokio_util::sync::CancellationToken;
use tracing::instrument::WithSubscriber as _;

use crate::bridge::{Bridge, RunDiagnostics, TRANSPORT_REPLY_GRACE};
use crate::mcp::McpEndpoint;
use crate::policy::{Policy, Turn};
use crate::process::AgentProcess;
use crate::tool_details::ToolDetails;
use crate::{
    AcpError, AcpSessionConfig, AcpSessionState, AcpUiEvent, AgentHandshakeReport,
    ApprovalDecision, ContentBlock, ModelOption, SessionBinding, SessionModelCatalog, StopReason,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

struct Prompt {
    turn: Turn,
    text: String,
    context: Vec<ContentBlock>,
}

enum SessionCommand {
    Prompt(Prompt),
    SetModel { config_id: String, value: String },
}

/// Owned control handle for one ACP session. Dropping it invalidates the
/// binding and starts cleanup. Construct it inside the application's Tokio runtime.
pub struct AcpSessionHandle {
    bridge: Arc<Bridge>,
    commands: async_channel::Sender<SessionCommand>,
    closed: CancellationToken,
}

impl AcpSessionHandle {
    pub fn start(config: AcpSessionConfig) -> (Self, async_channel::Receiver<AcpUiEvent>) {
        Self::start_inner(config, None)
    }

    /// Start a session whose diagnostic events are correlated with an application agent run.
    pub fn start_with_diagnostics(
        config: AcpSessionConfig,
        agent_run_id: u64,
    ) -> (Self, async_channel::Receiver<AcpUiEvent>) {
        let diagnostics = RunDiagnostics {
            transport_id: config.transport.id().get(),
            pane_generation: config.target.generation,
            agent_run_id,
        };
        Self::start_inner(config, Some(diagnostics))
    }

    fn start_inner(
        config: AcpSessionConfig,
        diagnostics: Option<RunDiagnostics>,
    ) -> (Self, async_channel::Receiver<AcpUiEvent>) {
        let (events, receive) = async_channel::bounded(1024);
        let (commands, incoming) = async_channel::bounded(1);
        let closing = CancellationToken::new();
        let policy = Policy::new(
            config.target,
            config.isolation_mode,
            config.auto_approve_remote_reads,
            events,
        );
        let bridge = Arc::new(Bridge::new(
            policy,
            config.transport,
            config.terminal_bridge,
            diagnostics,
        ));
        let handle = Self {
            bridge: bridge.clone(),
            commands,
            closed: closing.clone(),
        };
        bridge
            .policy
            .emit(AcpUiEvent::StateChanged(AcpSessionState::Starting));
        tokio::spawn(async move {
            let _closed = closing.drop_guard();
            let result = run_session(
                &config.profile,
                &config.secret_env,
                config.isolation_mode,
                config.hybrid_local_cwd,
                bridge.clone(),
                incoming,
            )
            .await;
            bridge.invalidate();
            if let Err(error) = result {
                bridge
                    .policy
                    .emit(AcpUiEvent::Error(bridge.policy.redact(&error.to_string())));
            }
            bridge.policy.finish_events();
        });
        (handle, receive)
    }

    pub fn binding(&self) -> Option<SessionBinding> {
        self.bridge.policy.binding()
    }

    pub fn send_prompt(
        &self,
        text: impl Into<String>,
        context_blocks: Vec<ContentBlock>,
    ) -> Result<(), AcpError> {
        let text = text.into();
        let turn = self.bridge.policy.start_turn()?;
        self.commands
            .try_send(SessionCommand::Prompt(Prompt {
                turn,
                text,
                context: context_blocks,
            }))
            .map_err(|_| AcpError::Inactive)
    }

    /// Queue a model value from the current catalog while the session is idle.
    /// The agent's confirmed catalog or error is delivered as a UI event.
    pub fn set_model(&self, model_value: impl Into<String>) -> Result<(), AcpError> {
        self.bridge
            .policy
            .queue_model_change(model_value.into(), |config_id, value| {
                self.commands
                    .try_send(SessionCommand::SetModel { config_id, value })
                    .map_err(|_| AcpError::Inactive)
            })
    }

    pub fn cancel_turn(&self) -> Result<(), AcpError> {
        self.bridge.cancel_turn()
    }

    pub fn respond_approval(
        &self,
        request_id: u64,
        decision: ApprovalDecision,
    ) -> Result<(), AcpError> {
        self.bridge.policy.respond(request_id, decision)
    }

    /// Revoke this binding immediately when the pane closes, disconnects, or
    /// reconnects. To await subprocess and sandbox cleanup, use `wait_closed`.
    pub fn invalidate_and_close(&self) {
        self.bridge.invalidate();
        self.commands.close();
    }

    pub async fn wait_closed(&self) {
        self.closed.cancelled().await;
    }
}

impl Drop for AcpSessionHandle {
    fn drop(&mut self) {
        self.invalidate_and_close();
    }
}

/// Initializes a local ACP adapter without opening an SSH or ACP session.
pub async fn probe_agent_handshake(
    profile: &AgentProfile,
    secret_env: BTreeMap<String, String>,
    handshake_timeout: Duration,
) -> Result<AgentHandshakeReport, AcpError> {
    let mut process = AgentProcess::spawn(profile, &secret_env, None).map_err(AcpError::Spawn)?;
    let redactor = process.redactor();
    let (stdin, stdout) = process.take_stdio();
    let request = Builder::new(Client)
        .connect_with(
            ByteStreams::new(stdin.compat_write(), stdout.compat()),
            async |cx| Ok(initialize(&cx).await),
        )
        .with_subscriber(tracing::subscriber::NoSubscriber::default());
    let result = timeout(handshake_timeout, request).await;
    process.shutdown().await;
    let stderr_tail = process.stderr_tail();
    let redact_error = |error| match error {
        AcpError::Protocol(message) => AcpError::Protocol(redactor.redact(&message)),
        AcpError::Capabilities(message) => AcpError::Capabilities(redactor.redact(&message)),
        AcpError::ProtocolVersion { received } => AcpError::ProtocolVersion {
            received: redactor.redact(&received),
        },
        error => error,
    };
    let result = result
        .map_err(|_| AcpError::Timeout("ACP handshake"))?
        .map_err(|error| redact_error(protocol_error(error)))?;
    let mut report = result.map_err(|error| match redact_error(error) {
        AcpError::Protocol(message) if !stderr_tail.is_empty() => {
            AcpError::Protocol(format!("{message}\nAgent stderr:\n{stderr_tail}"))
        }
        error => error,
    })?;
    report.stderr_tail = stderr_tail;
    report.agent_name = report.agent_name.map(|name| redactor.redact(&name));
    report.agent_version = report
        .agent_version
        .map(|version| redactor.redact(&version));
    Ok(report)
}

async fn initialize(cx: &ConnectionTo<Agent>) -> Result<AgentHandshakeReport, AcpError> {
    let capabilities = acp::ClientCapabilities::new()
        .fs(acp::FileSystemCapabilities::new()
            .read_text_file(true)
            .write_text_file(true))
        .terminal(true);
    let request = acp::InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(capabilities)
        .client_info(acp::Implementation::new("rssh", env!("CARGO_PKG_VERSION")));
    // Decode the version first so legacy string values and unsupported numeric
    // versions produce a version error instead of a generic JSON decode error.
    let message = UntypedMessage::new("initialize", request).map_err(protocol_error)?;
    let response = cx
        .send_request(message)
        .block_task()
        .await
        .map_err(protocol_error)?;
    let version = response.get("protocolVersion");
    if version.and_then(Value::as_u64) != Some(1) {
        let received = version
            .map(Value::to_string)
            .unwrap_or_else(|| "(missing)".into());
        return Err(AcpError::ProtocolVersion { received });
    }
    let (supports_http_mcp, supports_sse_mcp) = mcp_capabilities(&response)?;
    let response: acp::InitializeResponse = serde_json::from_value(response)
        .map_err(|error| AcpError::Capabilities(error.to_string()))?;
    Ok(AgentHandshakeReport {
        protocol_version: 1,
        agent_name: response.agent_info.as_ref().map(|info| info.name.clone()),
        agent_version: response.agent_info.map(|info| info.version),
        supports_http_mcp,
        supports_sse_mcp,
        stderr_tail: String::new(),
    })
}

fn mcp_capabilities(response: &Value) -> Result<(bool, bool), AcpError> {
    let Some(agent) = response.get("agentCapabilities") else {
        return Ok((false, false));
    };
    if !agent.is_object() {
        return Err(AcpError::Capabilities(
            "agentCapabilities must be an object".into(),
        ));
    }
    let Some(mcp) = agent.get("mcpCapabilities") else {
        return Ok((false, false));
    };
    if !mcp.is_object() {
        return Err(AcpError::Capabilities(
            "mcpCapabilities must be an object".into(),
        ));
    }
    let flag = |name: &str| match mcp.get(name) {
        None => Ok(false),
        Some(flag) => flag.as_bool().ok_or_else(|| {
            AcpError::Capabilities(format!("mcpCapabilities.{name} must be a boolean"))
        }),
    };
    Ok((flag("http")?, flag("sse")?))
}

async fn run_session(
    profile: &AgentProfile,
    secret_env: &BTreeMap<String, String>,
    mode: AgentIsolationMode,
    hybrid_cwd: Option<PathBuf>,
    bridge: Arc<Bridge>,
    commands: async_channel::Receiver<SessionCommand>,
) -> Result<(), AcpError> {
    let directory = SessionDirectory::new(mode, hybrid_cwd)?;
    if !bridge.is_active() {
        return Ok(());
    }
    let mut process = AgentProcess::spawn(profile, secret_env, Some(directory.path()))
        .map_err(AcpError::Spawn)?;
    bridge.policy.set_launch_secrets(process.redactor());
    let (stdin, stdout) = process.take_stdio();
    let mut stderr_updates = process.stderr_updates();
    let request_bridge = bridge.clone();
    let update_bridge = bridge.clone();
    let disable_local_tools = mode == AgentIsolationMode::StrictRemote
        && profile.adapter_kind == AgentAdapterKind::ClaudeAgentAcp
        && profile.disable_builtin_local_tools;
    let connection = Builder::new(Client)
        .on_receive_request(
            async move |message: UntypedMessage, reply, cx| {
                dispatch_request(request_bridge.clone(), message, reply, cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |update: acp::SessionNotification, _| {
                emit_update(&update_bridge, update);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            ByteStreams::new(stdin.compat_write(), stdout.compat()),
            async |cx| {
                Ok(drive_session(
                    cx,
                    &bridge,
                    directory.path(),
                    mode,
                    disable_local_tools,
                    profile.default_model.as_deref(),
                    commands,
                )
                .await)
            },
        )
        .with_subscriber(tracing::subscriber::NoSubscriber::default());
    let mut last_stderr = String::new();
    let result = {
        let transport_closed = bridge.wait_transport_close();
        tokio::pin!(connection, transport_closed);
        loop {
            tokio::select! {
                biased;
                _ = bridge.policy.shutdown.cancelled() => {
                    if bridge.policy.transport_closed() {
                        let _ = timeout(TRANSPORT_REPLY_GRACE, &mut connection).await;
                    }
                    break Ok(());
                }
                _ = &mut transport_closed => {}
                result = &mut connection => break result.map_err(protocol_error).and_then(|result| result),
                exit = process.wait() => break Err(AcpError::Protocol(match exit {
                    Ok(status) => format!("Agent process exited ({status})"),
                    Err(error) => error.to_string(),
                })),
                Ok(()) = stderr_updates.changed() => emit_stderr(&process, &bridge, &mut last_stderr),
            }
        }
    };
    bridge.invalidate();
    process.shutdown().await;
    emit_stderr(&process, &bridge, &mut last_stderr);
    result
}

fn emit_stderr(process: &AgentProcess, bridge: &Bridge, previous: &mut String) {
    let tail = bridge.policy.redact_stderr(&process.stderr_tail());
    if !tail.is_empty() && tail != *previous {
        bridge
            .policy
            .emit(AcpUiEvent::DiagnosticStderr(tail.clone()));
        *previous = tail;
    }
}

async fn drive_session(
    cx: ConnectionTo<Agent>,
    bridge: &Arc<Bridge>,
    cwd: &Path,
    mode: AgentIsolationMode,
    disable_local_tools: bool,
    default_model: Option<&str>,
    commands: async_channel::Receiver<SessionCommand>,
) -> Result<(), AcpError> {
    let report = timeout(REQUEST_TIMEOUT, initialize(&cx))
        .await
        .map_err(|_| AcpError::Timeout("ACP handshake"))??;
    let endpoint = if report.supports_http_mcp {
        Some(
            McpEndpoint::start(bridge.clone())
                .await
                .map_err(AcpError::Mcp)?,
        )
    } else {
        None
    };
    if let Some(endpoint) = &endpoint {
        bridge.policy.set_token(endpoint.token());
    }
    let mut request = acp::NewSessionRequest::new(cwd)
        .mcp_servers(endpoint.iter().map(McpEndpoint::server).collect());
    if disable_local_tools {
        request = request.meta(
            [("claudeCode".into(), json!({"options": {"tools": []}}))]
                .into_iter()
                .collect::<acp::Meta>(),
        );
    }
    let startup_bridge = bridge.clone();
    let session_id = ordered_reply(
        cx.prepare_request(request),
        "ACP session setup",
        move |reply| {
            let created = reply?;
            let session_id = created.session_id;
            if session_id.0.is_empty() {
                return Err(AcpError::Protocol(
                    "Agent returned an empty session ID".into(),
                ));
            }
            startup_bridge.policy.bind(session_id.to_string())?;
            startup_bridge.policy.update_models(
                &session_id.0,
                model_catalog(created.config_options.unwrap_or_default()),
            );
            Ok(session_id)
        },
    )
    .await?;
    if let Some(preferred) = default_model
        && let Some(catalog) = bridge.policy.models()
        && let Some(model_value) = preferred_value(&catalog, preferred)
        && model_value != catalog.current_value
    {
        change_model(&cx, bridge, &session_id, &catalog.config_id, model_value).await;
    }
    let mut initial_context = Some(remote_context(
        &bridge.policy.binding().ok_or(AcpError::Inactive)?,
        mode,
    ));
    bridge.policy.mark_ready()?;
    loop {
        let command = tokio::select! {
            _ = cx.incoming_closed() => return Err(AcpError::Protocol("Agent closed its ACP connection".into())),
            command = commands.recv() => match command { Ok(command) => command, Err(_) => return Ok(()) },
        };
        let mut prompt = match command {
            SessionCommand::Prompt(prompt) => prompt,
            SessionCommand::SetModel { config_id, value } => {
                change_model(&cx, bridge, &session_id, &config_id, &value).await;
                continue;
            }
        };
        if prompt.turn.cancellation.is_cancelled() {
            bridge
                .policy
                .finish_turn(&prompt.turn, StopReason::Cancelled);
            continue;
        }
        if let Some(context) = initial_context.take() {
            prompt.context.insert(0, ContentBlock::from(context));
        }
        prompt.context.push(ContentBlock::from(prompt.text));
        let request = acp::PromptRequest::new(session_id.clone(), prompt.context);
        let response = cx.send_request(request).block_task();
        tokio::pin!(response);
        let response = tokio::select! {
            biased;
            _ = prompt.turn.cancellation.cancelled() => {
                if !bridge.policy.closed_transport_for(&prompt.turn) {
                    cx.send_notification(acp::CancelNotification::new(session_id.clone())).map_err(protocol_error)?;
                }
                timeout(CANCEL_TIMEOUT, &mut response).await.map_err(|_| AcpError::Timeout("ACP cancellation"))?
            }
            response = &mut response => response,
        }.map_err(protocol_error)?;
        bridge
            .policy
            .finish_turn(&prompt.turn, response.stop_reason);
    }
}

async fn change_model(
    cx: &ConnectionTo<Agent>,
    bridge: &Arc<Bridge>,
    session_id: &acp::SessionId,
    config_id: &str,
    value: &str,
) {
    let request = acp::SetSessionConfigOptionRequest::new(
        session_id.clone(),
        acp::SessionConfigId::new(config_id),
        value,
    );
    let reply_bridge = bridge.clone();
    let reply_session = session_id.clone();
    let result = ordered_reply(
        cx.prepare_request(request),
        "ACP model change",
        move |reply| {
            let catalog = reply.and_then(|reply| {
                model_catalog(reply.config_options).ok_or_else(|| {
                    AcpError::Protocol("Agent response omitted the model selector".into())
                })
            });
            reply_bridge
                .policy
                .finish_model_change(&reply_session.0, catalog);
            Ok(())
        },
    )
    .await;
    if let Err(error) = result {
        bridge.policy.finish_model_change(&session_id.0, Err(error));
    }
}

// ACP can send a config notification right after a reply. Commit reply state
// inside the ordered callback before the SDK dispatches the next message.
async fn ordered_reply<T: Send + 'static, R: Send + 'static>(
    request: PreparedRequest<T>,
    operation: &'static str,
    apply: impl FnOnce(Result<T, AcpError>) -> Result<R, AcpError> + Send + 'static,
) -> Result<R, AcpError> {
    let (send, mut receive) = oneshot::channel();
    let pending = Arc::new(Mutex::new(Some(send)));
    let callback = pending.clone();
    let cancellation = request.cancellation_handle();
    request
        .on_receiving_result(move |reply| {
            let mut pending = callback.lock();
            if let Some(send) = pending.take() {
                let _ = send.send(apply(reply.map_err(protocol_error)));
            }
            ready(Ok(()))
        })
        .map_err(protocol_error)?;
    let reply = match timeout(REQUEST_TIMEOUT, &mut receive).await {
        Ok(reply) => reply,
        Err(_) => {
            if pending.lock().take().is_some() {
                let _ = cancellation.cancel();
                return Err(AcpError::Timeout(operation));
            }
            // The callback committed its reply while the timeout was firing.
            receive.await
        }
    };
    reply.map_err(|_| AcpError::Protocol("Agent closed its ACP connection".into()))?
}

fn model_catalog(config_options: Vec<acp::SessionConfigOption>) -> Option<SessionModelCatalog> {
    let (config_id, select) =
        config_options
            .into_iter()
            .find_map(|option| match (option.category, option.kind) {
                (
                    Some(acp::SessionConfigOptionCategory::Model),
                    acp::SessionConfigKind::Select(select),
                ) => Some((option.id, select)),
                _ => None,
            })?;
    let make_option = |option: acp::SessionConfigSelectOption, group| ModelOption {
        value: option.value.to_string(),
        label: option.name,
        group,
        description: option.description,
    };
    let options = match select.options {
        acp::SessionConfigSelectOptions::Ungrouped(options) => options
            .into_iter()
            .map(|option| make_option(option, None))
            .collect(),
        acp::SessionConfigSelectOptions::Grouped(groups) => groups
            .into_iter()
            .flat_map(|group| {
                group
                    .options
                    .into_iter()
                    .map(move |option| make_option(option, Some(group.name.clone())))
            })
            .collect(),
        _ => return None,
    };
    Some(SessionModelCatalog {
        config_id: config_id.to_string(),
        current_value: select.current_value.to_string(),
        options,
    })
}

fn preferred_value<'a>(catalog: &'a SessionModelCatalog, preferred: &str) -> Option<&'a str> {
    fn route(value: &str) -> Option<[String; 2]> {
        if value.starts_with('[') {
            serde_json::from_str(value).ok()
        } else {
            value
                .split_once('/')
                .map(|(provider, model)| [provider.into(), model.into()])
        }
    }

    fn unique<'a>(mut options: impl Iterator<Item = &'a ModelOption>) -> Option<&'a str> {
        let option = options.next()?;
        options.next().is_none().then_some(&option.value)
    }

    let preferred = preferred.trim();
    if preferred.is_empty() {
        return None;
    }
    let options = &catalog.options;
    if let Some(exact) = options.iter().find(|option| option.value == preferred) {
        return Some(&exact.value);
    }
    if let Some(route_match) = route(preferred).and_then(|preferred_route| {
        unique(
            options
                .iter()
                .filter(|option| route(&option.value).as_ref() == Some(&preferred_route)),
        )
    }) {
        return Some(route_match);
    }
    unique(options.iter().filter(|option| {
        option.label == preferred
            || route(&option.value).is_some_and(|[_, model]| model == preferred)
    }))
}

#[cfg(test)]
mod model_tests {
    use super::*;

    #[test]
    fn prefers_exact_values_then_routes_and_unique_aliases() {
        const API_REASONER: &str = r#"["api","reasoner"]"#;
        const ACCOUNT_REASONER: &str = r#"["account","reasoner"]"#;
        let catalog = SessionModelCatalog {
            config_id: "model".into(),
            current_value: API_REASONER.into(),
            options: [
                (API_REASONER, "API Reasoner"),
                (ACCOUNT_REASONER, "Account Reasoner"),
                ("fast", "Fast"),
                ("trusted/vision", "Vision"),
                ("ignored/llm", "fast"),
            ]
            .into_iter()
            .map(|(value, label)| ModelOption {
                value: value.into(),
                label: label.into(),
                group: None,
                description: None,
            })
            .collect(),
        };
        for (preferred, expected) in [
            ("fast", Some("fast")),
            ("api/reasoner", Some(API_REASONER)),
            (r#"["account", "reasoner"]"#, Some(ACCOUNT_REASONER)),
            ("Account Reasoner", Some(ACCOUNT_REASONER)),
            ("vision", Some("trusted/vision")),
            ("reasoner", None),
            ("unknown/reasoner", None),
            ("missing", None),
            ("  ", None),
        ] {
            assert_eq!(
                preferred_value(&catalog, preferred),
                expected,
                "{preferred}"
            );
        }
    }
}

fn remote_context(binding: &SessionBinding, mode: AgentIsolationMode) -> String {
    let target = &binding.target;
    let metadata = json!({ "host": target.host, "port": target.port, "username": target.username });
    let boundaries = match mode {
        AgentIsolationMode::StrictRemote => {
            "StrictRemote: use the bound remote tools for files and commands. Do not use local tools. The local working directory is an empty session sandbox."
        }
        AgentIsolationMode::Hybrid => {
            "Hybrid: native ACP filesystem and terminal methods and rssh tools still target the bound SSH host. Local built-in tools require separate permission."
        }
    };
    format!(
        "RSSH remote target (JSON): {metadata}\n{boundaries}\nRemote execution, writing and terminal staging require approval. Staging creates a preview for the user to send manually.\n\
         Separate SSH commands may not inherit the interactive terminal's gateway selection. \
         On failure, check both stdout and stderr and report the server error and any routing hint."
    )
}

fn dispatch_request(
    bridge: Arc<Bridge>,
    message: UntypedMessage,
    reply: agent_client_protocol::Responder,
    cx: ConnectionTo<Agent>,
) -> agent_client_protocol::Result<()> {
    let permission = message.method == "session/request_permission";
    let session_id = message.params.get("sessionId").and_then(Value::as_str);
    let turn = session_id
        .ok_or(AcpError::Inactive)
        .and_then(|id| bridge.policy.turn(Some(id)));
    let turn = match turn {
        Ok(turn) => turn,
        Err(_) if permission => return reply.respond(cancelled_permission()),
        Err(error) => return reply.respond_with_error(error.into()),
    };
    cx.spawn(async move {
        let result = if permission {
            match serde_json::from_value(message.params) {
                Ok(request) => serde_json::to_value(bridge.native_permission(&turn, request).await)
                    .map_err(Into::into),
                Err(_) => Err(agent_client_protocol::Error::invalid_params()),
            }
        } else {
            bridge
                .native_call(&turn, &message.method, message.params)
                .await
        };
        let mut reply = Some(reply);
        if bridge
            .policy
            .with_turn(&turn, || {
                if let Some(reply) = reply.take() {
                    let _ = reply.respond_with_result(result);
                }
                Ok(())
            })
            .is_err()
            && let Some(reply) = reply
        {
            if permission {
                let _ = reply.respond(cancelled_permission());
            } else if bridge.policy.closed_transport_for(&turn) {
                bridge.record_transport_closed(AgentDiagnosticSource::NativeAcp);
                let _ = reply.respond_with_error(AcpError::TransportClosed.into());
            } else {
                let _ = reply.respond_with_error(AcpError::Inactive.into());
            }
        }
        Ok(())
    })
}

fn cancelled_permission() -> Value {
    json!({"outcome": {"outcome": "cancelled"}})
}

fn emit_update(bridge: &Bridge, update: acp::SessionNotification) {
    use acp::SessionUpdate;

    if let SessionUpdate::ConfigOptionUpdate(update_options) = update.update {
        bridge.policy.update_models(
            &update.session_id.0,
            model_catalog(update_options.config_options),
        );
        return;
    }
    let Ok(turn) = bridge.policy.turn(Some(&update.session_id.0)) else {
        return;
    };
    let event = match update.update {
        SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
            ContentBlock::Text(text) => {
                AcpUiEvent::AgentMessageChunk(bridge.policy.redact(&text.text))
            }
            _ => return,
        },
        SessionUpdate::AgentThoughtChunk(chunk) => match chunk.content {
            ContentBlock::Text(text) => {
                AcpUiEvent::AgentThoughtChunk(bridge.policy.redact(&text.text))
            }
            _ => return,
        },
        SessionUpdate::ToolCall(call) => {
            bridge
                .policy
                .observe_tool(&turn, call.tool_call_id.clone(), |details| {
                    *details = ToolDetails::from_call(&call)
                });
            AcpUiEvent::ToolCallUpdated {
                tool_call_id: bridge.policy.redact(&call.tool_call_id.0),
                title: Some(bridge.policy.redact(&call.title)),
                status: Some(call.status),
            }
        }
        SessionUpdate::ToolCallUpdate(update) => {
            bridge
                .policy
                .observe_tool(&turn, update.tool_call_id.clone(), |details| {
                    details.update(&update.fields)
                });
            AcpUiEvent::ToolCallUpdated {
                tool_call_id: bridge.policy.redact(&update.tool_call_id.0),
                title: update
                    .fields
                    .title
                    .map(|title| bridge.policy.redact(&title)),
                status: update.fields.status,
            }
        }
        _ => return,
    };
    let _ = bridge.policy.with_turn(&turn, || {
        bridge.policy.emit(event);
        Ok(())
    });
}

fn protocol_error(error: agent_client_protocol::Error) -> AcpError {
    AcpError::Protocol(error.to_string())
}

enum SessionDirectory {
    Strict(tempfile::TempDir),
    Hybrid(PathBuf),
}

impl SessionDirectory {
    fn new(mode: AgentIsolationMode, cwd: Option<PathBuf>) -> Result<Self, AcpError> {
        match mode {
            AgentIsolationMode::StrictRemote => {
                let root = std::path::absolute(std::env::temp_dir())
                    .map_err(AcpError::Directory)?
                    .join("rssh-agent-sandbox");
                std::fs::create_dir_all(&root).map_err(AcpError::Directory)?;
                tempfile::Builder::new()
                    .prefix("session-")
                    .tempdir_in(root)
                    .map(Self::Strict)
                    .map_err(AcpError::Directory)
            }
            AgentIsolationMode::Hybrid => {
                let cwd = cwd
                    .filter(|cwd| cwd.is_absolute() && cwd.is_dir())
                    .ok_or(AcpError::HybridDirectoryRequired)?;
                Ok(Self::Hybrid(cwd))
            }
        }
    }

    fn path(&self) -> &Path {
        match self {
            Self::Strict(dir) => dir.path(),
            Self::Hybrid(path) => path,
        }
    }
}

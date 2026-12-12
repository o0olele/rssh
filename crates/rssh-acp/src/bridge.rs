mod mcp_tools;

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema as acp;
use parking_lot::Mutex;
use rssh_config::diagnostics::{
    self, AgentDiagnosticEvent, AgentDiagnosticSource, AgentDiagnosticStatus, DiagnosticEvent,
};
use rssh_ssh::{
    ExecChannel, ExecOptions, ExecResult, RemoteTextFile, RemoteWriteResult, SshError, SshTransport,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::policy::{Operation, Policy, Turn};
use crate::{AcpError, TerminalBridge};

const FILE_LIMIT: usize = 1024 * 1024;
const WRITE_LIMIT: usize = 4 * 1024 * 1024;
pub(crate) const TRANSPORT_REPLY_GRACE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
pub(crate) struct RunDiagnostics {
    pub(crate) transport_id: u64,
    pub(crate) pane_generation: u64,
    pub(crate) agent_run_id: u64,
}

impl RunDiagnostics {
    fn event(
        self,
        source: AgentDiagnosticSource,
        status: AgentDiagnosticStatus,
        transport_elapsed_ms: u64,
    ) -> DiagnosticEvent {
        DiagnosticEvent::Agent(AgentDiagnosticEvent {
            transport_id: self.transport_id,
            transport_elapsed_ms: Some(transport_elapsed_ms),
            pane_generation: self.pane_generation,
            agent_run_id: self.agent_run_id,
            source,
            status,
        })
    }
}

pub(crate) struct Bridge {
    pub(crate) policy: Policy,
    transport: SshTransport,
    terminal_bridge: Arc<dyn TerminalBridge>,
    terminals: Mutex<HashMap<acp::TerminalId, ManagedTerminal>>,
    diagnostics: Option<RunDiagnostics>,
}

struct ManagedTerminal {
    created_in_turn: u64,
    channel: Arc<ExecChannel>,
}

impl Bridge {
    pub(crate) fn new(
        policy: Policy,
        transport: SshTransport,
        terminal_bridge: Arc<dyn TerminalBridge>,
        diagnostics: Option<RunDiagnostics>,
    ) -> Self {
        Self {
            policy,
            transport,
            terminal_bridge,
            terminals: Mutex::new(HashMap::new()),
            diagnostics,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        !self.policy.shutdown.is_cancelled()
    }

    pub(crate) fn invalidate(&self) {
        self.invalidate_with_transport_status(
            self.transport.diagnostics().disconnect_summary().is_some(),
        );
    }

    pub(crate) async fn wait_transport_close(&self) {
        self.transport.wait_closed().await;
        self.invalidate_with_transport_status(true);
    }

    fn invalidate_with_transport_status(&self, transport_closed: bool) {
        self.policy.invalidate(transport_closed, || {
            self.record_transport_closed(AgentDiagnosticSource::Bridge);
        });
        self.terminals.lock().clear();
    }

    pub(crate) fn record_transport_closed(&self, source: AgentDiagnosticSource) {
        self.record_event(source, AgentDiagnosticStatus::TransportClosed);
    }

    fn record_event(&self, source: AgentDiagnosticSource, status: AgentDiagnosticStatus) {
        if let Some(diagnostics) = self.diagnostics {
            diagnostics::record(diagnostics.event(
                source,
                status,
                self.transport.diagnostics().elapsed_ms(),
            ));
        }
    }

    fn tool_diagnostics(&self) -> ToolDiagnosticGuard<impl Fn(AgentDiagnosticStatus) + '_> {
        ToolDiagnosticGuard::start(|status| {
            self.record_event(AgentDiagnosticSource::Bridge, status)
        })
    }

    async fn run_tool<T>(
        &self,
        turn: &Turn,
        operation: impl Future<Output = Result<T, AcpError>>,
    ) -> Result<T, AcpError> {
        let result = self
            .policy
            .run(turn, async {
                let _tool = self.tool_diagnostics();
                operation.await
            })
            .await;
        self.complete(turn, result)
    }

    pub(crate) fn cancel_turn(&self) -> Result<(), AcpError> {
        self.policy.cancel_turn(|turn_id| {
            self.terminals
                .lock()
                .retain(|_, terminal| terminal.created_in_turn != turn_id);
        })
    }

    fn complete<T>(&self, turn: &Turn, result: Result<T, AcpError>) -> Result<T, AcpError> {
        if matches!(&result, Err(AcpError::Ssh(SshError::TransportClosed(_)))) {
            self.invalidate_with_transport_status(true);
        }
        if self.policy.closed_transport_for(turn) {
            return Err(AcpError::TransportClosed);
        }
        self.policy.with_turn(turn, || result)
    }

    async fn approve(
        &self,
        turn: &Turn,
        operation: Operation,
        name: &str,
        description: String,
    ) -> Result<(), AcpError> {
        self.policy
            .approve(turn, operation, name, description)
            .await?;
        Ok(())
    }

    async fn read_file(
        &self,
        turn: &Turn,
        tool: &str,
        path: &str,
        line: Option<u32>,
        limit: Option<u32>,
        bytes: usize,
    ) -> Result<RemoteTextFile, AcpError> {
        validate_text(path, "path")?;
        if line == Some(0) {
            return Err(AcpError::InvalidArguments(
                "start line must be at least 1".into(),
            ));
        }
        self.approve(turn, Operation::ReadFile, tool, format!("Read {path}"))
            .await?;
        self.run_tool(turn, async {
            Ok(self
                .transport
                .sftp_read_text_file(path, line, limit, bytes)
                .await?)
        })
        .await
    }

    async fn write_file(
        &self,
        turn: &Turn,
        tool: &str,
        path: &str,
        content: &str,
        create_parent_dirs: bool,
    ) -> Result<RemoteWriteResult, AcpError> {
        validate_text(path, "path")?;
        if content.len() > WRITE_LIMIT {
            return Err(AcpError::InvalidArguments(
                "content exceeds the 4 MiB write limit".into(),
            ));
        }
        let preview = &content[..content.floor_char_boundary(content.len().min(1024))];
        let parent_dirs = if create_parent_dirs {
            " and create missing parent directories"
        } else {
            ""
        };
        self.approve(
            turn,
            Operation::WriteFile,
            tool,
            format!(
                "Write {} bytes to {path}{parent_dirs}\n{preview}",
                content.len()
            ),
        )
        .await?;
        self.run_tool(turn, async {
            Ok(self
                .transport
                .sftp_write_text_file(path, content, create_parent_dirs)
                .await?)
        })
        .await
    }

    pub(crate) async fn native_call(
        &self,
        turn: &Turn,
        method: &str,
        params: Value,
    ) -> Result<Value, agent_client_protocol::Error> {
        use acp::*;

        match method {
            "fs/read_text_file" => {
                let req: ReadTextFileRequest =
                    serde_json::from_value(params).map_err(invalid_params)?;
                let file = self
                    .read_file(
                        turn,
                        method,
                        remote_path(&req.path)?,
                        req.line,
                        req.limit,
                        FILE_LIMIT,
                    )
                    .await?;
                Ok(serde_json::to_value(
                    ReadTextFileResponse::new(file.text).meta(file.truncated.then(|| {
                        [("rssh".into(), json!({"truncated": true}))]
                            .into_iter()
                            .collect::<Meta>()
                    })),
                )?)
            }
            "fs/write_text_file" => {
                let req: WriteTextFileRequest =
                    serde_json::from_value(params).map_err(invalid_params)?;
                self.write_file(turn, method, remote_path(&req.path)?, &req.content, false)
                    .await?;
                Ok(json!({}))
            }
            "terminal/create" => {
                let req: CreateTerminalRequest =
                    serde_json::from_value(params).map_err(invalid_params)?;
                Ok(serde_json::to_value(
                    self.create_terminal(turn, req).await?,
                )?)
            }
            "terminal/output" => {
                let req: TerminalOutputRequest =
                    serde_json::from_value(params).map_err(invalid_params)?;
                let terminal = self.terminal(turn, &req.terminal_id)?;
                let result = self
                    .run_tool(turn, async {
                        let exit = tokio::time::timeout(Duration::ZERO, terminal.wait_for_exit())
                            .await
                            .ok()
                            .transpose()?;
                        let output = terminal.terminal_output();
                        Ok(TerminalOutputResponse::new(output.text, output.truncated)
                            .exit_status(exit.map(terminal_exit)))
                    })
                    .await?;
                Ok(serde_json::to_value(result)?)
            }
            "terminal/wait_for_exit" => {
                let req: WaitForTerminalExitRequest =
                    serde_json::from_value(params).map_err(invalid_params)?;
                let terminal = self.terminal(turn, &req.terminal_id)?;
                let exit = self
                    .run_tool(turn, async { Ok(terminal.wait_for_exit().await?) })
                    .await?;
                let exit = terminal_exit(exit);
                Ok(json!({"exitCode": exit.exit_code, "signal": exit.signal}))
            }
            "terminal/kill" => {
                let req: KillTerminalRequest =
                    serde_json::from_value(params).map_err(invalid_params)?;
                let terminal = self.terminal(turn, &req.terminal_id)?;
                self.run_tool(turn, async { Ok(terminal.kill().await?) })
                    .await?;
                Ok(json!({}))
            }
            "terminal/release" => {
                let req: ReleaseTerminalRequest =
                    serde_json::from_value(params).map_err(invalid_params)?;
                let terminal = self.policy.with_turn(turn, || {
                    self.terminals
                        .lock()
                        .remove(&req.terminal_id)
                        .ok_or(AcpError::UnknownTerminal)
                })?;
                self.run_tool(turn, async { Ok(terminal.channel.kill().await?) })
                    .await?;
                Ok(json!({}))
            }
            _ => Err(agent_client_protocol::Error::method_not_found()),
        }
    }

    fn terminal(&self, turn: &Turn, id: &acp::TerminalId) -> Result<Arc<ExecChannel>, AcpError> {
        self.policy.with_turn(turn, || {
            self.terminals
                .lock()
                .get(id)
                .map(|terminal| terminal.channel.clone())
                .ok_or(AcpError::UnknownTerminal)
        })
    }

    async fn create_terminal(
        &self,
        turn: &Turn,
        request: acp::CreateTerminalRequest,
    ) -> Result<acp::CreateTerminalResponse, AcpError> {
        let cwd = request.cwd.as_deref().map(remote_path).transpose()?;
        validate_text(&request.command, "command")?;
        let mut command = String::new();
        for variable in request.env {
            let mut name = variable.name.bytes();
            if !name
                .next()
                .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
                || !name.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
                || variable.value.contains('\0')
            {
                return Err(AcpError::InvalidArguments(
                    "invalid terminal environment variable".into(),
                ));
            }
            command.push_str(&format!(
                "{}={} ",
                variable.name,
                shell_word(&variable.value)
            ));
        }
        command.push_str(&shell_word(&request.command));
        for arg in request.args {
            if arg.contains('\0') {
                return Err(AcpError::InvalidArguments(
                    "terminal argument contains NUL".into(),
                ));
            }
            command.push(' ');
            command.push_str(&shell_word(&arg));
        }
        let command = command_in_directory(command, cwd)?;
        let options = ExecOptions {
            timeout: Duration::from_secs(30 * 60),
            stdout_max_bytes: 0,
            stderr_max_bytes: 0,
            terminal_max_bytes: request
                .output_byte_limit
                .unwrap_or(256 * 1024)
                .min(FILE_LIMIT as u64) as usize,
        };
        self.approve(turn, Operation::Exec, "terminal/create", command.clone())
            .await?;
        self.policy.with_turn(turn, || {
            if self.terminals.lock().len() >= 32 {
                Err(AcpError::ResourceLimit)
            } else {
                Ok(())
            }
        })?;
        let terminal = self
            .run_tool(turn, async {
                Ok(self.transport.open_exec(command, options).await?)
            })
            .await?;
        let id = acp::TerminalId::new(Uuid::new_v4().to_string());
        self.policy.with_turn(turn, || {
            let mut terminals = self.terminals.lock();
            if terminals.len() >= 32 {
                return Err(AcpError::ResourceLimit);
            }
            terminals.insert(
                id.clone(),
                ManagedTerminal {
                    created_in_turn: turn.id,
                    channel: Arc::new(terminal),
                },
            );
            Ok(acp::CreateTerminalResponse::new(id))
        })
    }

    pub(crate) async fn native_permission(
        &self,
        turn: &Turn,
        request: acp::RequestPermissionRequest,
    ) -> acp::RequestPermissionResponse {
        use acp::{PermissionOptionKind as Kind, RequestPermissionOutcome as Outcome};

        let mut details = self
            .policy
            .tool_details(turn, &request.tool_call.tool_call_id);
        details.update(&request.tool_call.fields);
        let name = details
            .name
            .as_deref()
            .or(details.title.as_deref())
            .unwrap_or("Local tool");
        // ACP lets the agent supply tool names and metadata. Only requests on
        // the native bridge and authenticated MCP endpoint carry remote authority.
        let operation = Operation::Local(
            details.name.clone().unwrap_or_default(),
            format!("{:?}", details.kind),
        );
        let decision = self
            .policy
            .approve(turn, operation, name, details.describe())
            .await;
        let options = request.options;
        let outcome = self
            .policy
            .with_turn(turn, || {
                let option = match decision {
                    Ok(_) => options.iter().find(|option| option.kind == Kind::AllowOnce),
                    Err(AcpError::PermissionDenied) => options
                        .iter()
                        .find(|option| option.kind == Kind::RejectOnce)
                        .or_else(|| {
                            options
                                .iter()
                                .find(|option| option.kind == Kind::RejectAlways)
                        }),
                    Err(_) => None,
                };
                Ok(option.map_or(Outcome::Cancelled, |option| {
                    Outcome::Selected(acp::SelectedPermissionOutcome::new(
                        option.option_id.clone(),
                    ))
                }))
            })
            .unwrap_or(Outcome::Cancelled);
        acp::RequestPermissionResponse::new(outcome)
    }
}

struct ToolDiagnosticGuard<F: Fn(AgentDiagnosticStatus)>(F);

impl<F: Fn(AgentDiagnosticStatus)> ToolDiagnosticGuard<F> {
    fn start(report: F) -> Self {
        report(AgentDiagnosticStatus::RunningTool);
        Self(report)
    }
}

impl<F: Fn(AgentDiagnosticStatus)> Drop for ToolDiagnosticGuard<F> {
    fn drop(&mut self) {
        (self.0)(AgentDiagnosticStatus::ToolFinished);
    }
}

fn terminal_exit(result: ExecResult) -> acp::TerminalExitStatus {
    acp::TerminalExitStatus::new()
        .exit_code(result.exit_status)
        .signal(result.exit_signal.map(|signal| signal.signal_name))
}

fn invalid_params(_: serde_json::Error) -> agent_client_protocol::Error {
    agent_client_protocol::Error::invalid_params()
}

impl From<AcpError> for agent_client_protocol::Error {
    fn from(error: AcpError) -> Self {
        let code = match error {
            AcpError::InvalidArguments(_) => -32602,
            AcpError::PermissionDenied => -32001,
            AcpError::Inactive | AcpError::ExpiredApproval => -32002,
            AcpError::UnknownTerminal => -32003,
            _ => -32000,
        };
        Self::new(code, error.to_string())
    }
}

fn remote_path(path: &Path) -> Result<&str, AcpError> {
    path.to_str()
        .ok_or_else(|| AcpError::InvalidArguments("remote path must be UTF-8".into()))
}

fn validate_text(value: &str, field: &str) -> Result<(), AcpError> {
    if value.trim().is_empty() || value.contains('\0') {
        return Err(AcpError::InvalidArguments(format!(
            "{field} must be nonempty and contain no NUL bytes"
        )));
    }
    Ok(())
}

fn command_in_directory(command: String, cwd: Option<&str>) -> Result<String, AcpError> {
    validate_text(&command, "command")?;
    if let Some(cwd) = cwd {
        validate_text(cwd, "cwd")?;
        return Ok(format!("cd -- {} || exit $?\n{command}", shell_word(cwd)));
    }
    Ok(command)
}

fn shell_word(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./".contains(&byte))
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_reports_tool_start_and_finish_even_when_execution_is_dropped() {
        use std::cell::RefCell;
        use std::task::{Context, Poll, Waker};

        for cancelled in [false, true] {
            let phases = RefCell::new(Vec::new());
            let (complete, resume) = tokio::sync::oneshot::channel();
            let mut execution = Box::pin(async {
                let _tool = ToolDiagnosticGuard::start(|status| phases.borrow_mut().push(status));
                resume.await.unwrap()
            });
            let mut cx = Context::from_waker(Waker::noop());
            assert!(phases.borrow().is_empty());
            assert!(execution.as_mut().poll(&mut cx).is_pending());
            assert_eq!(*phases.borrow(), [AgentDiagnosticStatus::RunningTool]);
            if !cancelled {
                complete.send(17).unwrap();
                assert_eq!(execution.as_mut().poll(&mut cx), Poll::Ready(17));
            }
            drop(execution);
            assert_eq!(
                *phases.borrow(),
                [
                    AgentDiagnosticStatus::RunningTool,
                    AgentDiagnosticStatus::ToolFinished,
                ]
            );
        }
    }

    #[test]
    fn disconnect_events_serialize_only_whitelisted_correlation_and_status_fields() {
        let diagnostics = RunDiagnostics {
            transport_id: 19,
            pane_generation: 3,
            agent_run_id: 27,
        };
        for (source, name) in [
            (AgentDiagnosticSource::Bridge, "bridge"),
            (AgentDiagnosticSource::Mcp, "mcp"),
            (AgentDiagnosticSource::NativeAcp, "native_acp"),
        ] {
            let event = serde_json::to_value(diagnostics.event(
                source,
                AgentDiagnosticStatus::TransportClosed,
                42,
            ))
            .unwrap();
            assert_eq!(
                event,
                json!({
                    "event_type": "agent",
                    "transport_id": 19,
                    "transport_elapsed_ms": 42,
                    "pane_generation": 3,
                    "agent_run_id": 27,
                    "source": name,
                    "status": "transport_closed"
                })
            );
        }
    }

    #[test]
    fn open_cleanup_saturation_has_a_fixed_error_message() {
        let saturated = AcpError::from(SshError::OpenCleanupSaturated);
        let message = "SSH channel open cleanup is full";
        assert_eq!(saturated.to_string(), message);
        let response = agent_client_protocol::Error::from(saturated);
        assert_eq!(response.message, message);
        assert!(response.data.is_none());
    }
}

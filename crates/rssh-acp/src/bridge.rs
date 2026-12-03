mod mcp_tools;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema as acp;
use parking_lot::Mutex;
use rssh_ssh::{
    ExecChannel, ExecOptions, ExecResult, RemoteTextFile, RemoteWriteResult, SshError, SshTransport,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::policy::{Operation, Policy, Turn};
use crate::{AcpError, TerminalBridge};

const FILE_LIMIT: usize = 1024 * 1024;
const WRITE_LIMIT: usize = 4 * 1024 * 1024;

pub(crate) struct Bridge {
    pub(crate) policy: Policy,
    transport: SshTransport,
    terminal_bridge: Arc<dyn TerminalBridge>,
    terminals: Mutex<HashMap<acp::TerminalId, ManagedTerminal>>,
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
    ) -> Self {
        Self {
            policy,
            transport,
            terminal_bridge,
            terminals: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        !self.policy.shutdown.is_cancelled()
    }

    pub(crate) fn invalidate(&self) {
        self.policy.invalidate();
        self.terminals.lock().clear();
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
            self.invalidate();
            return result;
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
        let result = self
            .policy
            .run(turn, async {
                let fs = self.transport.open_sftp().await?;
                Ok(fs.read_text_file(path, line, limit, bytes).await?)
            })
            .await;
        self.complete(turn, result)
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
        let result = self
            .policy
            .run(turn, async {
                let fs = self.transport.open_sftp().await?;
                Ok(fs
                    .write_text_file(path, content, create_parent_dirs)
                    .await?)
            })
            .await;
        self.complete(turn, result)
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
                    .policy
                    .run(turn, async {
                        let exit = tokio::time::timeout(Duration::ZERO, terminal.wait_for_exit())
                            .await
                            .ok()
                            .transpose()?;
                        let output = terminal.terminal_output();
                        Ok(TerminalOutputResponse::new(output.text, output.truncated)
                            .exit_status(exit.map(terminal_exit)))
                    })
                    .await;
                Ok(serde_json::to_value(self.complete(turn, result)?)?)
            }
            "terminal/wait_for_exit" => {
                let req: WaitForTerminalExitRequest =
                    serde_json::from_value(params).map_err(invalid_params)?;
                let terminal = self.terminal(turn, &req.terminal_id)?;
                let result = self
                    .policy
                    .run(turn, async { Ok(terminal.wait_for_exit().await?) })
                    .await;
                let exit = terminal_exit(self.complete(turn, result)?);
                Ok(json!({"exitCode": exit.exit_code, "signal": exit.signal}))
            }
            "terminal/kill" => {
                let req: KillTerminalRequest =
                    serde_json::from_value(params).map_err(invalid_params)?;
                let terminal = self.terminal(turn, &req.terminal_id)?;
                let result = self
                    .policy
                    .run(turn, async { Ok(terminal.kill().await?) })
                    .await;
                self.complete(turn, result)?;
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
                let result = self
                    .policy
                    .run(turn, async { Ok(terminal.channel.kill().await?) })
                    .await;
                self.complete(turn, result)?;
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
        let result = self
            .policy
            .run(turn, async {
                Ok(self.transport.open_exec(command, options).await?)
            })
            .await;
        let terminal = self.complete(turn, result)?;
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

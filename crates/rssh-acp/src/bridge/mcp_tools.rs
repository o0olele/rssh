use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rssh_ssh::{ExecOptions, ExecTermination, RemoteFileKind};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::policy::{Operation, Turn};
use crate::{AcpError, AcpUiEvent, TerminalSnapshotScope};

use super::{Bridge, command_in_directory, validate_text};

const DEFAULT_BYTES: usize = 256 * 1024;
const MAX_BYTES: usize = 1024 * 1024;

const GATEWAY_LOGIN_HINT: &str = "The SSH gateway rejected the separate exec request because it \
    could not identify the target host and account. Quote the full server error from stdout and \
    stderr verbatim to the user. For exec and SFTP, reconnect in RSSH with the gateway's required \
    login name (e.g. username/server/account). If the interactive terminal is already on the target, \
    use rssh_terminal_stage for the user to review and run the command, then read the output with \
    rssh_terminal_snapshot.";

fn gateway_login_required(exit_status: Option<u32>, stdout: &str, stderr: &str) -> bool {
    if exit_status == Some(0) {
        return false;
    }
    let streams = [stdout.to_ascii_lowercase(), stderr.to_ascii_lowercase()];
    let contains = |phrase: &str| streams.iter().any(|text| text.contains(phrase));
    contains("exec request failed")
        && (contains("login name") || contains("username/server/account"))
}

impl Bridge {
    pub(crate) async fn call_mcp(
        &self,
        turn: &Turn,
        name: &str,
        arguments: Value,
    ) -> Result<Value, AcpError> {
        match name {
            "rssh_exec" => {
                let args: ExecArgs = parse(arguments)?;
                let max_bytes = bounded(args.max_bytes, DEFAULT_BYTES, 0, MAX_BYTES, "max_bytes")?;
                let timeout_secs = bounded(args.timeout_secs, 30, 1, 1800, "timeout_secs")?;
                let command = command_in_directory(args.command, args.cwd.as_deref())?;
                self.approve(turn, Operation::Exec, name, command.clone())
                    .await?;
                let options = ExecOptions {
                    timeout: Duration::from_secs(timeout_secs as u64),
                    stdout_max_bytes: max_bytes,
                    stderr_max_bytes: max_bytes,
                    terminal_max_bytes: 0,
                };
                let result = self
                    .run_tool(turn, async {
                        Ok(self.transport.exec_command(command, options).await?)
                    })
                    .await?;
                let termination = match result.termination {
                    ExecTermination::Exited => "exited",
                    ExecTermination::Killed => "killed",
                    ExecTermination::TimedOut => "timed_out",
                };
                let stdout = String::from_utf8_lossy(&result.output.stdout);
                let stderr = String::from_utf8_lossy(&result.output.stderr);
                let mut response = json!({
                    "stdout": stdout,
                    "stderr": stderr,
                    "exit_code": result.exit_status,
                    "stdout_truncated": result.output.stdout_truncated,
                    "stderr_truncated": result.output.stderr_truncated,
                    "termination": termination,
                    "exit_signal": result.exit_signal.map(|signal| signal.signal_name),
                });
                if gateway_login_required(result.exit_status, &stdout, &stderr) {
                    response["hint"] = json!(GATEWAY_LOGIN_HINT);
                }
                Ok(response)
            }
            "rssh_read_file" => {
                let args: ReadArgs = parse(arguments)?;
                let max_bytes = bounded(args.max_bytes, DEFAULT_BYTES, 0, MAX_BYTES, "max_bytes")?;
                let file = self
                    .read_file(
                        turn,
                        name,
                        &args.path,
                        args.start_line,
                        args.max_lines,
                        max_bytes,
                    )
                    .await?;
                Ok(json!({"text":file.text, "start_line":file.start_line,
                    "total_lines":file.total_lines, "truncated":file.truncated}))
            }
            "rssh_write_file" => {
                let args: WriteArgs = parse(arguments)?;
                let result = self
                    .write_file(
                        turn,
                        name,
                        &args.path,
                        &args.content,
                        args.create_parent_dirs,
                    )
                    .await?;
                Ok(json!({"bytes_written":result.bytes_written}))
            }
            "rssh_list_dir" => {
                let args: ListArgs = parse(arguments)?;
                validate_text(&args.path, "path")?;
                let max_entries = bounded(args.max_entries, 256, 0, 4096, "max_entries")?;
                self.approve(
                    turn,
                    Operation::ListDir,
                    name,
                    format!("List {}", args.path),
                )
                .await?;
                let listing = self
                    .run_tool(turn, async {
                        Ok(self
                            .transport
                            .sftp_list_dir(&args.path, max_entries)
                            .await?)
                    })
                    .await?;
                let entries: Vec<_> = listing
                    .entries
                    .into_iter()
                    .map(|entry| {
                        json!({
                            "name":entry.name, "kind":file_kind(entry.kind), "size":entry.size,
                            "modified_at":modified_at(entry.modified_at),
                        })
                    })
                    .collect();
                Ok(json!({"entries":entries, "truncated":listing.truncated}))
            }
            "rssh_stat" => {
                let args: PathArg = parse(arguments)?;
                validate_text(&args.path, "path")?;
                self.approve(
                    turn,
                    Operation::Stat,
                    name,
                    format!("Inspect metadata for {}", args.path),
                )
                .await?;
                let stat = self
                    .run_tool(turn, async {
                        Ok(self.transport.sftp_stat(&args.path).await?)
                    })
                    .await?;
                Ok(
                    json!({"path":stat.path, "kind":file_kind(stat.kind), "size":stat.size,
                    "modified_at":modified_at(stat.modified_at), "permissions":stat.permissions}),
                )
            }
            "rssh_terminal_snapshot" => {
                let args: SnapshotArgs = parse(arguments)?;
                let max_lines = bounded(args.max_lines, 200, 0, 4096, "max_lines")?;
                let description = format!(
                    "Read {:?} terminal text, up to {max_lines} lines",
                    args.scope
                );
                self.approve(turn, Operation::Snapshot, name, description)
                    .await?;
                let snapshot = self.policy.with_turn(turn, || {
                    let _tool = self.tool_diagnostics();
                    self.terminal_bridge
                        .snapshot(args.scope, max_lines)
                        .map_err(AcpError::Terminal)
                })?;
                serde_json::to_value(snapshot)
                    .map_err(|error| AcpError::Terminal(error.to_string()))
            }
            "rssh_terminal_stage" => {
                let args: StageArgs = parse(arguments)?;
                validate_text(&args.command, "command")?;
                let mut description = format!("Stage command for review\n{}", args.command);
                if let Some(reason) = &args.reason {
                    description.push_str("\n\nReason\n");
                    description.push_str(reason);
                }
                self.approve(turn, Operation::Stage, name, description)
                    .await?;
                self.policy.with_turn(turn, || {
                    let _tool = self.tool_diagnostics();
                    self.terminal_bridge
                        .stage_command(args.command.clone(), args.reason.clone(), &turn.binding)
                        .map_err(AcpError::Terminal)?;
                    self.policy.emit(AcpUiEvent::StageCommandReady {
                        command: self.policy.redact(&args.command),
                        reason: args
                            .reason
                            .as_deref()
                            .map(|reason| self.policy.redact(reason)),
                        binding: turn.binding.clone(),
                    });
                    Ok(json!({"staged":true}))
                })
            }
            _ => Err(AcpError::InvalidArguments("unknown MCP tool".into())),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecArgs {
    command: String,
    cwd: Option<String>,
    timeout_secs: Option<usize>,
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    start_line: Option<u32>,
    max_lines: Option<u32>,
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
    #[serde(default)]
    create_parent_dirs: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    path: String,
    max_entries: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathArg {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotArgs {
    scope: TerminalSnapshotScope,
    max_lines: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageArgs {
    command: String,
    reason: Option<String>,
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, AcpError> {
    serde_json::from_value(arguments).map_err(|error| AcpError::InvalidArguments(error.to_string()))
}

fn bounded(
    value: Option<usize>,
    default: usize,
    min: usize,
    max: usize,
    field: &str,
) -> Result<usize, AcpError> {
    let value = value.unwrap_or(default);
    if !(min..=max).contains(&value) {
        return Err(AcpError::InvalidArguments(format!(
            "{field} must be between {min} and {max}"
        )));
    }
    Ok(value)
}

fn file_kind(kind: RemoteFileKind) -> &'static str {
    match kind {
        RemoteFileKind::File => "file",
        RemoteFileKind::Dir => "dir",
        RemoteFileKind::Symlink => "symlink",
        RemoteFileKind::Other => "other",
    }
}

fn modified_at(time: Option<SystemTime>) -> Option<u64> {
    time?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use super::gateway_login_required;

    #[test]
    fn gateway_hint_requires_both_failure_and_login_evidence_across_streams() {
        let failure = "Exec request failed";
        let login = "Try USERNAME/SERVER/ACCOUNT";
        assert!(gateway_login_required(None, failure, login));
        assert!(!gateway_login_required(Some(105), failure, ""));
        assert!(!gateway_login_required(Some(105), "", login));
        assert!(!gateway_login_required(Some(0), failure, login));
    }
}

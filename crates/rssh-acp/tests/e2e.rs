#[path = "support/loopback.rs"]
mod loopback;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::Receiver;
use rssh_acp::{
    AcpError, AcpSessionConfig, AcpSessionHandle, AcpSessionState, AcpUiEvent, ApprovalDecision,
    ApprovalRequest, ApprovalScope, SessionBinding, SessionModelCatalog, TargetBinding,
    TerminalBridge, TerminalSnapshotResult, TerminalSnapshotScope, probe_agent_handshake,
};
use rssh_config::{AgentAdapterKind, AgentIsolationMode, AgentProfile};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use loopback::{Loopback, NOTES, WAIT};

const TOOLS: [&str; 7] = [
    "rssh_exec",
    "rssh_list_dir",
    "rssh_read_file",
    "rssh_stat",
    "rssh_terminal_snapshot",
    "rssh_terminal_stage",
    "rssh_write_file",
];

fn profile(mode: &str, adapter_kind: AgentAdapterKind) -> AgentProfile {
    let mut profile = AgentProfile::new(
        "Mock ACP",
        adapter_kind,
        env!("CARGO_BIN_EXE_rssh-acp-mock-agent"),
    );
    profile.args.push(mode.into());
    profile
}

#[derive(Default)]
struct TerminalFixture {
    staged: Mutex<Vec<(String, Option<String>, SessionBinding)>>,
}

impl TerminalBridge for TerminalFixture {
    fn snapshot(
        &self,
        scope: TerminalSnapshotScope,
        max_lines: usize,
    ) -> Result<TerminalSnapshotResult, String> {
        assert!(matches!(scope, TerminalSnapshotScope::Selection));
        assert_eq!(max_lines, 2);
        Ok(TerminalSnapshotResult {
            text: "selected text".into(),
            summary: Some("terminal context".into()),
            truncated: false,
        })
    }

    fn stage_command(
        &self,
        command: String,
        reason: Option<String>,
        binding: &SessionBinding,
    ) -> Result<(), String> {
        self.staged
            .lock()
            .unwrap()
            .push((command, reason, binding.clone()));
        Ok(())
    }
}

struct Session {
    handle: AcpSessionHandle,
    events: Receiver<AcpUiEvent>,
    target: TargetBinding,
    terminal: Arc<TerminalFixture>,
}

impl Session {
    fn launch(
        ssh: &Loopback,
        profile: AgentProfile,
        local_dir: Option<PathBuf>,
        auto_reads: bool,
        generation: u64,
    ) -> Self {
        let terminal = Arc::new(TerminalFixture::default());
        let target = TargetBinding {
            pane_id: 7,
            generation,
            ssh_session_id: format!("ssh-{generation}"),
            host_label: "tester@loopback".into(),
            host: "127.0.0.1".into(),
            port: ssh.port,
            username: "tester".into(),
        };
        let isolation_mode = if local_dir.is_some() {
            AgentIsolationMode::Hybrid
        } else {
            AgentIsolationMode::StrictRemote
        };
        let (handle, events) = AcpSessionHandle::start(AcpSessionConfig {
            profile,
            secret_env: BTreeMap::new(),
            isolation_mode,
            hybrid_local_cwd: local_dir,
            auto_approve_remote_reads: auto_reads,
            target: target.clone(),
            transport: ssh.transport.clone(),
            terminal_bridge: terminal.clone(),
        });
        Self {
            handle,
            events,
            target,
            terminal,
        }
    }

    async fn start(
        ssh: &Loopback,
        profile: AgentProfile,
        local_dir: Option<PathBuf>,
        auto_reads: bool,
        generation: u64,
    ) -> Self {
        let session = Self::launch(ssh, profile, local_dir, auto_reads, generation);
        loop {
            if matches!(
                session.next().await,
                AcpUiEvent::StateChanged(AcpSessionState::Ready)
            ) {
                return session;
            }
        }
    }

    async fn next(&self) -> AcpUiEvent {
        let event = timeout(WAIT, self.events.recv())
            .await
            .expect("ACP event timeout")
            .expect("ACP event stream closed");
        if let AcpUiEvent::Error(message) = &event {
            panic!("unexpected ACP error: {message}");
        }
        event
    }

    fn send(&self, steps: &[Value]) {
        self.handle
            .send_prompt(format!("mock-request {}", json!(steps)), Vec::new())
            .unwrap();
    }

    async fn pending(&self) -> ApprovalRequest {
        loop {
            match self.next().await {
                AcpUiEvent::ApprovalRequested(request) => {
                    assert_eq!(request.binding.target, self.target);
                    assert!(request.binding.agent_session_id.starts_with("mock-"));
                    return request;
                }
                AcpUiEvent::TurnFinished { .. } => panic!("tool executed without approval"),
                _ => (),
            }
        }
    }

    async fn finish(&self) -> Finished {
        let mut result = Finished::default();
        let mut ready = false;
        let mut stopped = false;
        while !ready || !stopped {
            match self.next().await {
                AcpUiEvent::AgentMessageChunk(text) => result.text.push_str(&text),
                AcpUiEvent::StateChanged(AcpSessionState::Ready) => ready = true,
                AcpUiEvent::TurnFinished { stop_reason } => {
                    result.stop_reason = format!("{stop_reason:?}");
                    stopped = true;
                }
                AcpUiEvent::ApprovalRequested(_) => panic!("unexpected approval request"),
                AcpUiEvent::ApprovalResolved {
                    request_id,
                    decision,
                } => result.resolved.push((request_id, decision)),
                AcpUiEvent::LocalToolBlocked { .. } => result.local_blocks += 1,
                AcpUiEvent::StageCommandReady {
                    command,
                    reason,
                    binding,
                } => result.staged.push((command, reason, binding)),
                _ => (),
            }
        }
        result
    }

    async fn run(&self, steps: &[Value]) -> Finished {
        self.send(steps);
        self.finish().await
    }

    async fn remote_approval(&self, decision: ApprovalDecision) -> u64 {
        let request = self.pending().await;
        assert!(
            matches!(request.scope, ApprovalScope::Remote { ref host_label } if host_label == &self.target.host_label)
        );
        self.handle
            .respond_approval(request.request_id, decision)
            .unwrap();
        request.request_id
    }

    async fn close(&self) {
        self.handle.invalidate_and_close();
        timeout(WAIT, async { while self.events.recv().await.is_ok() {} })
            .await
            .expect("ACP close completed");
    }
}

#[derive(Default)]
struct Finished {
    text: String,
    stop_reason: String,
    resolved: Vec<(u64, ApprovalDecision)>,
    local_blocks: usize,
    staged: Vec<(String, Option<String>, SessionBinding)>,
}

impl Finished {
    fn values(&self) -> Vec<Value> {
        serde_json::from_str(&self.text)
            .unwrap_or_else(|err| panic!("mock result JSON: {err}, received {:?}", self.text))
    }
}

fn mcp(name: &str, arguments: Value) -> Value {
    json!({"op": "mcp", "method": "tools/call", "params": {"name": name, "arguments": arguments}})
}

fn native(method: &str, params: Value) -> Value {
    json!({"op": "native", "method": method, "params": params})
}

fn terminal_op(method: &str, terminal_from: usize) -> Value {
    json!({"op": "native", "method": method, "params": {}, "terminal_from": terminal_from})
}

fn permission() -> Value {
    native(
        "session/request_permission",
        json!({
            "toolCall": {
                "toolCallId": "local-1",
                "title": "rssh_exec",
                "kind": "execute",
                "rawInput": {"command": "local command"},
            },
            "options": [
                {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "allow-always", "name": "Always allow", "kind": "allow_always"},
                {"optionId": "reject-once", "name": "Reject", "kind": "reject_once"},
            ],
        }),
    )
}

fn data(response: &Value) -> Value {
    assert_eq!(response["status"], 200, "MCP response: {response}");
    let result = &response["body"]["result"];
    assert!(
        response["body"]["error"].is_null() && result["isError"] != true,
        "MCP tool result: {response}"
    );
    if !result["structuredContent"].is_null() {
        return result["structuredContent"].clone();
    }
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn mcp_failed(response: &Value) -> bool {
    response["status"] != 200
        || !response["body"]["error"].is_null()
        || response["body"]["result"]["isError"] == true
}

#[tokio::test]
async fn discovers_models_applies_preferred_model_and_switches_while_idle() {
    const STANDARD: &str = r#"["default","standard"]"#;
    const REASONER: &str = r#"["deepseek","reasoner"]"#;
    let ssh = Loopback::start().await;
    let mut profile = profile("models", AgentAdapterKind::Custom);
    profile.default_model = Some("deepseek/reasoner".into());
    let session = Session::launch(&ssh, profile, None, true, 1);
    assert!(matches!(
        session.handle.set_model(REASONER),
        Err(AcpError::NotReady)
    ));
    assert!(matches!(
        session.next().await,
        AcpUiEvent::StateChanged(AcpSessionState::Starting)
    ));
    let initial = expect_catalog(&session).await;
    assert_eq!(initial.config_id, "mock-models");
    assert_eq!(initial.current_value, STANDARD);
    assert_eq!(initial.options.len(), 4);
    let reasoning = &initial.options[1];
    assert_eq!(reasoning.value, REASONER);
    assert_eq!(reasoning.label, "Reasoner");
    assert_eq!(reasoning.group.as_deref(), Some("DeepSeek"));
    assert_eq!(reasoning.description.as_deref(), Some("Advanced reasoning"));
    assert_eq!(expect_catalog(&session).await.current_value, REASONER);
    assert!(matches!(
        session.next().await,
        AcpUiEvent::StateChanged(AcpSessionState::Ready)
    ));
    let first_turn = session.run(&[json!({"op": "model"})]).await;
    assert_eq!(first_turn.values(), [json!(REASONER)]);
    assert!(matches!(
        session.handle.set_model("unknown-model"),
        Err(AcpError::InvalidArguments(_))
    ));

    session.handle.set_model("flat-model").unwrap();
    assert!(matches!(
        session
            .handle
            .send_prompt("while switching models", Vec::new()),
        Err(AcpError::NotReady)
    ));
    let changed = expect_catalog(&session).await;
    assert_eq!(changed.current_value, "flat-model");
    assert!(changed.options.iter().all(|option| option.group.is_none()));
    let notified = expect_catalog(&session).await;
    assert_eq!(notified.current_value, STANDARD);

    session.handle.set_model("rejected-model").unwrap();
    let error = timeout(WAIT, session.events.recv()).await.unwrap().unwrap();
    assert!(
        matches!(error, AcpUiEvent::Error(message) if message.contains("mock refused the selected model"))
    );
    let second_turn = session.run(&[json!({"op": "model"})]).await;
    assert_eq!(second_turn.values(), [json!(STANDARD)]);

    session.send(&[json!({"op": "cancel"})]);
    assert!(matches!(
        session.next().await,
        AcpUiEvent::StateChanged(AcpSessionState::Running)
    ));
    assert!(matches!(
        session.next().await,
        AcpUiEvent::AgentThoughtChunk(text) if text == "awaiting session/cancel"
    ));
    assert!(matches!(
        session.handle.set_model(REASONER),
        Err(AcpError::NotReady)
    ));
    session.handle.cancel_turn().unwrap();
    assert_eq!(session.finish().await.stop_reason, "Cancelled");

    session.send(&[json!({"op": "update", "update": {
        "sessionUpdate": "config_option_update",
        "configOptions": []
    }})]);
    assert!(matches!(
        session.next().await,
        AcpUiEvent::StateChanged(AcpSessionState::Running)
    ));
    let removed = expect_catalog(&session).await;
    assert_eq!(removed.config_id, initial.config_id);
    assert!(removed.options.is_empty());
    assert!(removed.current_value.is_empty());
    session.finish().await;
    assert!(matches!(
        session.handle.set_model(REASONER),
        Err(AcpError::NotReady)
    ));
    session.close().await;
}

async fn expect_catalog(session: &Session) -> SessionModelCatalog {
    match session.next().await {
        AcpUiEvent::ModelsUpdated(catalog) => catalog,
        event => panic!("expected model catalog, received {event:?}"),
    }
}

#[tokio::test]
async fn probe_redacts_launch_secrets_in_stderr_and_error_summaries() {
    const SECRET: &str = "fixture-credential-never-emitted";
    let probe = |mode| async move {
        probe_agent_handshake(
            &profile(mode, AgentAdapterKind::Custom),
            BTreeMap::from([("RSSH_TEST_SECRET".into(), SECRET.into())]),
            WAIT,
        )
        .await
    };
    let report = probe("redacted-stderr").await.unwrap();
    assert!(report.stderr_tail.contains("stderr marker [REDACTED]"));
    assert!(!report.stderr_tail.contains(SECRET));

    let error = probe("redacted-error").await.unwrap_err().to_string();
    assert!(error.contains("error marker [REDACTED]"));
    assert!(error.contains("stderr marker [REDACTED]"));
    assert!(!error.contains(SECRET));
}

#[tokio::test]
async fn probes_v1_and_distinguishes_version_errors_and_capability_errors_without_ssh() {
    let probe = |mode| async move {
        probe_agent_handshake(
            &profile(mode, AgentAdapterKind::Custom),
            BTreeMap::new(),
            WAIT,
        )
        .await
    };
    let report = probe("http").await.unwrap();
    assert_eq!(report.protocol_version, 1);
    assert_eq!(report.agent_name.as_deref(), Some("rssh-mock"));
    assert_eq!(report.agent_version.as_deref(), Some("1.0.0"));
    assert!(report.supports_http_mcp && !report.supports_sse_mcp);
    assert!(!probe("native").await.unwrap().supports_http_mcp);
    for version in ["legacy", "future"] {
        let error = probe(version).await.unwrap_err();
        assert!(
            matches!(&error, AcpError::ProtocolVersion { received, .. }
            if received.contains(if version == "legacy" { "0.0.9" } else { "42" })),
            "{error:?}"
        );
    }
    assert!(matches!(
        probe("invalid-capabilities").await,
        Err(AcpError::Capabilities(_))
    ));
    let stderr = probe("cwd-stderr").await.unwrap().stderr_tail;
    assert!(stderr.ends_with("mock stderr marker") && stderr.len() <= 64 * 1024);
}

#[cfg(windows)]
#[tokio::test]
async fn failed_and_timed_out_handshakes_reap_the_child() {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    let directory = tempfile::tempdir().unwrap();
    for mode in ["legacy-sticky", "stall"] {
        let mut profile = profile(mode, AgentAdapterKind::Custom);
        let marker = directory.path().join(format!("{mode}.pid"));
        profile.args.push(marker.to_str().unwrap().into());
        let error =
            probe_agent_handshake(&profile, BTreeMap::new(), std::time::Duration::from_secs(2))
                .await
                .unwrap_err();
        match mode {
            "legacy-sticky" => assert!(matches!(error, AcpError::ProtocolVersion { .. })),
            _ => assert!(matches!(error, AcpError::Timeout(_))),
        }
        let pid = std::fs::read_to_string(marker).unwrap().parse().unwrap();
        // SAFETY: The mock process wrote this PID during initialization. Opening
        // for synchronization grants only the right to wait for its exit.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if !handle.is_null() {
            // SAFETY: OpenProcess returned a valid handle and this test owns it.
            let wait = unsafe { WaitForSingleObject(handle, 0) };
            unsafe { CloseHandle(handle) };
            assert_eq!(wait, WAIT_OBJECT_0, "probe left {mode} agent running");
        }
    }
}

#[tokio::test]
async fn mcp_exec_preserves_output_and_only_hints_on_gateway_login_failures() {
    let ssh = Loopback::start().await;
    let session = Session::start(
        &ssh,
        profile("http", AgentAdapterKind::Custom),
        None,
        true,
        1,
    )
    .await;
    let cases = [
        ("echo hello", 105, loopback::GATEWAY_ERROR, "", true),
        ("other_error", 105, "some other error", "", false),
        ("gateway_stderr", 1, "", loopback::GATEWAY_STDERR, true),
        ("print_message", 0, loopback::GATEWAY_ERROR, "", false),
    ];
    session.send(&cases.map(|(command, ..)| mcp("rssh_exec", json!({"command": command}))));
    session
        .remote_approval(ApprovalDecision::AllowForSession)
        .await;
    let responses = session.finish().await.values();
    assert_eq!(responses.len(), cases.len());
    for (response, (_, code, stdout, stderr, expected_hint)) in responses.iter().zip(cases) {
        let mut result = data(response);
        assert_eq!(response["body"]["result"]["structuredContent"], result);
        let text = response["body"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), result);
        let hint = result.as_object_mut().unwrap().remove("hint");
        assert_eq!(hint.is_some(), expected_hint);
        if let Some(hint) = hint {
            let hint = hint.as_str().unwrap();
            assert!(hint.contains("username/server/account"));
            assert!(hint.contains("rssh_terminal_stage"));
            assert!(hint.contains("rssh_terminal_snapshot"));
        }
        assert_eq!(
            result,
            json!({
                "stdout": stdout, "stderr": stderr, "exit_code": code,
                "stdout_truncated": false, "stderr_truncated": false,
                "termination": "exited", "exit_signal": null
            })
        );
    }
    assert!(session.terminal.staged.lock().unwrap().is_empty());
    session.close().await;
}

#[tokio::test]
async fn http_mcp_authentication_tool_discovery_and_approved_remote_operations() {
    let ssh = Loopback::start().await;
    let session = Session::start(
        &ssh,
        profile("http", AgentAdapterKind::Custom),
        None,
        true,
        1,
    )
    .await;
    let stat = mcp("rssh_stat", json!({"path": "/notes.txt"}));
    let mut missing = stat.clone();
    missing["auth"] = json!("missing");
    let mut wrong = stat.clone();
    wrong["auth"] = json!("wrong");
    let mut untrusted = stat.clone();
    untrusted["origin"] = json!("https://untrusted.invalid");
    let mut oversize = stat.clone();
    oversize["oversize"] = json!(4 * 1024 * 1024 + 1);
    let discovered = session
        .run(&[
            json!({"op": "setup"}),
            json!({"op": "mcp", "method": "tools/list", "params": {}}),
            missing,
            wrong,
            untrusted,
            oversize,
        ])
        .await
        .values();
    let setup = &discovered[0]["setup"];
    let url = setup["url"].as_str().unwrap();
    assert_eq!(setup["mcp_count"], 1);
    assert!(setup["bearer_length"].as_u64().unwrap() >= 43);
    assert!(setup["mcp_initialize"]["capabilities"]["tools"].is_object());
    assert!(mcp_failed(&setup["before_binding"]));
    let tools = discovered[1]["body"]["result"]["tools"].as_array().unwrap();
    let names = tools
        .iter()
        .map(|tool| {
            assert_eq!(tool["inputSchema"]["type"], "object");
            tool["name"].as_str().unwrap()
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(names, BTreeSet::from(TOOLS));
    assert_eq!(discovered[2]["status"], 401);
    assert_eq!(discovered[3]["status"], 401);
    assert_eq!(discovered[4]["status"], 403);
    assert_eq!(discovered[5]["status"], 413);
    assert_eq!(ssh.probe.sftp_requests.load(Ordering::Relaxed), 0);

    let readonly = session
        .run(&[
            mcp(
                "rssh_read_file",
                json!({"path": "/notes.txt", "start_line": 2, "max_lines": 1, "max_bytes": 16}),
            ),
            mcp("rssh_list_dir", json!({"path": "/", "max_entries": 4})),
            stat.clone(),
            mcp(
                "rssh_terminal_snapshot",
                json!({"scope": "selection", "max_lines": 2}),
            ),
        ])
        .await
        .values();
    assert_eq!(
        data(&readonly[0])["text"].as_str().unwrap().trim_end(),
        "你好"
    );
    assert_eq!(data(&readonly[1])["entries"][0]["name"], "notes.txt");
    assert_eq!(data(&readonly[2])["size"], NOTES.len());
    assert_eq!(data(&readonly[3])["text"], "selected text");

    for (decision, expected_count) in [
        (ApprovalDecision::Deny, 0),
        (ApprovalDecision::AllowOnce, 1),
        (ApprovalDecision::AllowForSession, 2),
    ] {
        session.send(&[mcp(
            "rssh_exec",
            json!({"command": "limits", "max_bytes": 3, "timeout_secs": 3}),
        )]);
        let id = session.remote_approval(decision).await;
        let finished = session.finish().await;
        assert!(finished.resolved.contains(&(id, decision)));
        let response = &finished.values()[0];
        if decision == ApprovalDecision::Deny {
            assert!(mcp_failed(response));
        } else {
            let result = data(response);
            assert_eq!(result["stdout"], "def");
            assert_eq!(result["stderr"], "XYZ");
            assert_eq!(result["exit_code"], 17);
            assert_eq!(result["stdout_truncated"], true);
            assert_eq!(result["stderr_truncated"], true);
        }
        assert_eq!(ssh.probe.commands.lock().unwrap().len(), expected_count);
    }
    data(
        &session
            .run(&[mcp("rssh_exec", json!({"command": "allowed_again"}))])
            .await
            .values()[0],
    );

    for (decision, content) in [
        (ApprovalDecision::Deny, "denied"),
        (ApprovalDecision::AllowOnce, "one write"),
        (ApprovalDecision::AllowForSession, "granted write"),
    ] {
        session.send(&[mcp(
            "rssh_write_file",
            json!({"path": "/new/notes.txt", "content": content, "create_parent_dirs": true}),
        )]);
        session.remote_approval(decision).await;
        let response = &session.finish().await.values()[0];
        if decision == ApprovalDecision::Deny {
            assert!(mcp_failed(response));
            assert_eq!(ssh.probe.file_content("/new/notes.txt"), None);
        } else {
            assert_eq!(data(response)["bytes_written"], content.len());
            assert_eq!(
                ssh.probe.file_content("/new/notes.txt").as_deref(),
                Some(content)
            );
        }
    }
    data(
        &session
            .run(&[mcp(
                "rssh_write_file",
                json!({"path": "/new/notes.txt", "content": "subsequent"}),
            )])
            .await
            .values()[0],
    );
    assert_eq!(
        ssh.probe.file_content("/new/notes.txt").as_deref(),
        Some("subsequent")
    );
    let native_write = session
        .run(&[native(
            "fs/write_text_file",
            json!({"path": "/new/notes.txt", "content": "shared write grant"}),
        )])
        .await
        .values();
    assert!(native_write[0]["result"].is_object());
    assert_eq!(
        ssh.probe.file_content("/new/notes.txt").as_deref(),
        Some("shared write grant")
    );

    let stage = mcp(
        "rssh_terminal_stage",
        json!({"command": "preview only", "reason": "verify staging"}),
    );
    for (decision, count) in [
        (ApprovalDecision::Deny, 0),
        (ApprovalDecision::AllowOnce, 1),
        (ApprovalDecision::AllowForSession, 2),
    ] {
        session.send(std::slice::from_ref(&stage));
        session.remote_approval(decision).await;
        let finished = session.finish().await;
        assert_eq!(session.terminal.staged.lock().unwrap().len(), count);
        if decision == ApprovalDecision::Deny {
            assert!(mcp_failed(&finished.values()[0]));
            assert!(finished.staged.is_empty());
        } else {
            assert_eq!(data(&finished.values()[0])["staged"], true);
            let (command, reason, binding) = &finished.staged[0];
            assert_eq!(command, "preview only");
            assert_eq!(reason.as_deref(), Some("verify staging"));
            assert_eq!(binding.target, session.target);
        }
    }
    session.run(&[stage]).await;
    assert_eq!(session.terminal.staged.lock().unwrap().len(), 3);
    assert_eq!(ssh.probe.commands.lock().unwrap().len(), 3);
    assert_eq!(ssh.probe.authenticated.load(Ordering::Relaxed), 1);
    assert_eq!(ssh.probe.pty_requests.load(Ordering::Relaxed), 1);
    assert_eq!(ssh.transport.active_channels(), 1);
    assert!(
        ssh.shell.events.try_recv().is_err(),
        "staging must not submit PTY data"
    );

    session.close().await;
    assert!(TcpStream::connect(http_authority(url)).await.is_err());
}

#[tokio::test]
async fn native_agent_uses_the_remote_backend_and_terminal_handles_are_scoped() {
    let ssh = Loopback::start().await;
    let profile = profile("native", AgentAdapterKind::Custom);
    let session = Session::start(&ssh, profile.clone(), None, false, 1).await;
    let setup = session.run(&[json!({"op": "setup"})]).await.values();
    let setup = &setup[0]["setup"];
    assert_eq!(setup["mcp_count"], 0);
    let capabilities = &setup["client_capabilities"];
    assert_eq!(capabilities["terminal"], true);
    assert_eq!(capabilities["fs"]["readTextFile"], true);
    assert_eq!(capabilities["fs"]["writeTextFile"], true);

    let read = native(
        "fs/read_text_file",
        json!({"path": "/notes.txt", "line": 2, "limit": 1}),
    );
    session.send(std::slice::from_ref(&read));
    session.remote_approval(ApprovalDecision::Deny).await;
    assert!(session.finish().await.values()[0]["error"].is_object());
    assert_eq!(ssh.probe.sftp_requests.load(Ordering::Relaxed), 0);
    session.send(&[read]);
    session.remote_approval(ApprovalDecision::AllowOnce).await;
    let result = session.finish().await.values();
    assert_eq!(
        result[0]["result"]["content"].as_str().unwrap().trim_end(),
        "你好"
    );

    let write = native(
        "fs/write_text_file",
        json!({"path": "/notes.txt", "content": "updated remotely"}),
    );
    for decision in [
        ApprovalDecision::Deny,
        ApprovalDecision::AllowOnce,
        ApprovalDecision::AllowForSession,
    ] {
        session.send(std::slice::from_ref(&write));
        session.remote_approval(decision).await;
        let result = session.finish().await.values();
        if decision == ApprovalDecision::Deny {
            assert!(result[0]["error"].is_object());
            assert_eq!(ssh.probe.file_content("/notes.txt").as_deref(), Some(NOTES));
        } else {
            assert!(result[0]["result"].is_object());
            assert_eq!(
                ssh.probe.file_content("/notes.txt").as_deref(),
                Some("updated remotely")
            );
        }
    }
    assert!(session.run(&[write]).await.values()[0]["result"].is_object());

    let create = native(
        "terminal/create",
        json!({"command": "utf8", "outputByteLimit": 5}),
    );
    session.send(std::slice::from_ref(&create));
    session.remote_approval(ApprovalDecision::Deny).await;
    assert!(session.finish().await.values()[0]["error"].is_object());
    assert!(ssh.probe.commands.lock().unwrap().is_empty());

    let mut wrong_session = terminal_op("terminal/output", 0);
    wrong_session["params"]["sessionId"] = json!("different-agent-session");
    session.send(&[
        create,
        terminal_op("terminal/wait_for_exit", 0),
        terminal_op("terminal/output", 0),
        wrong_session,
        terminal_op("terminal/release", 0),
        terminal_op("terminal/output", 0),
    ]);
    session.remote_approval(ApprovalDecision::AllowOnce).await;
    let results = session.finish().await.values();
    let old_terminal = results[0]["result"]["terminalId"].as_str().unwrap();
    assert_eq!(results[1]["result"]["exitCode"], 17);
    assert_eq!(results[2]["result"]["output"], "好!");
    assert_eq!(results[2]["result"]["truncated"], true);
    assert_eq!(results[2]["result"]["exitStatus"]["exitCode"], 17);
    assert!(results[3]["error"].is_object());
    assert!(results[4]["result"].is_object());
    assert!(results[5]["error"].is_object());

    session.send(&[
        native("terminal/create", json!({"command": "hold_kill"})),
        terminal_op("terminal/kill", 0),
        terminal_op("terminal/wait_for_exit", 0),
        terminal_op("terminal/output", 0),
        terminal_op("terminal/release", 0),
        native("terminal/create", json!({"command": "hold_release"})),
        terminal_op("terminal/release", 5),
    ]);
    session
        .remote_approval(ApprovalDecision::AllowForSession)
        .await;
    let killed = session.finish().await.values();
    assert!(killed[1]["result"].is_object());
    assert_eq!(killed[2]["result"]["exitCode"], 137);
    assert_eq!(killed[3]["result"]["output"], "running stopped");
    assert_eq!(killed[3]["result"]["exitStatus"]["exitCode"], 137);
    assert!(killed[4]["result"].is_object() && killed[6]["result"].is_object());
    let released = ssh.probe.wait_for_exec("hold_release").await;
    ssh.probe.wait_for_close(released).await;
    session.close().await;

    let another = Session::start(&ssh, profile, None, true, 2).await;
    let response = another
        .run(&[native(
            "terminal/output",
            json!({"terminalId": old_terminal}),
        )])
        .await
        .values();
    assert!(response[0]["error"].is_object());
    another.close().await;
}

#[tokio::test]
async fn strict_and_hybrid_start_in_their_own_directories_and_scope_local_permissions() {
    let ssh = Loopback::start().await;
    let strict = Session::start(
        &ssh,
        profile("native", AgentAdapterKind::ClaudeAgentAcp),
        None,
        true,
        1,
    )
    .await;
    let output = strict.run(&[json!({"op": "setup"}), permission()]).await;
    let first = output.values();
    let setup = &first[0]["setup"];
    let cwd = Path::new(setup["cwd"].as_str().unwrap());
    assert!(cwd.is_absolute());
    assert_eq!(
        cwd.parent().unwrap().file_name().unwrap(),
        "rssh-agent-sandbox"
    );
    assert_eq!(setup["cwd_is_empty"], true);
    assert_eq!(setup["meta"]["claudeCode"]["options"]["tools"], json!([]));
    let first_prompt: String = first[0]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|block| block["text"].as_str())
        .filter(|text| !text.starts_with("mock-request "))
        .collect();
    assert!(first_prompt.contains("127.0.0.1"));
    assert!(first_prompt.contains(&ssh.port.to_string()));
    assert!(first_prompt.contains("tester"));
    assert!(first_prompt.to_lowercase().contains("remote"));
    assert_eq!(output.local_blocks, 1);
    let outcome = &first[1]["result"]["outcome"];
    assert!(
        outcome["optionId"] == "reject-once" || outcome["outcome"] == "cancelled",
        "{outcome}"
    );
    let later = strict.run(&[json!({"op": "setup"})]).await.values();
    let later_prompt = later[0]["prompt"].as_array().unwrap();
    assert!(!later_prompt.iter().any(|block| {
        block["text"]
            .as_str()
            .is_some_and(|text| text.contains("127.0.0.1"))
    }));

    let other = Session::start(
        &ssh,
        profile("native", AgentAdapterKind::Custom),
        None,
        true,
        2,
    )
    .await;
    let other_setup = other.run(&[json!({"op": "setup"})]).await.values();
    let other_cwd = Path::new(other_setup[0]["setup"]["cwd"].as_str().unwrap());
    assert_ne!(cwd, other_cwd);
    strict.close().await;
    assert!(!cwd.exists());
    assert!(other_cwd.is_dir());
    other.close().await;
    assert!(!other_cwd.exists());

    let local = tempfile::tempdir().unwrap();
    std::fs::write(local.path().join("local.txt"), "preserve local workspace").unwrap();
    let hybrid = Session::start(
        &ssh,
        profile("native", AgentAdapterKind::ClaudeAgentAcp),
        Some(local.path().to_owned()),
        true,
        3,
    )
    .await;
    let mut sparse_permission = permission();
    sparse_permission["params"]["toolCall"] = json!({"toolCallId": "local-1"});
    hybrid.send(&[
        json!({"op": "setup"}),
        json!({"op": "update", "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "local-1",
            "name": "local_shell",
            "title": "Check the selected workspace",
            "kind": "execute",
            "rawInput": {"command": "echo selected workspace"},
        }}),
        sparse_permission,
    ]);
    let request = hybrid.pending().await;
    assert!(matches!(request.scope, ApprovalScope::Local));
    assert_eq!(request.tool_name, "local_shell");
    assert!(request.description.contains("Check the selected workspace"));
    assert!(
        request
            .description
            .contains(r#""command":"echo selected workspace""#)
    );
    hybrid
        .handle
        .respond_approval(request.request_id, ApprovalDecision::AllowOnce)
        .unwrap();
    let result = hybrid.finish().await.values();
    let actual_cwd = Path::new(result[0]["setup"]["cwd"].as_str().unwrap());
    assert_eq!(
        actual_cwd.canonicalize().unwrap(),
        local.path().canonicalize().unwrap()
    );
    assert_eq!(result[0]["setup"]["cwd_is_empty"], false);
    assert!(result[0]["setup"]["meta"]["claudeCode"].is_null());
    assert_eq!(result[1]["result"]["outcome"]["optionId"], "allow-once");
    hybrid.close().await;
    assert!(local.path().join("local.txt").is_file());
}

#[tokio::test]
async fn cancelling_a_turn_terminates_its_remote_operation_and_drops_late_streaming() {
    let ssh = Loopback::start().await;
    let session = Session::start(
        &ssh,
        profile("native", AgentAdapterKind::Custom),
        None,
        true,
        1,
    )
    .await;
    session.send(&[json!({"op": "cancel"})]);
    loop {
        if let AcpUiEvent::AgentThoughtChunk(chunk) = session.next().await {
            assert_eq!(chunk, "awaiting session/cancel");
            break;
        }
    }
    session.handle.cancel_turn().unwrap();
    let cancelled = session.finish().await;
    assert!(cancelled.stop_reason.to_lowercase().contains("cancel"));
    assert!(cancelled.text.is_empty());

    session.send(&[
        native("terminal/create", json!({"command": "hold_cancel"})),
        terminal_op("terminal/wait_for_exit", 0),
        json!({"op": "cancel"}),
    ]);
    session.remote_approval(ApprovalDecision::AllowOnce).await;
    let channel = ssh.probe.wait_for_exec("hold_cancel").await;
    session.handle.cancel_turn().unwrap();
    let cancelled = session.finish().await;
    assert!(cancelled.stop_reason.to_lowercase().contains("cancel"));
    assert!(cancelled.text.is_empty());
    ssh.probe.wait_for_close(channel).await;
    let response = session
        .run(&[native("fs/read_text_file", json!({"path": "/notes.txt"}))])
        .await
        .values();
    assert_eq!(response[0]["result"]["content"], NOTES);
    session.close().await;
}

#[tokio::test]
async fn only_authenticated_current_mcp_calls_receive_the_transport_closed_error() {
    let ssh = Loopback::start().await;
    let session = Session::start(
        &ssh,
        profile("http", AgentAdapterKind::Custom),
        None,
        true,
        1,
    )
    .await;
    let mut unauthorized = mcp("rssh_exec", json!({"command": "unauthenticated"}));
    unauthorized["auth"] = json!("wrong");
    assert_eq!(
        session.run(&[unauthorized]).await.values()[0]["status"],
        401
    );

    let directory = tempfile::tempdir().unwrap();
    let cancelled_reply = directory.path().join("cancelled.json");
    let mut cancelled = mcp("rssh_exec", json!({"command": "hold_cancelled_mcp"}));
    cancelled["result_path"] = json!(cancelled_reply);
    session.send(&[cancelled]);
    session.remote_approval(ApprovalDecision::AllowOnce).await;
    let cancelled_channel = ssh.probe.wait_for_exec("hold_cancelled_mcp").await;
    session.handle.cancel_turn().unwrap();
    assert_eq!(recorded_reply(&cancelled_reply).await["status"], 409);
    assert!(session.finish().await.text.is_empty());
    ssh.probe.wait_for_close(cancelled_channel).await;

    let disconnected_reply = directory.path().join("disconnected.json");
    let mut disconnected = mcp("rssh_exec", json!({"command": "hold_disconnected_mcp"}));
    disconnected["result_path"] = json!(disconnected_reply);
    session.send(&[disconnected]);
    session.remote_approval(ApprovalDecision::AllowOnce).await;
    ssh.probe.wait_for_exec("hold_disconnected_mcp").await;
    ssh.disconnect();
    ssh.wait_for_disconnect().await;
    // The app can observe pane disconnect and revoke the binding before the
    // MCP handler wakes up.
    session.handle.invalidate_and_close();
    assert_eq!(
        recorded_reply(&disconnected_reply).await,
        json!({
            "status": 200,
            "body": {
                "jsonrpc": "2.0", "id": 1,
                "result": {
                    "content": [{"type": "text", "text": "SSH transport closed"}],
                    "isError": true
                }
            }
        })
    );
    session.close().await;
}

#[tokio::test]
async fn native_acp_attempts_the_transport_closed_reply_before_shutdown() {
    let ssh = Loopback::start().await;
    let session = Session::start(
        &ssh,
        profile("native", AgentAdapterKind::Custom),
        None,
        true,
        1,
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let reply = directory.path().join("native.json");
    let mut call = native("terminal/create", json!({"command": "hold_exec_reply"}));
    call["result_path"] = json!(reply);
    session.send(&[call]);
    session.remote_approval(ApprovalDecision::AllowOnce).await;
    ssh.probe.wait_for_exec("hold_exec_reply").await;
    ssh.disconnect();
    ssh.wait_for_disconnect().await;
    session.handle.invalidate_and_close();
    let reply = recorded_reply(&reply).await;
    assert_eq!(reply["error"]["code"], -32000);
    assert_eq!(reply["error"]["message"], "SSH transport closed");
    assert!(reply["error"]["data"].is_null());
    session.close().await;
}

async fn recorded_reply(path: &Path) -> Value {
    timeout(WAIT, async {
        loop {
            if let Ok(bytes) = tokio::fs::read(path).await
                && let Ok(reply) = serde_json::from_slice(&bytes)
            {
                return reply;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("mock agent did not receive a reply before shutdown")
}

#[tokio::test]
async fn invalidation_retires_pending_approvals_and_endpoints_on_reconnect_and_drop() {
    let ssh = Loopback::start().await;
    let session = Session::start(
        &ssh,
        profile("http", AgentAdapterKind::Custom),
        None,
        false,
        1,
    )
    .await;
    let setup = session.run(&[json!({"op": "setup"})]).await.values();
    let url = setup[0]["setup"]["url"].as_str().unwrap();

    let enclosing = Session::start(
        &ssh,
        profile("http", AgentAdapterKind::Custom),
        None,
        true,
        2,
    )
    .await;
    let enclosing_setup = enclosing.run(&[json!({"op": "setup"})]).await.values();
    let mut cross_service = mcp("rssh_stat", json!({"path": "/notes.txt"}));
    cross_service["alternate_url"] = enclosing_setup[0]["setup"]["url"].clone();
    assert_eq!(
        session.run(&[cross_service]).await.values()[0]["status"],
        401
    );

    for (name, args) in [
        ("rssh_read_file", json!({"path": "/notes.txt"})),
        ("rssh_list_dir", json!({"path": "/"})),
        (
            "rssh_terminal_snapshot",
            json!({"scope": "selection", "max_lines": 2}),
        ),
    ] {
        session.send(&[mcp(name, args)]);
        let approval = session.pending().await;
        assert_eq!(approval.tool_name, name);
        session
            .handle
            .respond_approval(approval.request_id, ApprovalDecision::Deny)
            .unwrap();
        assert!(mcp_failed(&session.finish().await.values()[0]));
    }
    session.send(&[mcp("rssh_stat", json!({"path": "/notes.txt"}))]);
    let old = session.pending().await;
    assert!(matches!(old.scope, ApprovalScope::Remote { .. }));
    assert_eq!(ssh.probe.sftp_requests.load(Ordering::Relaxed), 0);
    session.handle.invalidate_and_close();
    assert!(
        session
            .handle
            .respond_approval(old.request_id, ApprovalDecision::AllowOnce)
            .is_err()
    );
    session.close().await;
    assert_eq!(ssh.probe.sftp_requests.load(Ordering::Relaxed), 0);
    assert!(TcpStream::connect(http_authority(url)).await.is_err());

    enclosing.send(&[mcp("rssh_exec", json!({"command": "hold_disconnect"}))]);
    enclosing
        .remote_approval(ApprovalDecision::AllowForSession)
        .await;
    ssh.probe.wait_for_exec("hold_disconnect").await;
    ssh.disconnect();
    ssh.wait_for_disconnect().await;
    enclosing.close().await;

    let replacement = Loopback::start().await;
    let next = Session::start(
        &replacement,
        profile("http", AgentAdapterKind::Custom),
        None,
        true,
        3,
    )
    .await;
    let setup = next.run(&[json!({"op": "setup"})]).await.values();
    let new_cwd = Path::new(setup[0]["setup"]["cwd"].as_str().unwrap());
    let new_url = setup[0]["setup"]["url"].as_str().unwrap();
    next.send(&[mcp("rssh_exec", json!({"command": "hold_drop"}))]);
    let request = next.pending().await;
    assert_ne!(request.binding, old.binding);
    assert!(
        next.handle
            .respond_approval(old.request_id, ApprovalDecision::AllowOnce)
            .is_err()
    );
    next.handle
        .respond_approval(request.request_id, ApprovalDecision::AllowOnce)
        .unwrap();
    let channel = replacement.probe.wait_for_exec("hold_drop").await;
    let events = next.events.clone();
    drop(next);
    timeout(WAIT, async { while events.recv().await.is_ok() {} })
        .await
        .expect("drop closed ACP session");
    replacement.probe.wait_for_close(channel).await;
    assert!(!new_cwd.exists());
    assert!(TcpStream::connect(http_authority(new_url)).await.is_err());
}

fn http_authority(url: &str) -> &str {
    url.strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap()
        .0
}

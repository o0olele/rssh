use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui_kit::{Context, Keystroke, Window};
use rssh_acp::{
    AcpSessionConfig, AcpSessionHandle, AcpSessionState, AcpUiEvent, ApprovalDecision,
    ApprovalRequest, ContentBlock, SessionBinding, SessionModelCatalog, TargetBinding,
    TerminalBridge, TerminalSnapshotResult, TerminalSnapshotScope, ToolCallStatus,
};
use rssh_config::diagnostics::{
    self, AgentDiagnosticEvent, AgentDiagnosticSource, AgentDiagnosticStatus, DiagnosticEvent,
};
use rssh_config::{AgentIsolationMode, AgentProfile, KeyringCredentialStore};
use rssh_ssh::{SshTransport, TransportDiagnostics};
use rssh_terminal::{TerminalEngine, format_paste};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::{AppPane, AppView, dialogs::resolve_agent_secret_env, layout::PaneId, runtime};

const MAX_SNAPSHOT_BYTES: usize = 64 * 1024;

pub(crate) fn is_agent_drawer_shortcut(key: &Keystroke) -> bool {
    let modifiers = key.modifiers;
    modifiers.control
        && modifiers.shift
        && modifiers.number_of_modifiers() == 2
        && key.key.eq_ignore_ascii_case("a")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentContextKind {
    Selection,
    Visible,
    Recent,
}

impl AgentContextKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Selection => "Selection",
            Self::Visible => "Viewport",
            Self::Recent => "Recent 100 lines",
        }
    }

    fn scope(self) -> TerminalSnapshotScope {
        match self {
            Self::Selection => TerminalSnapshotScope::Selection,
            Self::Visible => TerminalSnapshotScope::Visible,
            Self::Recent => TerminalSnapshotScope::Recent,
        }
    }
}

pub(crate) struct AgentContextChip {
    pub(crate) kind: AgentContextKind,
    pub(crate) source: TargetBinding,
    text: String,
}

impl AgentContextChip {
    fn assemble(chips: &[Self], target: &TargetBinding) -> Result<Vec<ContentBlock>, &'static str> {
        if chips.iter().any(|chip| &chip.source != target) {
            return Err("Terminal context belongs to a previous connection.");
        }
        Ok(chips
            .iter()
            .map(|chip| {
                ContentBlock::from(format!(
                    "{} from {} ({}@{}:{}, pane {})\n{}",
                    chip.kind.label(),
                    chip.source.host_label,
                    chip.source.username,
                    chip.source.host,
                    chip.source.port,
                    chip.source.pane_id,
                    chip.text
                ))
            })
            .collect())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApprovalStatus {
    Pending,
    Decided(ApprovalDecision),
    Expired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StageStatus {
    Pending,
    Filled,
    Ignored,
    Expired,
}

pub(crate) enum AgentEntry {
    User {
        text: String,
        contexts: Vec<AgentContextKind>,
    },
    Message(String),
    Thought(String),
    Tool {
        id: String,
        title: String,
        status: Option<ToolCallStatus>,
    },
    Approval {
        request: ApprovalRequest,
        status: ApprovalStatus,
    },
    LocalBlocked {
        tool_name: String,
        reason: String,
    },
    Staged {
        command: String,
        reason: Option<String>,
        binding: SessionBinding,
        status: StageStatus,
    },
}

struct AgentRun {
    diagnostics: AgentRunDiagnostics,
    reported_phase: Option<AgentDiagnosticStatus>,
    bridge: Arc<PaneTerminalBridge>,
    handle: Option<AcpSessionHandle>,
}

#[derive(Clone)]
struct AgentRunDiagnostics {
    transport_id: u64,
    transport: Option<TransportDiagnostics>,
    pane_generation: u64,
    agent_run_id: u64,
}

impl AgentRunDiagnostics {
    fn event(&self, status: AgentDiagnosticStatus) -> DiagnosticEvent {
        DiagnosticEvent::Agent(AgentDiagnosticEvent {
            transport_id: self.transport_id,
            transport_elapsed_ms: self
                .transport
                .as_ref()
                .map(TransportDiagnostics::elapsed_ms),
            pane_generation: self.pane_generation,
            agent_run_id: self.agent_run_id,
            source: AgentDiagnosticSource::AgentSession,
            status,
        })
    }

    async fn closed_after(self, cleanup: impl Future<Output = ()>) -> DiagnosticEvent {
        cleanup.await;
        self.event(AgentDiagnosticStatus::Closed)
    }
}

pub(crate) struct AgentSession {
    pub(crate) open: bool,
    pub(crate) profile_id: Option<Uuid>,
    pub(crate) state: AcpSessionState,
    pub(crate) isolation: AgentIsolationMode,
    pub(crate) model_catalog: Option<SessionModelCatalog>,
    pub(crate) entries: Vec<AgentEntry>,
    pub(crate) chips: Vec<AgentContextChip>,
    pub(crate) stderr: String,
    pub(crate) errors: Vec<String>,
    discovered_models: HashMap<Uuid, SessionModelCatalog>,
    run: Option<AgentRun>,
    transport_diagnostics: Option<TransportDiagnostics>,
    closing: Vec<JoinHandle<()>>,
    turn_start: usize,
}

impl Default for AgentSession {
    fn default() -> Self {
        Self {
            open: false,
            profile_id: None,
            state: AcpSessionState::Closed,
            isolation: AgentIsolationMode::StrictRemote,
            model_catalog: None,
            entries: Vec::new(),
            chips: Vec::new(),
            stderr: String::new(),
            errors: Vec::new(),
            discovered_models: HashMap::new(),
            run: None,
            transport_diagnostics: None,
            closing: Vec::new(),
            turn_start: 0,
        }
    }
}

impl AgentSession {
    pub(crate) fn target(&self) -> Option<&TargetBinding> {
        self.run.as_ref().map(|run| &run.bridge.target)
    }

    pub(crate) fn transport_diagnostics(&self) -> Option<&TransportDiagnostics> {
        self.transport_diagnostics.as_ref()
    }

    pub(crate) fn discovered_models(&self, profile_id: Uuid) -> Option<&SessionModelCatalog> {
        self.discovered_models.get(&profile_id)
    }

    #[cfg(all(test, target_os = "windows"))]
    pub(crate) fn publish_models_for_test(&mut self, catalog: SessionModelCatalog) {
        self.apply(AcpUiEvent::ModelsUpdated(catalog));
    }

    pub(crate) fn forget_discovered_models(&mut self, profile_id: Uuid) {
        self.discovered_models.remove(&profile_id);
    }

    fn handle(&self) -> Option<&AcpSessionHandle> {
        self.run.as_ref()?.handle.as_ref()
    }

    fn is_current_run(&self, id: u64) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| run.diagnostics.agent_run_id == id)
    }

    fn close(&mut self) {
        if let Some(run) = self.run.take() {
            run.bridge.live.store(false, Ordering::Release);
            let run_diagnostics = run.diagnostics;
            if let Some(handle) = run.handle {
                handle.invalidate_and_close();
                self.closing.retain(|task| !task.is_finished());
                self.closing.push(runtime().spawn(async move {
                    diagnostics::record(run_diagnostics.closed_after(handle.wait_closed()).await);
                }));
            } else {
                diagnostics::record(run_diagnostics.event(AgentDiagnosticStatus::Closed));
            }
        }
        self.state = AcpSessionState::Closed;
        self.isolation = AgentIsolationMode::StrictRemote;
        self.model_catalog = None;
        self.chips.clear();
        self.expire_cards();
    }

    fn diagnostic_phase(&self) -> AgentDiagnosticStatus {
        match self.state {
            AcpSessionState::Starting => AgentDiagnosticStatus::Starting,
            AcpSessionState::Ready => AgentDiagnosticStatus::Idle,
            AcpSessionState::Cancelling => AgentDiagnosticStatus::Cancelling,
            AcpSessionState::Closed => AgentDiagnosticStatus::Closed,
            AcpSessionState::Running => {
                let turn_entries = &self.entries[self.turn_start..];
                if turn_entries.iter().any(|entry| {
                    matches!(
                        entry,
                        AgentEntry::Approval {
                            status: ApprovalStatus::Pending,
                            ..
                        }
                    )
                }) {
                    AgentDiagnosticStatus::WaitingApproval
                } else if turn_entries.iter().any(|entry| {
                    matches!(
                        entry,
                        AgentEntry::Tool {
                            status: Some(ToolCallStatus::InProgress),
                            ..
                        }
                    )
                }) {
                    AgentDiagnosticStatus::RunningTool
                } else {
                    AgentDiagnosticStatus::WaitingModel
                }
            }
        }
    }

    fn report_diagnostic_phase(&mut self) {
        let phase = self.diagnostic_phase();
        if let Some(run) = &mut self.run
            && run.reported_phase != Some(phase)
        {
            run.reported_phase = Some(phase);
            diagnostics::record(run.diagnostics.event(phase));
        }
    }

    fn expire_cards(&mut self) {
        for entry in &mut self.entries {
            match entry {
                AgentEntry::Approval { status, .. } if *status == ApprovalStatus::Pending => {
                    *status = ApprovalStatus::Expired;
                }
                AgentEntry::Staged {
                    command,
                    reason,
                    status,
                    ..
                } if *status == StageStatus::Pending => {
                    command.clear();
                    *reason = None;
                    *status = StageStatus::Expired;
                }
                _ => {}
            }
        }
    }

    fn invalidate_for_pane(&mut self, pane: PaneId) -> bool {
        if self.target().is_some_and(|target| target.pane_id == pane.0) {
            return self.invalidate_if_target_changed(None);
        }
        false
    }

    fn invalidate_if_target_changed(&mut self, current: Option<&TargetBinding>) -> bool {
        if self.target().is_some_and(|target| Some(target) != current) {
            self.close();
            true
        } else {
            false
        }
    }

    fn add_chip(&mut self, chip: AgentContextChip) {
        self.chips.retain(|old| old.kind != chip.kind);
        self.chips.push(chip);
    }

    fn remove_chip(&mut self, index: usize) -> bool {
        if index >= self.chips.len() {
            return false;
        }
        self.chips.remove(index);
        true
    }

    fn approval_status(&mut self, request_id: u64) -> Option<&mut ApprovalStatus> {
        self.entries.iter_mut().rev().find_map(|entry| match entry {
            AgentEntry::Approval { request, status } if request.request_id == request_id => {
                Some(status)
            }
            _ => None,
        })
    }

    fn accepts(&self, binding: &SessionBinding) -> bool {
        self.handle().and_then(AcpSessionHandle::binding).as_ref() == Some(binding)
    }

    fn apply(&mut self, event: AcpUiEvent) {
        let phase_may_change = matches!(
            &event,
            AcpUiEvent::StateChanged(_)
                | AcpUiEvent::ToolCallUpdated { .. }
                | AcpUiEvent::ApprovalRequested(_)
                | AcpUiEvent::ApprovalResolved { .. }
        );
        match event {
            AcpUiEvent::StateChanged(state) => self.state = state,
            AcpUiEvent::ModelsUpdated(catalog) => {
                self.model_catalog =
                    if catalog.current_value.is_empty() && catalog.options.is_empty() {
                        None
                    } else {
                        if let Some(id) = self.profile_id {
                            self.discovered_models.insert(id, catalog.clone());
                        }
                        Some(catalog)
                    };
            }
            AcpUiEvent::AgentMessageChunk(text) => match self.entries.last_mut() {
                Some(AgentEntry::Message(message)) => message.push_str(&text),
                _ => self.entries.push(AgentEntry::Message(text)),
            },
            AcpUiEvent::AgentThoughtChunk(text) => match self.entries.last_mut() {
                Some(AgentEntry::Thought(thought)) => thought.push_str(&text),
                _ => self.entries.push(AgentEntry::Thought(text)),
            },
            AcpUiEvent::ToolCallUpdated {
                tool_call_id,
                title,
                status,
            } => {
                let previous = self.entries[self.turn_start..].iter_mut().find(
                    |entry| matches!(entry, AgentEntry::Tool { id, .. } if *id == tool_call_id),
                );
                if let Some(AgentEntry::Tool {
                    title: previous_title,
                    status: previous_status,
                    ..
                }) = previous
                {
                    if let Some(title) = title {
                        *previous_title = title;
                    }
                    if status.is_some() {
                        *previous_status = status;
                    }
                } else {
                    self.entries.push(AgentEntry::Tool {
                        title: title.unwrap_or_else(|| "Tool call".into()),
                        id: tool_call_id,
                        status,
                    });
                }
            }
            AcpUiEvent::ApprovalRequested(request) if self.accepts(&request.binding) => {
                let status = if self.state == AcpSessionState::Cancelling {
                    ApprovalStatus::Expired
                } else {
                    ApprovalStatus::Pending
                };
                self.entries.push(AgentEntry::Approval { request, status });
            }
            AcpUiEvent::ApprovalResolved {
                request_id,
                decision,
            } => {
                if let Some(status @ ApprovalStatus::Pending) = self.approval_status(request_id) {
                    *status = if decision == ApprovalDecision::Deny {
                        ApprovalStatus::Expired
                    } else {
                        ApprovalStatus::Decided(decision)
                    };
                }
            }
            AcpUiEvent::LocalToolBlocked { tool_name, reason } => {
                self.entries
                    .push(AgentEntry::LocalBlocked { tool_name, reason });
            }
            AcpUiEvent::StageCommandReady {
                command,
                reason,
                binding,
            } if self.state != AcpSessionState::Cancelling && self.accepts(&binding) => {
                self.entries.push(AgentEntry::Staged {
                    command,
                    reason,
                    binding,
                    status: StageStatus::Pending,
                });
            }
            AcpUiEvent::DiagnosticStderr(stderr) => self.stderr = stderr,
            AcpUiEvent::Error(error) => self.errors.push(error),
            AcpUiEvent::TurnFinished { .. }
            | AcpUiEvent::ApprovalRequested(_)
            | AcpUiEvent::StageCommandReady { .. } => {}
        }
        if phase_may_change {
            self.report_diagnostic_phase();
        }
    }
}

impl Drop for AgentSession {
    fn drop(&mut self) {
        self.close();
    }
}

struct PaneTerminalBridge {
    target: TargetBinding,
    terminal: TerminalEngine,
    live: AtomicBool,
}

impl PaneTerminalBridge {
    fn new(target: TargetBinding, terminal: TerminalEngine) -> Self {
        Self {
            target,
            terminal,
            live: AtomicBool::new(true),
        }
    }

    fn check(&self) -> Result<(), String> {
        if self.live.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err("This terminal connection has expired.".into())
        }
    }
}

impl TerminalBridge for PaneTerminalBridge {
    fn snapshot(
        &self,
        scope: TerminalSnapshotScope,
        max_lines: usize,
    ) -> Result<TerminalSnapshotResult, String> {
        self.check()?;
        let mut snapshot = terminal_text(&self.terminal, scope, max_lines);
        let summary = self.terminal.context_summary();
        snapshot.summary = Some(format!(
            "{} × {} cells · {} history lines · viewport offset {} · cursor row {}, column {} · selected {}",
            summary.cols,
            summary.rows,
            summary.history_lines,
            summary.display_offset,
            summary.cursor_row + 1,
            summary.cursor_col + 1,
            if summary.has_selection { "yes" } else { "no" },
        ));
        self.check()?;
        Ok(snapshot)
    }

    fn stage_command(
        &self,
        command: String,
        _reason: Option<String>,
        binding: &SessionBinding,
    ) -> Result<(), String> {
        self.check()?;
        if self.target != binding.target {
            return Err("This command is for a previous terminal connection.".into());
        }
        validate_stage_command(&command)
    }
}

fn validate_stage_command(command: &str) -> Result<(), String> {
    if command.trim().is_empty()
        || command
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
    {
        Err("Staged terminal input requires a single line without control characters.".into())
    } else {
        Ok(())
    }
}

fn terminal_text(
    terminal: &TerminalEngine,
    scope: TerminalSnapshotScope,
    max_lines: usize,
) -> TerminalSnapshotResult {
    let text = match scope {
        TerminalSnapshotScope::Visible => terminal.visible_text(),
        TerminalSnapshotScope::Selection => terminal.selected_text().unwrap_or_default(),
        TerminalSnapshotScope::Recent => terminal.recent_lines(max_lines.saturating_add(1)),
    };
    let (start, end) = if max_lines == 0 {
        (0, 0)
    } else if scope == TerminalSnapshotScope::Recent {
        let oldest = text
            .rmatch_indices('\n')
            .nth(max_lines - 1)
            .map_or(0, |(index, _)| index + 1);
        (
            text.ceil_char_boundary(oldest.max(text.len().saturating_sub(MAX_SNAPSHOT_BYTES))),
            text.len(),
        )
    } else {
        let end = text
            .match_indices('\n')
            .nth(max_lines - 1)
            .map_or(text.len(), |(index, _)| index);
        (0, text.floor_char_boundary(end.min(MAX_SNAPSHOT_BYTES)))
    };
    TerminalSnapshotResult {
        truncated: start != 0 || end < text.len(),
        text: text[start..end].to_owned(),
        summary: None,
    }
}

impl AppPane {
    fn agent_binding(&self, id: PaneId, transport: &SshTransport) -> TargetBinding {
        TargetBinding {
            pane_id: id.0,
            generation: self.generation,
            ssh_session_id: format!("{:?}", transport.id()),
            host_label: self.profile.name.clone(),
            host: self.profile.host.clone(),
            port: self.profile.port,
            username: self.profile.username.clone(),
        }
    }
}

impl AppView {
    fn agent_binding_for(&self, id: PaneId) -> Option<TargetBinding> {
        let pane = self.panes.get(&id)?;
        Some(pane.agent_binding(id, pane.session.transport()?))
    }

    pub(crate) fn active_agent_target(&self) -> Option<TargetBinding> {
        self.agent_binding_for(self.active_pane()?)
    }

    pub(crate) fn agent_target(&self) -> Option<TargetBinding> {
        if let Some(target) = self.agent.target() {
            self.agent_binding_for(PaneId(target.pane_id))
                .filter(|current| current == target)
        } else {
            self.active_agent_target()
        }
    }

    pub(crate) fn agent_profile(&self) -> Option<&AgentProfile> {
        self.agent
            .profile_id
            .and_then(|id| self.agent_profiles.iter().find(|profile| profile.id == id))
            .or_else(|| {
                self.settings
                    .resolve_default_agent_profile(&self.agent_profiles)
            })
    }

    pub(crate) fn invalidate_agent_session(&mut self) {
        self.agent.close();
        self.agent_drawer_ui.invalidate();
    }

    pub(crate) fn invalidate_agent_for_pane(&mut self, id: PaneId) {
        if self.agent.invalidate_for_pane(id) {
            self.agent_drawer_ui.invalidate();
        }
    }

    pub(crate) fn close_agent_on_quit(&mut self) -> impl Future<Output = ()> + use<> {
        self.invalidate_agent_session();
        let closing = std::mem::take(&mut self.agent.closing);
        async move {
            for task in closing {
                let _ = task.await;
            }
        }
    }

    fn revalidate_agent_session(&mut self) -> bool {
        let current = self
            .agent
            .target()
            .and_then(|target| self.agent_binding_for(PaneId(target.pane_id)));
        if self.agent.invalidate_if_target_changed(current.as_ref()) {
            self.agent_drawer_ui.invalidate();
            return false;
        }
        self.agent.target().is_some()
    }

    pub(crate) fn select_agent_profile(
        &mut self,
        id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.agent_profile().is_some_and(|profile| profile.id == id)
            || !self.agent_profiles.iter().any(|profile| profile.id == id)
        {
            return;
        }
        self.agent.profile_id = Some(id);
        self.start_agent_session(AgentIsolationMode::StrictRemote, None, window, cx);
    }

    pub(crate) fn select_model(&mut self, value: String, cx: &mut Context<Self>) {
        self.agent_drawer_ui.close_model_picker();
        cx.notify();
        if self.revalidate_agent_session() && self.agent.state != AcpSessionState::Ready {
            self.show_toast(
                "Wait for the agent to finish before switching models.".into(),
                None,
                cx,
            );
            return;
        }
        let (Some(catalog), Some(handle)) =
            (self.agent.model_catalog.as_ref(), self.agent.handle())
        else {
            self.show_toast(
                "Agent models are unavailable for this session.".into(),
                None,
                cx,
            );
            return;
        };
        if catalog.current_value != value
            && let Err(error) = handle.set_model(value)
        {
            self.show_toast(format!("Could not switch agent model. {error}"), None, cx);
        }
    }

    pub(crate) fn start_agent_session(
        &mut self,
        isolation: AgentIsolationMode,
        local_dir: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if isolation == AgentIsolationMode::Hybrid
            && !local_dir.as_ref().is_some_and(|path| path.is_absolute())
        {
            self.show_toast(
                "Enter an absolute local directory to unlock Hybrid.".into(),
                None,
                cx,
            );
            return;
        }
        self.invalidate_agent_session();
        self.agent.entries.clear();
        self.agent.errors.clear();
        self.agent.stderr.clear();
        self.agent.turn_start = 0;
        self.agent.transport_diagnostics = None;
        self.agent_drawer_ui.reset_session(window, cx);
        cx.notify();

        let Some(target) = self.active_agent_target() else {
            return;
        };
        let Some(profile) = self.agent_profile().cloned() else {
            self.agent
                .errors
                .push("Add a profile in Settings → Agents.".into());
            return;
        };
        let pane = &self.panes[&PaneId(target.pane_id)];
        let transport = pane.session.transport().unwrap().clone();
        let bridge = Arc::new(PaneTerminalBridge::new(
            target.clone(),
            pane.session.terminal.lock().clone(),
        ));
        let id = self.next_id();
        let transport_diagnostics = transport.diagnostics();
        let transport_id = transport_diagnostics.id().get();
        self.agent.profile_id = Some(profile.id);
        self.agent.isolation = isolation;
        self.agent.state = AcpSessionState::Starting;
        self.agent.transport_diagnostics = Some(transport_diagnostics.clone());
        self.agent.run = Some(AgentRun {
            diagnostics: AgentRunDiagnostics {
                transport_id,
                transport: Some(transport_diagnostics),
                pane_generation: target.generation,
                agent_run_id: id,
            },
            reported_phase: None,
            bridge: bridge.clone(),
            handle: None,
        });
        self.agent.report_diagnostic_phase();
        let auto_approve_remote_reads = self.settings.agent_auto_approve_remote_reads;

        cx.spawn_in(window, async move |app, cx| {
            let (profile, secrets) = match runtime()
                .spawn_blocking(move || {
                    let keyring = KeyringCredentialStore::new();
                    let secrets = resolve_agent_secret_env(&profile, &keyring);
                    (profile, secrets)
                })
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    let _ = cx.update(|_, cx| {
                        app.update(cx, |app, cx| {
                            app.agent_start_failed(id, error.to_string(), cx);
                        })
                    });
                    return;
                }
            };
            let events = cx
                .update(|_, cx| {
                    app.update(cx, |app, cx| {
                        if !app.agent_run_is_current(id) {
                            return None;
                        }
                        match secrets {
                            Ok(secret_env) => {
                                let _runtime = runtime().enter();
                                let (handle, events) = AcpSessionHandle::start_with_diagnostics(
                                    AcpSessionConfig {
                                        profile,
                                        secret_env,
                                        isolation_mode: isolation,
                                        hybrid_local_cwd: local_dir,
                                        auto_approve_remote_reads,
                                        target,
                                        transport,
                                        terminal_bridge: bridge,
                                    },
                                    id,
                                );
                                app.agent.run.as_mut().unwrap().handle = Some(handle);
                                Some(events)
                            }
                            Err(error) => {
                                app.agent_start_failed(id, error, cx);
                                None
                            }
                        }
                    })
                    .ok()
                    .flatten()
                })
                .ok()
                .flatten();
            let Some(events) = events else {
                return;
            };
            while let Ok(first) = events.recv().await {
                let current = cx
                    .update(|_, cx| {
                        app.update(cx, |app, cx| {
                            if !app.agent_run_is_current(id) {
                                cx.notify();
                                return false;
                            }
                            let batch = std::iter::once(first)
                                .chain(std::iter::from_fn(|| events.try_recv().ok()).take(63));
                            for event in batch {
                                if matches!(
                                    event,
                                    AcpUiEvent::StateChanged(AcpSessionState::Closed)
                                ) {
                                    app.invalidate_agent_session();
                                    break;
                                }
                                if let AcpUiEvent::Error(error) = &event {
                                    app.show_toast(error.clone(), None, cx);
                                }
                                app.agent.apply(event);
                            }
                            if app.agent.state != AcpSessionState::Ready
                                || app
                                    .agent
                                    .model_catalog
                                    .as_ref()
                                    .is_none_or(|catalog| catalog.options.is_empty())
                            {
                                app.agent_drawer_ui.close_model_picker();
                            }
                            app.agent_drawer_ui.follow_timeline();
                            cx.notify();
                            app.agent.run.is_some()
                        })
                        .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if !current {
                    break;
                }
                // Let GPUI handle input and draw between event batches.
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(1))
                    .await;
            }
            let _ = cx.update(|_, cx| {
                app.update(cx, |app, cx| {
                    if app.agent_run_is_current(id) {
                        app.invalidate_agent_session();
                        cx.notify();
                    }
                })
            });
        })
        .detach();
    }

    fn agent_run_is_current(&mut self, id: u64) -> bool {
        self.agent.is_current_run(id) && self.revalidate_agent_session()
    }

    fn agent_start_failed(&mut self, id: u64, error: String, cx: &mut Context<Self>) {
        if self.agent_run_is_current(id) {
            self.invalidate_agent_session();
            self.agent.errors.push(error);
            cx.notify();
        }
    }

    pub(crate) fn agent_context_available(&self, kind: AgentContextKind) -> bool {
        let Some(target) = self.agent_target() else {
            return false;
        };
        if kind == AgentContextKind::Selection {
            self.panes[&PaneId(target.pane_id)]
                .session
                .terminal
                .lock()
                .selected_text()
                .is_some_and(|text| !text.trim().is_empty())
        } else {
            true
        }
    }

    pub(crate) fn add_agent_context(&mut self, kind: AgentContextKind, cx: &mut Context<Self>) {
        let Some(source) = self.agent_target() else {
            self.show_toast("Connect a terminal to attach its context.".into(), None, cx);
            return;
        };
        let terminal = self.panes[&PaneId(source.pane_id)].session.terminal.lock();
        let lines = if kind == AgentContextKind::Recent {
            100
        } else {
            usize::MAX
        };
        let snapshot = terminal_text(&terminal, kind.scope(), lines);
        drop(terminal);
        if snapshot.text.trim().is_empty() {
            self.show_toast(format!("{} has no text to attach.", kind.label()), None, cx);
            return;
        }
        let text = if snapshot.truncated {
            format!("{}\n[Terminal context truncated]", snapshot.text)
        } else {
            snapshot.text
        };
        self.agent.add_chip(AgentContextChip { kind, source, text });
        cx.notify();
    }

    pub(crate) fn remove_agent_context(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.agent.remove_chip(index) {
            cx.notify();
        }
    }

    pub(crate) fn submit_agent_prompt(&mut self, text: String, cx: &mut Context<Self>) -> bool {
        if text.trim().is_empty()
            || !self.revalidate_agent_session()
            || self.agent.state != AcpSessionState::Ready
        {
            return false;
        }
        let target = self.agent.target().unwrap();
        let blocks = match AgentContextChip::assemble(&self.agent.chips, target) {
            Ok(blocks) => blocks,
            Err(error) => {
                self.agent.chips.clear();
                self.show_toast(error.into(), None, cx);
                return false;
            }
        };
        let Some(handle) = self.agent.handle() else {
            return false;
        };
        if let Err(error) = handle.send_prompt(text.clone(), blocks) {
            self.show_toast(error.to_string(), None, cx);
            return false;
        }
        let contexts = self.agent.chips.drain(..).map(|chip| chip.kind).collect();
        self.agent.entries.push(AgentEntry::User { text, contexts });
        self.agent.turn_start = self.agent.entries.len();
        self.agent.state = AcpSessionState::Running;
        self.agent.report_diagnostic_phase();
        self.agent_drawer_ui.close_model_picker();
        self.agent_drawer_ui.follow_timeline();
        cx.notify();
        true
    }

    pub(crate) fn cancel_agent_turn(&mut self, cx: &mut Context<Self>) -> bool {
        match self.agent.state {
            AcpSessionState::Starting => {
                if let Some(handle) = self.agent.handle() {
                    let _ = handle.cancel_turn();
                }
                self.invalidate_agent_session();
            }
            AcpSessionState::Running => {
                if let Some(handle) = self.agent.handle() {
                    match handle.cancel_turn() {
                        Ok(()) => {
                            self.agent.state = AcpSessionState::Cancelling;
                            self.agent.expire_cards();
                            self.agent.report_diagnostic_phase();
                        }
                        Err(error) => self.show_toast(error.to_string(), None, cx),
                    }
                }
            }
            AcpSessionState::Cancelling => {}
            _ => return false,
        }
        cx.notify();
        true
    }

    pub(crate) fn respond_agent_approval(
        &mut self,
        request_id: u64,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        if !self.revalidate_agent_session()
            || self.agent.approval_status(request_id).map(|status| *status)
                != Some(ApprovalStatus::Pending)
        {
            cx.notify();
            return;
        }
        let result = self
            .agent
            .handle()
            .map(|handle| handle.respond_approval(request_id, decision));
        let status = match result {
            Some(Ok(())) => ApprovalStatus::Decided(decision),
            _ => ApprovalStatus::Expired,
        };
        *self.agent.approval_status(request_id).unwrap() = status;
        self.agent.report_diagnostic_phase();
        cx.notify();
    }

    pub(crate) fn handle_agent_stage(
        &mut self,
        index: usize,
        expected: &SessionBinding,
        fill: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.revalidate_agent_session() {
            cx.notify();
            return;
        }
        let accepts = self.agent.accepts(expected);
        let Some(AgentEntry::Staged {
            command,
            reason,
            binding,
            status,
        }) = self.agent.entries.get_mut(index)
        else {
            return;
        };
        if binding != expected || *status != StageStatus::Pending {
            return;
        }
        if !accepts {
            command.clear();
            *reason = None;
            *status = StageStatus::Expired;
        } else if !fill {
            *status = StageStatus::Ignored;
        } else {
            let id = PaneId(binding.target.pane_id);
            let pane = &self.panes[&id];
            if let Err(error) = validate_stage_command(command) {
                self.show_toast(error, None, cx);
                return;
            }
            let bracketed = pane.session.terminal.lock().is_bracketed_paste_enabled();
            if !pane.session.send_input(format_paste(command, bracketed)) {
                self.show_toast("Terminal input is currently unavailable.".into(), None, cx);
                return;
            }
            pane.session.terminal.lock().scroll_to_bottom();
            *status = StageStatus::Filled;
            if let Some(tab) = self.tab_containing(id) {
                self.tabs[tab].focus_pane(id);
                self.panes[&id]
                    .view
                    .update(cx, |pane, cx| pane.close_search(window, cx));
                self.select_tab(tab, window, cx);
            }
            self.show_toast(
                "Review the command in the terminal, then press Enter to run it.".into(),
                None,
                cx,
            );
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::Modifiers;
    use rssh_acp::{ApprovalScope, ModelOption};
    use rssh_terminal::SelectionType;

    use super::*;

    fn target(generation: u64) -> TargetBinding {
        TargetBinding {
            pane_id: 7,
            generation,
            ssh_session_id: "ssh-1".into(),
            host_label: "Build host".into(),
            host: "host".into(),
            port: 22,
            username: "user".into(),
        }
    }

    fn chip(kind: AgentContextKind, text: &str) -> AgentContextChip {
        AgentContextChip {
            kind,
            source: target(1),
            text: text.into(),
        }
    }

    fn model_catalog(current_value: &str) -> SessionModelCatalog {
        SessionModelCatalog {
            config_id: "model".into(),
            current_value: current_value.into(),
            options: [("standard", "Standard"), ("reasoner", "Reasoner")]
                .into_iter()
                .map(|(value, label)| ModelOption {
                    value: value.into(),
                    label: label.into(),
                    group: Some("DeepSeek".into()),
                    description: None,
                })
                .collect(),
        }
    }

    fn test_run(id: u64, bridge: Arc<PaneTerminalBridge>) -> AgentRun {
        AgentRun {
            diagnostics: AgentRunDiagnostics {
                transport_id: 10 + id,
                transport: None,
                pane_generation: bridge.target.generation,
                agent_run_id: id,
            },
            reported_phase: None,
            bridge,
            handle: None,
        }
    }

    #[cfg(target_os = "windows")]
    impl AgentSession {
        pub(crate) fn bind_for_test(&mut self, target: TargetBinding, terminal: TerminalEngine) {
            self.open = true;
            self.state = AcpSessionState::Ready;
            self.run = Some(test_run(
                1,
                Arc::new(PaneTerminalBridge::new(target, terminal)),
            ));
        }
    }

    #[test]
    fn confirmed_model_changes_keep_the_bound_run_history_and_approval() {
        let bridge = Arc::new(PaneTerminalBridge::new(
            target(1),
            TerminalEngine::new(80, 24),
        ));
        let id = Uuid::new_v4();
        let mut agent = AgentSession::default();
        agent.profile_id = Some(id);
        agent.state = AcpSessionState::Ready;
        agent.run = Some(test_run(7, bridge.clone()));
        let binding = SessionBinding {
            target: bridge.target.clone(),
            agent_session_id: "agent-1".into(),
        };
        agent.entries.extend([
            AgentEntry::Message("Previous response".into()),
            AgentEntry::Approval {
                request: ApprovalRequest {
                    request_id: 1,
                    binding: binding.clone(),
                    scope: ApprovalScope::Remote {
                        host_label: "user@host".into(),
                    },
                    tool_name: "rssh_exec".into(),
                    description: "Run a command".into(),
                },
                status: ApprovalStatus::Decided(ApprovalDecision::AllowForSession),
            },
        ]);

        let initial = model_catalog("standard");
        agent.apply(AcpUiEvent::ModelsUpdated(initial.clone()));
        assert_eq!(agent.model_catalog.as_ref(), Some(&initial));
        assert_eq!(agent.discovered_models(id), Some(&initial));
        assert!(agent.discovered_models(Uuid::new_v4()).is_none());

        let changed = model_catalog("reasoner");
        agent.apply(AcpUiEvent::ModelsUpdated(changed.clone()));
        assert_eq!(agent.model_catalog.as_ref(), Some(&changed));
        assert_eq!(agent.discovered_models(id), Some(&changed));
        assert_eq!(agent.state, AcpSessionState::Ready);
        assert!(agent.is_current_run(7));
        assert_eq!(agent.target(), Some(&binding.target));
        assert!(Arc::ptr_eq(&agent.run.as_ref().unwrap().bridge, &bridge));
        assert!(
            matches!(&agent.entries[0], AgentEntry::Message(text) if text == "Previous response")
        );
        assert!(matches!(
            &agent.entries[1],
            AgentEntry::Approval { request, status }
                if request.binding == binding && *status == ApprovalStatus::Decided(ApprovalDecision::AllowForSession)
        ));

        agent.apply(AcpUiEvent::Error(
            "Agent rejected the selected model".into(),
        ));
        assert_eq!(agent.model_catalog.as_ref(), Some(&changed));
        assert_eq!(agent.errors, ["Agent rejected the selected model"]);

        agent.apply(AcpUiEvent::ModelsUpdated(SessionModelCatalog {
            config_id: changed.config_id.clone(),
            current_value: String::new(),
            options: Vec::new(),
        }));
        assert!(agent.model_catalog.is_none());
        assert_eq!(agent.discovered_models(id), Some(&changed));
    }

    #[test]
    fn running_phase_tracks_current_turn_tool_and_approval_states() {
        let mut agent = AgentSession::default();
        agent.apply(AcpUiEvent::StateChanged(AcpSessionState::Ready));
        assert_eq!(agent.diagnostic_phase(), AgentDiagnosticStatus::Idle);

        agent.entries.push(AgentEntry::Tool {
            id: "previous".into(),
            title: "Previous tool".into(),
            status: Some(ToolCallStatus::InProgress),
        });
        agent.turn_start = agent.entries.len();
        agent.apply(AcpUiEvent::StateChanged(AcpSessionState::Running));
        assert_eq!(
            agent.diagnostic_phase(),
            AgentDiagnosticStatus::WaitingModel
        );

        agent.apply(AcpUiEvent::ToolCallUpdated {
            tool_call_id: "current".into(),
            title: Some("Current tool".into()),
            status: Some(ToolCallStatus::InProgress),
        });
        assert_eq!(agent.diagnostic_phase(), AgentDiagnosticStatus::RunningTool);

        agent.entries.push(AgentEntry::Approval {
            request: ApprovalRequest {
                request_id: 1,
                binding: SessionBinding {
                    target: target(1),
                    agent_session_id: "agent-1".into(),
                },
                scope: ApprovalScope::Local,
                tool_name: "Current tool".into(),
                description: "Approve the current tool".into(),
            },
            status: ApprovalStatus::Pending,
        });
        assert_eq!(
            agent.diagnostic_phase(),
            AgentDiagnosticStatus::WaitingApproval
        );

        agent.apply(AcpUiEvent::ApprovalResolved {
            request_id: 1,
            decision: ApprovalDecision::AllowOnce,
        });
        assert_eq!(agent.diagnostic_phase(), AgentDiagnosticStatus::RunningTool);

        agent.apply(AcpUiEvent::ToolCallUpdated {
            tool_call_id: "current".into(),
            title: None,
            status: Some(ToolCallStatus::Completed),
        });
        assert_eq!(
            agent.diagnostic_phase(),
            AgentDiagnosticStatus::WaitingModel
        );
    }

    #[tokio::test]
    async fn delayed_cleanup_keeps_closed_run_ids_and_the_new_ui_state() {
        let mut agent = AgentSession::default();
        let old_bridge = Arc::new(PaneTerminalBridge::new(
            target(21),
            TerminalEngine::new(80, 24),
        ));
        let old_run = test_run(41, old_bridge);
        let old_diagnostics = old_run.diagnostics.clone();
        agent.run = Some(old_run);
        let (finish, cleanup) = tokio::sync::oneshot::channel();
        let delayed = tokio::spawn(old_diagnostics.closed_after(async { cleanup.await.unwrap() }));

        agent.close();
        let new_bridge = Arc::new(PaneTerminalBridge::new(
            target(22),
            TerminalEngine::new(80, 24),
        ));
        agent.run = Some(test_run(42, new_bridge));
        agent.apply(AcpUiEvent::StateChanged(AcpSessionState::Ready));
        agent.apply(AcpUiEvent::AgentMessageChunk("New run".into()));
        assert!(!delayed.is_finished());
        finish.send(()).unwrap();

        let DiagnosticEvent::Agent(event) = delayed.await.unwrap() else {
            panic!("expected an Agent cleanup event");
        };
        assert_eq!(
            (
                event.transport_id,
                event.pane_generation,
                event.agent_run_id
            ),
            (51, 21, 41)
        );
        assert!(matches!(event.source, AgentDiagnosticSource::AgentSession));
        assert_eq!(event.transport_elapsed_ms, None);
        assert_eq!(event.status, AgentDiagnosticStatus::Closed);
        assert!(!agent.is_current_run(event.agent_run_id));
        assert!(agent.is_current_run(42));
        assert_eq!(agent.state, AcpSessionState::Ready);
        assert!(matches!(&agent.entries[..], [AgentEntry::Message(text)] if text == "New run"));
    }

    #[test]
    fn drawer_shortcut_requires_control_shift_a() {
        let shortcut = Keystroke {
            key: "a".into(),
            key_char: None,
            modifiers: Modifiers {
                control: true,
                shift: true,
                ..Default::default()
            },
        };
        assert!(is_agent_drawer_shortcut(&shortcut));
        let mut key = shortcut.clone();
        key.key = "A".into();
        assert!(is_agent_drawer_shortcut(&key));
        key.modifiers.alt = true;
        assert!(!is_agent_drawer_shortcut(&key));
        let mut key = shortcut;
        key.modifiers.shift = false;
        assert!(!is_agent_drawer_shortcut(&key));
    }

    #[test]
    fn context_chips_replace_remove_and_keep_their_source_in_prompts() {
        let mut agent = AgentSession::default();
        agent.add_chip(chip(AgentContextKind::Selection, "first selection"));
        agent.add_chip(chip(AgentContextKind::Visible, "the screen"));
        agent.add_chip(chip(AgentContextKind::Selection, "new selection"));
        assert_eq!(agent.chips.len(), 2);
        assert!(agent.remove_chip(0));
        assert!(!agent.remove_chip(1));
        agent.add_chip(chip(AgentContextKind::Recent, "recent output"));
        assert_eq!(
            AgentContextChip::assemble(&agent.chips, &target(1)).unwrap(),
            [
                ContentBlock::from(
                    "Selection from Build host (user@host:22, pane 7)\nnew selection"
                ),
                ContentBlock::from(
                    "Recent 100 lines from Build host (user@host:22, pane 7)\nrecent output"
                ),
            ]
        );
        assert!(AgentContextChip::assemble(&agent.chips, &target(2)).is_err());
    }

    #[test]
    fn closing_pane_or_changing_generation_expires_cards_and_revokes_the_bridge() {
        for change_generation in [false, true] {
            let target = target(1);
            let bridge = Arc::new(PaneTerminalBridge::new(
                target.clone(),
                TerminalEngine::new(80, 24),
            ));
            let binding = SessionBinding {
                target,
                agent_session_id: "agent-1".into(),
            };
            let mut agent = AgentSession::default();
            agent.run = Some(test_run(1, bridge.clone()));
            agent.state = AcpSessionState::Running;
            agent.isolation = AgentIsolationMode::Hybrid;
            let profile_id = Uuid::new_v4();
            agent.profile_id = Some(profile_id);
            let models = model_catalog("standard");
            agent.apply(AcpUiEvent::ModelsUpdated(models.clone()));
            agent.add_chip(chip(AgentContextKind::Visible, "current screen"));
            agent.entries.extend([
                AgentEntry::Approval {
                    request: ApprovalRequest {
                        request_id: 1,
                        binding: binding.clone(),
                        scope: ApprovalScope::Remote {
                            host_label: "user@host".into(),
                        },
                        tool_name: "rssh_terminal_stage".into(),
                        description: "Propose a command".into(),
                    },
                    status: ApprovalStatus::Pending,
                },
                AgentEntry::Staged {
                    command: "printf example".into(),
                    reason: Some("example reason".into()),
                    binding: binding.clone(),
                    status: StageStatus::Pending,
                },
            ]);
            assert!(
                bridge
                    .stage_command("printf example".into(), None, &binding)
                    .is_ok()
            );
            assert!(!agent.invalidate_for_pane(PaneId(8)));
            if change_generation {
                let mut replacement = binding.target.clone();
                replacement.generation += 1;
                assert!(agent.invalidate_if_target_changed(Some(&replacement)));
            } else {
                assert!(agent.invalidate_for_pane(PaneId(7)));
            }
            assert_eq!(
                agent.approval_status(1).map(|status| *status),
                Some(ApprovalStatus::Expired)
            );
            assert!(matches!(
                &agent.entries[1],
                AgentEntry::Staged { command, reason: None, status: StageStatus::Expired, .. }
                    if command.is_empty()
            ));
            assert!(agent.chips.is_empty());
            assert_eq!(agent.isolation, AgentIsolationMode::StrictRemote);
            assert_eq!(agent.state, AcpSessionState::Closed);
            assert!(agent.model_catalog.is_none());
            assert_eq!(agent.discovered_models(profile_id), Some(&models));
            assert!(bridge.snapshot(TerminalSnapshotScope::Visible, 10).is_err());
            assert!(
                bridge
                    .stage_command("printf example".into(), None, &binding)
                    .is_err()
            );
        }
    }

    #[test]
    fn bridge_exports_bound_terminal_and_rejects_staged_control_input() {
        let terminal = TerminalEngine::new(80, 24);
        terminal.advance_bytes(b"first\r\nsecond\r\nthird");
        terminal.start_selection(0, 2, SelectionType::Simple);
        terminal.update_selection(4, 2);
        let bridge = PaneTerminalBridge::new(target(1), terminal);
        let visible = bridge.snapshot(TerminalSnapshotScope::Visible, 2).unwrap();
        assert_eq!(visible.text, "first\nsecond");
        assert!(visible.truncated);
        assert!(visible.summary.unwrap().contains("80 × 24"));
        let recent = bridge.snapshot(TerminalSnapshotScope::Recent, 2).unwrap();
        assert_eq!(recent.text, "second\nthird");
        assert!(recent.truncated);
        let selection = bridge
            .snapshot(TerminalSnapshotScope::Selection, 1)
            .unwrap();
        assert_eq!(selection.text, "third");
        for command in [
            "",
            " \t",
            "one\ntwo",
            "one\rtwo",
            "\x1b[A",
            "one\twice",
            "one\u{2028}two",
        ] {
            assert!(validate_stage_command(command).is_err(), "{command:?}");
        }
        assert!(validate_stage_command("printf 'example'").is_ok());
        let stale = SessionBinding {
            target: target(2),
            agent_session_id: "agent-1".into(),
        };
        assert!(
            bridge
                .stage_command("printf example".into(), None, &stale)
                .is_err()
        );
    }
}

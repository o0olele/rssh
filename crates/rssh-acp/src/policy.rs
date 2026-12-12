use std::collections::{HashMap, HashSet};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;

use agent_client_protocol::v1::schema::ToolCallId;
use parking_lot::Mutex;
use rssh_config::AgentIsolationMode;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::process::SecretRedactor;
use crate::tool_details::ToolDetails;
use crate::{
    AcpError, AcpSessionState, AcpUiEvent, ApprovalDecision, ApprovalRequest, ApprovalScope,
    SessionBinding, SessionModelCatalog, TargetBinding,
};

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub(crate) struct Turn {
    pub(crate) id: u64,
    pub(crate) binding: SessionBinding,
    pub(crate) cancellation: CancellationToken,
}

impl Turn {
    pub(crate) async fn run<T>(
        &self,
        operation: impl Future<Output = Result<T, AcpError>>,
    ) -> Result<T, AcpError> {
        tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => Err(AcpError::Inactive),
            result = operation => result,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Operation {
    ReadFile,
    WriteFile,
    ListDir,
    Stat,
    Exec,
    Snapshot,
    Stage,
    Local(String, String),
}

impl Operation {
    fn remote_read(&self) -> bool {
        matches!(
            self,
            Self::ReadFile | Self::ListDir | Self::Stat | Self::Snapshot
        )
    }
}

struct PendingApproval {
    turn: Turn,
    operation: Operation,
    reply: oneshot::Sender<ApprovalDecision>,
}

#[derive(Default)]
struct State {
    binding: Option<SessionBinding>,
    ready: bool,
    models: Option<SessionModelCatalog>,
    model_change_pending: bool,
    turn: Option<Turn>,
    transport_closed: Option<TransportClosed>,
    next_turn: u64,
    grants: HashSet<Operation>,
    pending: HashMap<u64, PendingApproval>,
    tool_calls: HashMap<ToolCallId, ToolDetails>,
}

struct TransportClosed {
    turn_id: Option<u64>,
}

pub(crate) struct Policy {
    target: TargetBinding,
    mode: AgentIsolationMode,
    auto_approve_remote_reads: bool,
    state: Mutex<State>,
    pub(crate) shutdown: CancellationToken,
    events: async_channel::Sender<AcpUiEvent>,
    token: Mutex<Option<Arc<str>>>,
    launch_secrets: Mutex<Option<SecretRedactor>>,
}

impl Policy {
    pub(crate) fn new(
        target: TargetBinding,
        mode: AgentIsolationMode,
        auto_approve_remote_reads: bool,
        events: async_channel::Sender<AcpUiEvent>,
    ) -> Self {
        Self {
            target,
            mode,
            auto_approve_remote_reads,
            state: Mutex::new(State::default()),
            shutdown: CancellationToken::new(),
            events,
            token: Mutex::new(None),
            launch_secrets: Mutex::new(None),
        }
    }

    pub(crate) fn set_token(&self, token: Arc<str>) {
        *self.token.lock() = Some(token);
    }

    pub(crate) fn set_launch_secrets(&self, redactor: SecretRedactor) {
        *self.launch_secrets.lock() = Some(redactor);
    }

    pub(crate) fn redact(&self, text: &str) -> String {
        let text = match &*self.token.lock() {
            Some(token) => text.replace(token.as_ref(), "[REDACTED]"),
            None => text.to_owned(),
        };
        match &*self.launch_secrets.lock() {
            Some(secrets) => secrets.redact(&text),
            None => text,
        }
    }

    pub(crate) fn redact_stderr(&self, text: &str) -> String {
        let token = self.token.lock();
        let Some(token) = token.as_deref() else {
            return text.to_owned();
        };
        // An stderr read or the start of the ring buffer can split an echoed
        // credential, so also mask substantial fragments at those edges.
        let tail = (8..token.len())
            .rev()
            .find(|&len| text.ends_with(&token[..len]))
            .unwrap_or(0);
        let head = (8..token.len())
            .rev()
            .find(|&len| text.starts_with(&token[token.len() - len..]))
            .unwrap_or(0);
        if head + tail > text.len() {
            return "[REDACTED]".into();
        }
        let mut redacted = text[head..text.len() - tail].replace(token, "[REDACTED]");
        if head != 0 {
            redacted.insert_str(0, "[REDACTED]");
        }
        if tail != 0 {
            redacted.push_str("[REDACTED]");
        }
        redacted
    }

    pub(crate) fn emit(&self, event: AcpUiEvent) {
        if self.events.try_send(event).is_err() {
            self.shutdown.cancel();
        }
    }

    pub(crate) fn finish_events(&self) {
        self.emit(AcpUiEvent::StateChanged(AcpSessionState::Closed));
        self.events.close();
    }

    pub(crate) fn bind(&self, agent_session_id: String) -> Result<(), AcpError> {
        let mut state = self.state.lock();
        if self.shutdown.is_cancelled() || state.binding.is_some() {
            return Err(AcpError::Inactive);
        }
        state.binding = Some(SessionBinding {
            target: self.target.clone(),
            agent_session_id,
        });
        Ok(())
    }

    pub(crate) fn mark_ready(&self) -> Result<(), AcpError> {
        let mut state = self.state.lock();
        if self.shutdown.is_cancelled() || state.binding.is_none() {
            return Err(AcpError::Inactive);
        }
        state.ready = true;
        self.emit(AcpUiEvent::StateChanged(AcpSessionState::Ready));
        Ok(())
    }

    pub(crate) fn binding(&self) -> Option<SessionBinding> {
        self.state
            .lock()
            .binding
            .clone()
            .filter(|_| !self.shutdown.is_cancelled())
    }

    pub(crate) fn start_turn(&self) -> Result<Turn, AcpError> {
        let mut state = self.state.lock();
        self.check_idle(&state)?;
        let binding = state.binding.clone().ok_or(AcpError::NotReady)?;
        state.next_turn += 1;
        let turn = Turn {
            id: state.next_turn,
            binding,
            cancellation: self.shutdown.child_token(),
        };
        state.turn = Some(turn.clone());
        self.emit(AcpUiEvent::StateChanged(AcpSessionState::Running));
        Ok(turn)
    }

    fn check_idle(&self, state: &State) -> Result<(), AcpError> {
        if self.shutdown.is_cancelled() {
            return Err(AcpError::Inactive);
        }
        if !state.ready || state.turn.is_some() || state.model_change_pending {
            return Err(AcpError::NotReady);
        }
        Ok(())
    }

    pub(crate) fn queue_model_change(
        &self,
        value: String,
        enqueue: impl FnOnce(String, String) -> Result<(), AcpError>,
    ) -> Result<(), AcpError> {
        let mut state = self.state.lock();
        self.check_idle(&state)?;
        let models = state.models.as_ref().ok_or(AcpError::NotReady)?;
        if models.current_value != value
            && !models.options.iter().any(|option| option.value == value)
        {
            return Err(AcpError::InvalidArguments(
                "Model is not in the current ACP catalog".into(),
            ));
        }
        enqueue(models.config_id.clone(), value)?;
        state.model_change_pending = true;
        Ok(())
    }

    fn matches_session(&self, state: &State, session_id: &str) -> bool {
        !self.shutdown.is_cancelled()
            && state
                .binding
                .as_ref()
                .is_some_and(|binding| binding.agent_session_id == session_id)
    }

    pub(crate) fn models(&self) -> Option<SessionModelCatalog> {
        self.state.lock().models.clone()
    }

    pub(crate) fn update_models(&self, session_id: &str, models: Option<SessionModelCatalog>) {
        let mut state = self.state.lock();
        if !self.matches_session(&state, session_id) {
            return;
        }
        let previous = std::mem::replace(&mut state.models, models);
        if let Some(models) = &state.models {
            self.emit(AcpUiEvent::ModelsUpdated(models.clone()));
        } else if let Some(previous) = previous {
            self.emit(AcpUiEvent::ModelsUpdated(SessionModelCatalog {
                config_id: previous.config_id,
                current_value: String::new(),
                options: Vec::new(),
            }));
        }
    }

    pub(crate) fn finish_model_change(
        &self,
        session_id: &str,
        result: Result<SessionModelCatalog, AcpError>,
    ) {
        let mut state = self.state.lock();
        if !self.matches_session(&state, session_id) {
            return;
        }
        state.model_change_pending = false;
        match result {
            Ok(models) => {
                state.models = Some(models.clone());
                self.emit(AcpUiEvent::ModelsUpdated(models));
            }
            Err(error) => self.emit(AcpUiEvent::Error(
                self.redact(&format!("Could not change the ACP model: {error}")),
            )),
        }
    }

    pub(crate) fn turn(&self, agent_session_id: Option<&str>) -> Result<Turn, AcpError> {
        let state = self.state.lock();
        let turn = state.turn.as_ref().ok_or(AcpError::Inactive)?;
        if agent_session_id.is_some_and(|id| id != turn.binding.agent_session_id) {
            return Err(AcpError::Inactive);
        }
        self.check(&state, turn)?;
        Ok(turn.clone())
    }

    fn check(&self, state: &State, turn: &Turn) -> Result<(), AcpError> {
        if self.shutdown.is_cancelled()
            || turn.cancellation.is_cancelled()
            || state.binding.as_ref() != Some(&turn.binding)
            || state.turn.as_ref().map(|current| current.id) != Some(turn.id)
        {
            return Err(AcpError::Inactive);
        }
        Ok(())
    }

    pub(crate) fn observe_tool(
        &self,
        turn: &Turn,
        id: ToolCallId,
        update: impl FnOnce(&mut ToolDetails),
    ) {
        let mut state = self.state.lock();
        if self.check(&state, turn).is_err() {
            return;
        }
        if state.tool_calls.len() < 128 || state.tool_calls.contains_key(&id) {
            update(state.tool_calls.entry(id).or_default());
        }
    }

    pub(crate) fn tool_details(&self, turn: &Turn, id: &ToolCallId) -> ToolDetails {
        let state = self.state.lock();
        if self.check(&state, turn).is_err() {
            return ToolDetails::default();
        }
        state.tool_calls.get(id).cloned().unwrap_or_default()
    }

    pub(crate) fn with_turn<T>(
        &self,
        turn: &Turn,
        action: impl FnOnce() -> Result<T, AcpError>,
    ) -> Result<T, AcpError> {
        let state = self.state.lock();
        self.check(&state, turn)?;
        action()
    }

    /// Linearize each backend dispatch poll with invalidation. The mutex is
    /// released while the remote operation is waiting for I/O.
    pub(crate) async fn run<T>(
        &self,
        turn: &Turn,
        operation: impl Future<Output = Result<T, AcpError>>,
    ) -> Result<T, AcpError> {
        let mut operation = pin!(operation);
        turn.run(poll_fn(|cx| {
            let state = self.state.lock();
            match self.check(&state, turn) {
                Ok(()) => operation.as_mut().poll(cx),
                Err(error) => Poll::Ready(Err(error)),
            }
        }))
        .await
    }

    pub(crate) fn cancel_turn(&self, cleanup: impl FnOnce(u64)) -> Result<(), AcpError> {
        let mut state = self.state.lock();
        let turn = state.turn.as_ref().ok_or(AcpError::NotReady)?;
        if self.shutdown.is_cancelled() {
            return Err(AcpError::Inactive);
        }
        if !turn.cancellation.is_cancelled() {
            turn.cancellation.cancel();
            cleanup(turn.id);
            Self::expire(&mut state, self);
            self.emit(AcpUiEvent::StateChanged(AcpSessionState::Cancelling));
        }
        Ok(())
    }

    pub(crate) fn finish_turn(&self, turn: &Turn, stop_reason: crate::StopReason) {
        let mut state = self.state.lock();
        if self.shutdown.is_cancelled() || state.turn.as_ref().map(|turn| turn.id) != Some(turn.id)
        {
            return;
        }
        let cancelled = turn.cancellation.is_cancelled();
        turn.cancellation.cancel();
        state.turn = None;
        state.tool_calls.clear();
        Self::expire(&mut state, self);
        let stop_reason = if cancelled {
            crate::StopReason::Cancelled
        } else {
            stop_reason
        };
        self.emit(AcpUiEvent::TurnFinished { stop_reason });
        self.emit(AcpUiEvent::StateChanged(AcpSessionState::Ready));
    }

    pub(crate) fn transport_closed(&self) -> bool {
        self.state.lock().transport_closed.is_some()
    }

    pub(crate) fn closed_transport_for(&self, turn: &Turn) -> bool {
        self.state
            .lock()
            .transport_closed
            .as_ref()
            .and_then(|close| close.turn_id)
            == Some(turn.id)
    }

    pub(crate) fn invalidate(&self, transport_closed: bool, record_transport_close: impl FnOnce()) {
        let mut state = self.state.lock();
        if transport_closed && state.transport_closed.is_none() {
            record_transport_close();
            let turn_id = state
                .turn
                .as_ref()
                .filter(|turn| self.check(&state, turn).is_ok())
                .map(|turn| turn.id);
            state.transport_closed = Some(TransportClosed { turn_id });
        }
        self.shutdown.cancel();
        state.binding = None;
        state.ready = false;
        state.models = None;
        state.model_change_pending = false;
        state.turn = None;
        state.grants.clear();
        state.tool_calls.clear();
        Self::expire(&mut state, self);
    }

    fn expire(state: &mut State, policy: &Self) {
        for (request_id, _) in state.pending.drain() {
            policy.emit(AcpUiEvent::ApprovalResolved {
                request_id,
                decision: ApprovalDecision::Deny,
            });
        }
    }

    pub(crate) async fn approve(
        &self,
        turn: &Turn,
        operation: Operation,
        tool_name: &str,
        description: String,
    ) -> Result<ApprovalDecision, AcpError> {
        let (request_id, receive) = {
            let mut state = self.state.lock();
            self.check(&state, turn)?;
            let scope = match operation {
                Operation::Local(..) if self.mode == AgentIsolationMode::StrictRemote => {
                    self.emit(AcpUiEvent::LocalToolBlocked {
                        tool_name: self.redact(tool_name),
                        reason: "Strict Remote blocked a tool outside the registered remote bridge"
                            .into(),
                    });
                    return Err(AcpError::PermissionDenied);
                }
                Operation::Local(..) => ApprovalScope::Local,
                _ => ApprovalScope::Remote {
                    host_label: self.target.host_label.clone(),
                },
            };
            if state.grants.contains(&operation)
                || (self.auto_approve_remote_reads && operation.remote_read())
            {
                return Ok(ApprovalDecision::AllowForSession);
            }
            if state.pending.len() >= 64 {
                return Err(AcpError::ResourceLimit);
            }
            let request_id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
            let (reply, receive) = oneshot::channel();
            state.pending.insert(
                request_id,
                PendingApproval {
                    turn: turn.clone(),
                    operation,
                    reply,
                },
            );
            self.emit(AcpUiEvent::ApprovalRequested(ApprovalRequest {
                request_id,
                binding: turn.binding.clone(),
                scope,
                tool_name: self.redact(tool_name),
                description: self.redact(&description),
            }));
            (request_id, receive)
        };
        let _pending = PendingGuard {
            policy: self,
            request_id,
        };
        let decision = turn
            .run(async { receive.await.map_err(|_| AcpError::ExpiredApproval) })
            .await?;
        self.with_turn(turn, || match decision {
            ApprovalDecision::Deny => Err(AcpError::PermissionDenied),
            _ => Ok(decision),
        })
    }

    pub(crate) fn respond(
        &self,
        request_id: u64,
        decision: ApprovalDecision,
    ) -> Result<(), AcpError> {
        let mut state = self.state.lock();
        let pending = state
            .pending
            .remove(&request_id)
            .ok_or(AcpError::ExpiredApproval)?;
        self.check(&state, &pending.turn)
            .map_err(|_| AcpError::ExpiredApproval)?;
        pending
            .reply
            .send(decision)
            .map_err(|_| AcpError::ExpiredApproval)?;
        if decision == ApprovalDecision::AllowForSession
            && !matches!(&pending.operation, Operation::Local(name, _) if name.is_empty())
        {
            state.grants.insert(pending.operation);
        }
        self.emit(AcpUiEvent::ApprovalResolved {
            request_id,
            decision,
        });
        Ok(())
    }
}

struct PendingGuard<'a> {
    policy: &'a Policy,
    request_id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.policy.state.lock();
        if state.pending.remove(&self.request_id).is_some() {
            self.policy.emit(AcpUiEvent::ApprovalResolved {
                request_id: self.request_id,
                decision: ApprovalDecision::Deny,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_close_reply_applies_only_to_the_turn_active_at_disconnect() {
        let (events, _receive) = async_channel::bounded(32);
        let policy = Policy::new(
            TargetBinding {
                pane_id: 1,
                generation: 2,
                ssh_session_id: "ssh-fixture".into(),
                host_label: "fixture".into(),
                host: "localhost".into(),
                port: 22,
                username: "tester".into(),
            },
            AgentIsolationMode::StrictRemote,
            false,
            events,
        );
        policy.bind("agent-fixture".into()).unwrap();
        policy.mark_ready().unwrap();
        let previous = policy.start_turn().unwrap();
        policy.finish_turn(&previous, crate::StopReason::EndTurn);
        let current = policy.start_turn().unwrap();

        policy.invalidate(true, || assert!(!current.cancellation.is_cancelled()));
        policy.invalidate(true, || panic!("recorded transport closure twice"));

        assert!(current.cancellation.is_cancelled());
        assert!(policy.closed_transport_for(&current));
        assert!(!policy.closed_transport_for(&previous));
        assert!(matches!(policy.turn(None), Err(AcpError::Inactive)));
    }
}

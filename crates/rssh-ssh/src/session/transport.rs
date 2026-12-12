use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use async_channel::{Receiver, Sender};
use futures_util::FutureExt as _;
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use rssh_config::diagnostics::{ChannelCounts, ChannelEvent, ChannelKind};
use russh::{
    Channel, ChannelId, ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Disconnect, client,
};
use tokio::runtime::Handle;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout};

use super::{
    COMMAND_CAPACITY, ConnectionPhase, EVENT_CAPACITY, ExecChannel, ExecOptions, ExecResult,
    RemoteFs, SHUTDOWN_TIMEOUT, SessionHandler, SshChannel, SshCommand, SshError, SshEvent,
    TransportGuard,
    diagnostics::{TransportDiagnostics, TransportTimeline},
    exec::serve_exec,
    sftp::{DEFAULT_SFTP_IDLE_TIMEOUT, OPERATION_TIMEOUT, SharedSftp, serve_sftp},
};

// russh waits for a bounded inbox on each channel inside its connection loop.
// Drain that inbox independently of the pane and cap the extra output backlog.
const OUTPUT_BACKLOG: usize = 2048;
pub(super) const TRANSPORT_CLOSED: &str = "SSH transport closed";
const SFTP_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MAX_BACKGROUND_CHANNELS: usize = 4;
pub(super) const MAX_PENDING_PTY_OPENS: usize = 4;
const OPEN_CANCEL_GRACE: Duration = Duration::from_secs(5);
const LATE_CLOSE_RETRY_DELAY: Duration = Duration::from_millis(250);
const CHANNEL_EOF_TIMEOUT: Duration = Duration::from_millis(500);
const CHANNEL_CLOSE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Identifier for one authenticated SSH connection in this process.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TransportId(u64);

impl TransportId {
    pub fn get(self) -> u64 {
        self.0
    }

    pub(super) fn next() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_ID.fetch_add(1, Ordering::Relaxed))
    }
}

pub(super) struct TransportOptions {
    pub(super) max_background_channels: usize,
    pub(super) sftp_idle_timeout: Duration,
    pub(super) sftp_operation_timeout: Duration,
}

impl Default for TransportOptions {
    fn default() -> Self {
        Self {
            max_background_channels: DEFAULT_MAX_BACKGROUND_CHANNELS,
            sftp_idle_timeout: DEFAULT_SFTP_IDLE_TIMEOUT,
            sftp_operation_timeout: OPERATION_TIMEOUT,
        }
    }
}

/// A reusable connection handle. Open and in-flight channels keep the connection alive.
#[derive(Clone, Debug)]
pub struct SshTransport {
    id: TransportId,
    pty_requests: Sender<OpenRequest>,
    background_requests: Sender<OpenRequest>,
    state: Arc<Mutex<TransportState>>,
    disconnected: watch::Receiver<Option<String>>,
    background_slots: Arc<Semaphore>,
    cleanup_counts: watch::Receiver<CleanupCounts>,
    background_limit: usize,
    admission_finished: Arc<Notify>,
    pub(super) diagnostics: Arc<TransportTimeline>,
    pub(super) shared_sftp: Arc<SharedSftp>,
}

impl SshTransport {
    pub fn id(&self) -> TransportId {
        self.id
    }

    pub fn diagnostics(&self) -> TransportDiagnostics {
        TransportDiagnostics::new(self.diagnostics.clone())
    }

    /// Returns the number of connected PTY shells for terminal-pane accounting.
    pub fn active_channels(&self) -> usize {
        self.state.lock().unwrap().active_shells
    }

    /// Open an independent PTY and shell on this authenticated connection.
    pub fn open_shell_channel(
        &self,
        rt: &Handle,
        cols: u32,
        rows: u32,
        term: String,
    ) -> SshChannel {
        let (channel, io) = new_channel(rt);
        self.enqueue_open(OpenRequest::Shell(OpenChannel {
            pty: Pty { cols, rows, term },
            io,
        }));
        channel
    }

    /// Start a command on a non-PTY SSH channel. The timeout starts at admission
    /// and covers both setup and command execution.
    pub async fn open_exec(
        &self,
        command: impl Into<String>,
        options: ExecOptions,
    ) -> Result<ExecChannel, SshError> {
        let deadline = open_deadline(options.timeout)?;
        let (permit, admission) = self
            .acquire_background(deadline, "exec", ChannelKind::Exec, true)
            .await?;
        let (ready, response) = oneshot::channel();
        self.enqueue_open(OpenRequest::Exec {
            command: command.into().into_bytes(),
            options,
            deadline,
            ready,
            permit,
        });
        drop(admission);
        self.await_open(response, deadline, "exec").await
    }

    /// Run a non-PTY command to completion and collect its bounded output.
    pub async fn exec_command(
        &self,
        command: impl Into<String>,
        options: ExecOptions,
    ) -> Result<ExecResult, SshError> {
        self.open_exec(command, options)
            .await?
            .wait_for_exit()
            .await
    }

    /// Open an independent SFTP subsystem with a 10-second setup timeout.
    pub async fn open_sftp(&self) -> Result<RemoteFs, SshError> {
        self.open_sftp_with_timeout(SFTP_OPEN_TIMEOUT).await
    }

    /// Open SFTP with a custom timeout covering channel and protocol setup.
    pub async fn open_sftp_with_timeout(&self, timeout: Duration) -> Result<RemoteFs, SshError> {
        self.open_sftp_channel(timeout, None).await
    }

    pub(super) async fn open_shared_sftp(&self, instance_id: u64) -> Result<RemoteFs, SshError> {
        self.open_sftp_channel(SFTP_OPEN_TIMEOUT, Some(instance_id))
            .await
    }

    async fn open_sftp_channel(
        &self,
        timeout: Duration,
        instance_id: Option<u64>,
    ) -> Result<RemoteFs, SshError> {
        let deadline = open_deadline(timeout)?;
        let kind = if instance_id.is_some() {
            ChannelKind::SharedSftp
        } else {
            ChannelKind::Sftp
        };
        let (permit, admission) = self
            .acquire_background(deadline, "SFTP", kind, instance_id.is_none())
            .await?;
        let (ready, response) = oneshot::channel();
        self.enqueue_open(OpenRequest::Sftp {
            deadline,
            ready,
            permit,
            instance_id,
        });
        drop(admission);
        self.await_open(response, deadline, "SFTP").await
    }

    async fn acquire_background(
        &self,
        deadline: Instant,
        operation: &'static str,
        kind: ChannelKind,
        yield_cached_sftp: bool,
    ) -> Result<(BackgroundPermit, BackgroundAdmission<'_>), SshError> {
        let admission = self.begin_background_admission(kind)?;
        if Instant::now() >= deadline {
            return Err(SshError::Timeout { operation });
        }
        if let Ok(permit) = self.background_slots.clone().try_acquire_owned() {
            return Ok((BackgroundPermit { _permit: permit }, admission));
        }

        tracing::debug!(transport_id = ?self.id, operation, "Waiting for SSH background channel slot");
        let mut cache_changes = self.shared_sftp.subscribe();
        if yield_cached_sftp {
            self.shared_sftp.evict_if_idle();
        }
        let mut disconnected = self.disconnected.clone();
        let mut cleanup_counts = self.cleanup_counts.clone();
        let saturated = async {
            cleanup_counts
                .wait_for(|counts| counts.background >= self.background_limit.max(1))
                .await
                .is_ok()
        };
        tokio::pin!(saturated);
        let acquire = self.background_slots.clone().acquire_owned();
        tokio::pin!(acquire);
        loop {
            tokio::select! {
                biased;
                reason = wait_for_disconnect(&mut disconnected) => {
                    return Err(SshError::TransportClosed(reason));
                }
                is_saturated = &mut saturated => {
                    if is_saturated {
                        self.diagnostics.channel(Some(kind), None, ChannelEvent::OpenSaturated);
                        return Err(SshError::OpenCleanupSaturated);
                    }
                    return Err(SshError::TransportClosed(self.wait_closed().await));
                }
                () = sleep_until(deadline) => return Err(SshError::Timeout { operation }),
                permit = &mut acquire => {
                    return Ok((BackgroundPermit {
                        _permit: permit.expect("SSH background semaphore is never closed"),
                    }, admission));
                }
                _ = cache_changes.changed(), if yield_cached_sftp => {
                    // A shared operation may have been active when this exec queued.
                    // Keep our place in the semaphore queue while it becomes idle.
                    self.shared_sftp.evict_if_idle();
                }
            }
        }
    }

    fn begin_background_admission(
        &self,
        kind: ChannelKind,
    ) -> Result<BackgroundAdmission<'_>, SshError> {
        // A request waiting for a slot can still use the connection after
        // the channel holding that slot has closed.
        let mut state = self.state.lock().unwrap();
        if let Some(reason) = self.closed_reason() {
            return Err(SshError::TransportClosed(reason));
        }
        if self.cleanup_counts.borrow().background >= self.background_limit.max(1) {
            self.diagnostics
                .channel(Some(kind), None, ChannelEvent::OpenSaturated);
            return Err(SshError::OpenCleanupSaturated);
        }
        state.background_admissions += 1;
        Ok(BackgroundAdmission(self))
    }

    pub(super) fn begin_shared_sftp_intent(&self) -> Result<SharedSftpIntent<'_>, SshError> {
        let mut state = self.state.lock().unwrap();
        if let Some(reason) = self.closed_reason() {
            return Err(SshError::TransportClosed(reason));
        }
        state.shared_sftp_intents += 1;
        self.record_counts(&state);
        Ok(SharedSftpIntent(self))
    }

    pub(super) fn closed_reason(&self) -> Option<String> {
        self.disconnected.borrow().clone()
    }

    /// Wait for the transport to stop accepting channels and return its disconnect reason.
    pub async fn wait_closed(&self) -> String {
        wait_for_disconnect(&mut self.disconnected.clone()).await
    }

    async fn await_open<T>(
        &self,
        response: oneshot::Receiver<Result<T, SshError>>,
        deadline: Instant,
        operation: &'static str,
    ) -> Result<T, SshError> {
        let receive = async {
            match response.await {
                Ok(result) => result,
                Err(_) => Err(SshError::TransportClosed(self.wait_closed().await)),
            }
        };
        tokio::select! {
            biased;
            // An exec can finish and leave the transport idle before the
            // caller polls its already-delivered open result.
            result = receive => result,
            reason = self.wait_closed() => Err(SshError::TransportClosed(reason)),
            () = sleep_until(deadline) => Err(SshError::Timeout { operation }),
        }
    }

    fn enqueue_open(&self, request: OpenRequest) {
        // Admission and the actor's idle check share this lock, so the last
        // close cannot overtake a request accepted by the transport.
        let mut state = self.state.lock().unwrap();
        let cached = request.is_cached();
        let queue = if request.is_pty() {
            &self.pty_requests
        } else {
            &self.background_requests
        };
        match queue.try_send(request) {
            Ok(()) => {
                state.live_channels += 1;
                state.cached_channels += usize::from(cached);
                self.record_counts(&state);
            }
            Err(error) => error.into_inner().transport_closed(
                &self
                    .closed_reason()
                    .unwrap_or_else(|| TRANSPORT_CLOSED.into()),
            ),
        }
    }

    fn record_counts(&self, state: &TransportState) {
        let cleanup = self.cleanup_counts.borrow();
        self.diagnostics.counts(ChannelCounts {
            active_pty: state.active_shells,
            active_exec: state.active_exec,
            active_sftp: state.active_sftp,
            background_in_use: self.background_limit - self.background_slots.available_permits(),
            background_limit: self.background_limit,
            shared_sftp_intents: state.shared_sftp_intents,
            pending_open_cleanup: cleanup.pty + cleanup.background,
        });
    }
}

fn open_deadline(timeout: Duration) -> Result<Instant, SshError> {
    Instant::now()
        .checked_add(timeout)
        .ok_or(SshError::InvalidInput("channel timeout is out of range"))
}

struct BackgroundPermit {
    _permit: OwnedSemaphorePermit,
}

struct BackgroundAdmission<'a>(&'a SshTransport);

impl Drop for BackgroundAdmission<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.background_admissions -= 1;
        if state.background_admissions == 0 && state.live_channels == 0 {
            self.0.admission_finished.notify_one();
        }
    }
}

pub(super) struct SharedSftpIntent<'a>(&'a SshTransport);

impl Drop for SharedSftpIntent<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.shared_sftp_intents -= 1;
        self.0.record_counts(&state);
        if state.shared_sftp_intents == 0 {
            self.0.admission_finished.notify_one();
        }
    }
}

#[derive(Debug, Default)]
struct TransportState {
    active_shells: usize,
    active_exec: usize,
    active_sftp: usize,
    // Includes queued opens, confirmations on the wire, and confirmed channels.
    live_channels: usize,
    cached_channels: usize,
    background_admissions: usize,
    shared_sftp_intents: usize,
}

pub(super) struct Pty {
    pub(super) cols: u32,
    pub(super) rows: u32,
    pub(super) term: String,
}

pub(super) struct OpenChannel {
    pub(super) pty: Pty,
    pub(super) io: ChannelIo,
}

enum OpenRequest {
    Shell(OpenChannel),
    Exec {
        command: Vec<u8>,
        options: ExecOptions,
        deadline: Instant,
        ready: oneshot::Sender<Result<ExecChannel, SshError>>,
        permit: BackgroundPermit,
    },
    Sftp {
        deadline: Instant,
        ready: oneshot::Sender<Result<RemoteFs, SshError>>,
        permit: BackgroundPermit,
        instance_id: Option<u64>,
    },
}

impl OpenRequest {
    fn kind(&self) -> &'static str {
        match self {
            Self::Shell(_) => "PTY",
            Self::Exec { .. } => "exec",
            Self::Sftp { .. } => "SFTP",
        }
    }

    fn is_cached(&self) -> bool {
        matches!(
            self,
            Self::Sftp {
                instance_id: Some(_),
                ..
            }
        )
    }

    fn is_pty(&self) -> bool {
        matches!(self, Self::Shell(_))
    }

    fn channel_kind(&self) -> ChannelKind {
        match self {
            Self::Shell(_) => ChannelKind::Pty,
            Self::Exec { .. } => ChannelKind::Exec,
            Self::Sftp { instance_id, .. } => {
                if instance_id.is_some() {
                    ChannelKind::SharedSftp
                } else {
                    ChannelKind::Sftp
                }
            }
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Shell(_) => None,
            Self::Exec { deadline, .. } | Self::Sftp { deadline, .. } => Some(*deadline),
        }
    }

    fn prepare(&self) -> bool {
        match self {
            Self::Shell(request) => request
                .io
                .events
                .try_send(SshEvent::Phase(ConnectionPhase::OpeningPty))
                .is_ok(),
            Self::Exec { ready, .. } => !ready.is_closed(),
            Self::Sftp { ready, .. } => !ready.is_closed(),
        }
    }

    async fn wait_for_cancel(&mut self) -> &'static str {
        match self {
            Self::Shell(request) => {
                return request
                    .io
                    .commands
                    .wait_for_cancel(&request.io.events)
                    .await;
            }
            Self::Exec { ready, .. } => ready.closed().await,
            Self::Sftp { ready, .. } => ready.closed().await,
        }
        "SSH channel open canceled"
    }

    fn cancellation_at_confirmation(&mut self) -> Option<OpenCancellation> {
        // Confirmation and the deadline can be ready in the same poll.
        if self
            .deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Some(OpenCancellation::TimedOut);
        }
        tokio::task::unconstrained(self.wait_for_cancel())
            .now_or_never()
            .map(OpenCancellation::Canceled)
    }

    fn transport_closed(self, reason: &str) {
        match self {
            Self::Shell(request) => request.io.finish(Ok(reason.into())),
            Self::Exec { ready, .. } => {
                let _ = ready.send(Err(SshError::TransportClosed(reason.into())));
            }
            Self::Sftp { ready, .. } => {
                let _ = ready.send(Err(SshError::TransportClosed(reason.into())));
            }
        }
    }

    fn finish_canceled(self, cancellation: OpenCancellation) -> Option<BackgroundPermit> {
        let error = SshError::Timeout {
            operation: self.kind(),
        };
        match self {
            Self::Shell(request) => {
                request.io.finish(Ok(cancellation.reason().into()));
                None
            }
            Self::Exec { ready, permit, .. } => {
                if matches!(cancellation, OpenCancellation::TimedOut) {
                    let _ = ready.send(Err(error));
                }
                Some(permit)
            }
            Self::Sftp { ready, permit, .. } => {
                if matches!(cancellation, OpenCancellation::TimedOut) {
                    let _ = ready.send(Err(error));
                }
                Some(permit)
            }
        }
    }

    fn cleanup_saturated(self) {
        let error = SshError::OpenCleanupSaturated;
        match self {
            Self::Shell(request) => request.io.finish(Err(anyhow::Error::new(error).into())),
            Self::Exec { ready, .. } => {
                let _ = ready.send(Err(error));
            }
            Self::Sftp { ready, .. } => {
                let _ = ready.send(Err(error));
            }
        }
    }

    fn open_failed(self, error: russh::Error) {
        match self {
            Self::Shell(request) => request.io.finish(match error {
                russh::Error::ChannelOpenFailure(reason) => Err(ChannelError::Rejected(reason)),
                error => Err(anyhow::Error::new(error)
                    .context("Could not open SSH session channel")
                    .into()),
            }),
            Self::Exec { ready, .. } => {
                let _ = ready.send(Err(open_error(error)));
            }
            Self::Sftp { ready, .. } => {
                let _ = ready.send(Err(open_error(error)));
            }
        }
    }
}

fn open_error(error: russh::Error) -> SshError {
    match error {
        russh::Error::ChannelOpenFailure(reason) => SshError::OpenRejected(reason),
        error => SshError::ChannelIo {
            operation: "session channel open",
            source: Arc::new(error),
        },
    }
}

pub(super) struct ChannelIo {
    pub(super) commands: ChannelCommands,
    pub(super) events: Sender<SshEvent>,
}

pub(super) fn new_channel(rt: &Handle) -> (SshChannel, ChannelIo) {
    let (commands, command_rx) = async_channel::bounded(COMMAND_CAPACITY);
    let (event_tx, events) = async_channel::bounded(EVENT_CAPACITY);
    let (output, queued_output) = async_channel::unbounded();
    rt.spawn(async move {
        let forward = async {
            while let Ok(event) = queued_output.recv().await {
                if event_tx.send(event).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            () = event_tx.closed() => {},
            () = forward => {},
        }
    });
    (
        SshChannel { commands, events },
        ChannelIo {
            commands: ChannelCommands {
                inbox: command_rx,
                pending: VecDeque::new(),
            },
            events: output,
        },
    )
}

pub(super) struct ChannelCommands {
    inbox: Receiver<SshCommand>,
    pending: VecDeque<SshCommand>,
}

impl ChannelCommands {
    pub(super) async fn wait_for_cancel(&mut self, events: &Sender<SshEvent>) -> &'static str {
        loop {
            tokio::select! {
                biased;
                () = events.closed() => return "SSH event receiver closed",
                command = self.inbox.recv(), if self.pending.len() < COMMAND_CAPACITY => {
                    match command {
                        Ok(SshCommand::Disconnect) | Err(_) => return "Disconnected locally",
                        Ok(command) => self.pending.push_back(command),
                    }
                }
            }
        }
    }

    async fn write(&mut self, writer: &ChannelWriteHalf<client::Msg>) -> Result<&'static str> {
        loop {
            let command = match self.pending.pop_front() {
                Some(command) => command,
                None => match self.inbox.recv().await {
                    Ok(command) => command,
                    Err(_) => return Ok("Disconnected locally"),
                },
            };
            match command {
                SshCommand::Write(data) => {
                    writer.data_bytes(data).await.context("SSH write failed")?
                }
                SshCommand::Resize { cols, rows } => writer
                    .window_change(cols, rows, 0, 0)
                    .await
                    .context("SSH terminal resize failed")?,
                SshCommand::Disconnect => return Ok("Disconnected locally"),
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ChannelError {
    #[error("SSH server refused the session channel ({0:?})")]
    Rejected(russh::ChannelOpenFailure),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

type ChannelResult = Result<String, ChannelError>;

impl ChannelIo {
    pub(super) fn finish(self, result: ChannelResult) {
        self.commands.inbox.close();
        let reason = match result {
            Ok(reason) => reason,
            Err(ChannelError::Rejected(reason)) => {
                let message = format!("SSH server refused the session channel ({reason:?})");
                let _ = self.events.try_send(SshEvent::ChannelOpenFailed(reason));
                message
            }
            Err(error) => {
                let message = format!("{error:#}");
                let _ = self.events.try_send(SshEvent::Error(message.clone()));
                message
            }
        };
        let _ = self
            .events
            .try_send(SshEvent::Phase(ConnectionPhase::Disconnected));
        let _ = self.events.try_send(SshEvent::Disconnected(reason));
    }
}

enum ChannelUpdate {
    Opened {
        events: Sender<SshEvent>,
        ready: oneshot::Sender<()>,
    },
    Finished {
        io: ChannelIo,
        active: bool,
        result: ChannelResult,
    },
    BackgroundFinished {
        cached: bool,
        active: Option<ChannelKind>,
    },
}

struct TransportActor {
    transport: SshTransport,
    pty_requests: Receiver<OpenRequest>,
    background_requests: Receiver<OpenRequest>,
    updates: Receiver<ChannelUpdate>,
    update_tx: Sender<ChannelUpdate>,
    disconnected: watch::Sender<Option<String>>,
    cleanup_counts: watch::Sender<CleanupCounts>,
}

#[derive(Clone, Copy, Debug, Default)]
struct CleanupCounts {
    pty: usize,
    background: usize,
}

impl CleanupCounts {
    fn for_kind(&mut self, kind: ChannelKind) -> &mut usize {
        match kind {
            ChannelKind::Pty => &mut self.pty,
            ChannelKind::Exec | ChannelKind::Sftp | ChannelKind::SharedSftp => &mut self.background,
        }
    }
}

pub(super) async fn run_transport(
    mut client: client::Handle<SessionHandler>,
    guard: TransportGuard,
    mut connection_ended: oneshot::Receiver<()>,
    initial: OpenChannel,
    id: TransportId,
    diagnostics: Arc<TransportTimeline>,
    options: TransportOptions,
) {
    let actor = TransportActor::new(id, diagnostics.clone(), options);
    actor.transport.enqueue_open(OpenRequest::Shell(initial));

    if let Some(interrupted) = actor.run(&client, &mut connection_ended).await {
        let result = (&mut client).await;
        diagnostics.finish(result.as_ref().err(), false);
        let reason = diagnostics
            .disconnect_reason()
            .map(str::to_owned)
            .unwrap_or_else(|| transport_reason(result));
        actor.abort(reason, interrupted);
        return;
    }

    tracing::debug!(transport_id = ?id, "Closing idle SSH transport");
    let shutdown = async {
        client
            .disconnect(Disconnect::ByApplication, "Session ended", "")
            .await?;
        (&mut client).await
    };
    let shutdown_result = timeout(SHUTDOWN_TIMEOUT, shutdown).await;
    diagnostics.finish(
        shutdown_result
            .as_ref()
            .ok()
            .and_then(|result| result.as_ref().err()),
        true,
    );
    let flushed = match shutdown_result {
        Ok(Ok(())) => true,
        // russh reports Disconnect when the local side initiates the shutdown.
        Ok(Err(error)) => matches!(
            error.downcast_ref::<russh::Error>(),
            Some(russh::Error::Disconnect)
        ),
        Err(_) => false,
    };
    if flushed {
        guard.drain_after_disconnect().await;
    }
}

fn transport_reason(result: Result<()>) -> String {
    match result {
        Ok(()) => TRANSPORT_CLOSED.into(),
        Err(error) => format!("{TRANSPORT_CLOSED}: {error:#}"),
    }
}

impl TransportActor {
    fn new(
        id: TransportId,
        diagnostics: Arc<TransportTimeline>,
        options: TransportOptions,
    ) -> Self {
        let (pty_tx, pty_requests) = async_channel::unbounded();
        let (background_tx, background_requests) = async_channel::unbounded();
        let (update_tx, updates) = async_channel::unbounded();
        let (disconnected, connection_status) = watch::channel(None);
        let (cleanup_counts, cleanup_status) = watch::channel(CleanupCounts::default());
        let shared_sftp = Arc::new(SharedSftp::new(
            id,
            diagnostics.clone(),
            options.sftp_idle_timeout,
            options.sftp_operation_timeout,
        ));
        Self {
            transport: SshTransport {
                id,
                pty_requests: pty_tx,
                background_requests: background_tx,
                state: Arc::default(),
                disconnected: connection_status,
                background_slots: Arc::new(Semaphore::new(options.max_background_channels)),
                cleanup_counts: cleanup_status,
                background_limit: options.max_background_channels,
                admission_finished: Arc::new(Notify::new()),
                diagnostics,
                shared_sftp,
            },
            pty_requests,
            background_requests,
            updates,
            update_tx,
            disconnected,
            cleanup_counts,
        }
    }

    /// Return interrupted opens when the peer disconnects, or `None` when idle.
    async fn run(
        &self,
        client: &client::Handle<SessionHandler>,
        connection_ended: &mut oneshot::Receiver<()>,
    ) -> Option<Vec<OpenRequest>> {
        // Confirmation borrows the russh handle. Poll opens independently so a
        // delayed response cannot hold up other channel requests.
        let mut opens = FuturesUnordered::new();
        let mut late_opens = FuturesUnordered::new();
        let mut pty_opens = 0;
        let mut sftp_changes = self.transport.shared_sftp.subscribe();
        let transport_id = self.transport.id;
        let timeline = &self.transport.diagnostics;
        let mut interrupted = loop {
            if client.is_closed() || timeline.disconnect_reason().is_some() {
                break Vec::new();
            }
            if self.stop_if_idle() {
                return None;
            }
            let idle_deadline = self.transport.shared_sftp.idle_deadline();
            let pty_cleanup = self.cleanup_counts.borrow().pty;
            let pty_saturated = pty_cleanup >= MAX_PENDING_PTY_OPENS;
            // Background opens already reserve their own space through the semaphore.
            let can_receive_pty = pty_opens + pty_cleanup < MAX_PENDING_PTY_OPENS || pty_saturated;
            tokio::select! {
                biased;
                _ = &mut *connection_ended => break Vec::new(),
                Ok(update) = self.updates.recv() => self.handle_update(update),
                Some(outcome) = opens.next(), if !opens.is_empty() => {
                    match outcome {
                        OpenOutcome::Finished { mut request, cancellation, result } => {
                            pty_opens -= usize::from(request.is_pty());
                            let kind = request.channel_kind();
                            match result {
                                Ok(channel) => {
                                    let cancellation = cancellation.or_else(|| {
                                        let cancellation = request.cancellation_at_confirmation()?;
                                        timeline.channel(Some(kind), None, cancellation.event());
                                        Some(cancellation)
                                    });
                                    if let Some(cancellation) = cancellation {
                                        let cleanup = self.track_open_cleanup(request, cancellation, false);
                                        late_opens.push(close_late_open(LateOpen::Confirmed(channel), cleanup, timeline));
                                    } else {
                                        self.serve(channel, request);
                                    }
                                }
                                Err(_) if client.is_closed() || timeline.disconnect_reason().is_some() => {
                                    break vec![request];
                                }
                                Err(error) => {
                                    if !matches!(error, russh::Error::ChannelOpenFailure(_)) {
                                        timeline.channel(Some(kind), None, ChannelEvent::OpenFailed);
                                    }
                                    tracing::warn!(?transport_id, kind = request.kind(), %error, "SSH session channel open failed");
                                    let cached = request.is_cached();
                                    if let Some(cancellation) = cancellation {
                                        drop(request.finish_canceled(cancellation));
                                    } else {
                                        request.open_failed(error);
                                    }
                                    self.channel_finished(false, cached, None);
                                }
                            }
                        }
                        OpenOutcome::Detached { request, cancellation, confirmation } => {
                            pty_opens -= usize::from(request.is_pty());
                            let kind = request.channel_kind();
                            timeline.channel(Some(kind), None, ChannelEvent::OpenDetached);
                            let cleanup = self.track_open_cleanup(request, cancellation, true);
                            late_opens.push(close_late_open(LateOpen::Confirmation(confirmation), cleanup, timeline));
                        }
                    }
                }
                Some((cleanup, result)) = late_opens.next(), if !late_opens.is_empty() => {
                    if let Some((cleanup, channel)) = self.finish_cleanup_attempt(cleanup, result) {
                        late_opens.push(close_late_open(LateOpen::Retry(channel), cleanup, timeline));
                    }
                }
                () = self.transport.admission_finished.notified() => {},
                _ = sftp_changes.changed() => {},
                () = wait_for_idle_deadline(idle_deadline) => {
                    self.transport.shared_sftp.evict_expired();
                }
                Ok(request) = self.receive_open(can_receive_pty) => {
                    let kind = request.channel_kind();
                    let cached = request.is_cached();
                    if request.is_pty() && pty_saturated {
                        timeline.channel(Some(kind), None, ChannelEvent::OpenSaturated);
                        request.cleanup_saturated();
                        self.channel_finished(false, cached, None);
                    } else if request.deadline().is_some_and(|deadline| Instant::now() >= deadline) {
                        timeline.channel(Some(kind), None, ChannelEvent::OpenTimedOut);
                        drop(request.finish_canceled(OpenCancellation::TimedOut));
                        self.channel_finished(false, cached, None);
                    } else if request.prepare() {
                        pty_opens += usize::from(request.is_pty());
                        tracing::debug!(?transport_id, kind = request.kind(), "Opening SSH session channel");
                        timeline.channel(Some(kind), None, ChannelEvent::OpenRequested);
                        opens.push(confirm_open(client, request, timeline));
                    } else {
                        timeline.channel(Some(kind), None, ChannelEvent::OpenCanceled);
                        request.transport_closed("SSH channel open canceled");
                        self.channel_finished(false, cached, None);
                    }
                }
            }
        };

        // Once russh releases the session, its open confirmation inboxes close too.
        while let Some(outcome) = opens.next().await {
            match outcome {
                OpenOutcome::Finished { request, .. } | OpenOutcome::Detached { request, .. } => {
                    interrupted.push(request);
                }
            }
        }
        Some(interrupted)
    }

    async fn receive_open(
        &self,
        can_receive_pty: bool,
    ) -> Result<OpenRequest, async_channel::RecvError> {
        tokio::select! {
            request = self.pty_requests.recv(), if can_receive_pty => request,
            request = self.background_requests.recv() => request,
        }
    }

    fn track_open_cleanup(
        &self,
        request: OpenRequest,
        cancellation: OpenCancellation,
        detached: bool,
    ) -> OpenCleanup {
        let kind = request.channel_kind();
        let cached = request.is_cached();
        let permit = request.finish_canceled(cancellation);
        self.cleanup_counts
            .send_modify(|counts| *counts.for_kind(kind) += 1);
        if detached {
            self.channel_finished(false, cached, None);
        } else {
            self.transport
                .record_counts(&self.transport.state.lock().unwrap());
        }
        OpenCleanup {
            kind,
            permit,
            live: (!detached).then_some(cached),
        }
    }

    fn finish_cleanup_attempt<T>(
        &self,
        mut cleanup: OpenCleanup,
        result: LateClose<T>,
    ) -> Option<(OpenCleanup, T)> {
        let retry = match result {
            LateClose::Attempted {
                channel,
                outcome: ChannelEvent::LocalCloseTimedOut,
            } => Some(channel),
            _ => None,
        };
        if retry.is_none() {
            self.cleanup_counts
                .send_modify(|counts| *counts.for_kind(cleanup.kind) -= 1);
            drop(cleanup.permit.take());
        }
        // An unresponsive peer should let an otherwise idle transport shut down.
        // While it stays connected, the tracked cleanup still owns its slot.
        if let Some(cached) = cleanup.live.take() {
            self.channel_finished(false, cached, None);
        } else {
            self.transport
                .record_counts(&self.transport.state.lock().unwrap());
        }
        retry.map(|channel| (cleanup, channel))
    }

    fn stop_if_idle(&self) -> bool {
        let state = self.transport.state.lock().unwrap();
        if state.shared_sftp_intents != 0 {
            return false;
        }
        if state.live_channels == 0 && state.background_admissions == 0 {
            self.disconnected
                .send_replace(Some(TRANSPORT_CLOSED.into()));
            self.pty_requests.close();
            self.background_requests.close();
            return true;
        }
        if state.cached_channels > 0 && state.live_channels == state.cached_channels {
            self.transport.shared_sftp.evict_for_transport_idle();
        }
        false
    }

    fn serve(&self, channel: Channel<client::Msg>, request: OpenRequest) {
        let disconnected = self.disconnected.subscribe();
        let channel_id = channel.id();
        let kind = request.channel_kind();
        let timeline = self.transport.diagnostics.clone();
        timeline.channel(Some(kind), Some(channel_id), ChannelEvent::OpenConfirmed);
        tracing::debug!(transport_id = ?self.transport.id, ?channel_id, kind = request.kind(), "SSH session channel confirmed");
        match request {
            OpenRequest::Shell(request) => {
                tokio::spawn(serve_shell(
                    channel,
                    request,
                    self.update_tx.clone(),
                    disconnected,
                    timeline,
                ));
            }
            OpenRequest::Exec {
                command,
                options,
                deadline,
                ready,
                permit,
            } => {
                self.spawn_background(
                    Some(permit),
                    false,
                    Some(kind),
                    channel_id,
                    serve_exec(
                        channel,
                        command,
                        options,
                        deadline,
                        ready,
                        disconnected,
                        timeline,
                    ),
                );
            }
            OpenRequest::Sftp {
                deadline,
                ready,
                permit,
                instance_id,
            } => {
                let cache = instance_id.map(|id| (self.transport.shared_sftp.clone(), id));
                self.spawn_background(
                    Some(permit),
                    cache.is_some(),
                    Some(kind),
                    channel_id,
                    serve_sftp(channel, ready, deadline, disconnected, cache, timeline),
                );
            }
        }
    }

    fn spawn_background(
        &self,
        permit: Option<BackgroundPermit>,
        cached: bool,
        active: Option<ChannelKind>,
        channel_id: ChannelId,
        channel: impl Future<Output = ()> + Send + 'static,
    ) {
        let updates = self.update_tx.clone();
        let transport_id = self.transport.id;
        {
            let mut state = self.transport.state.lock().unwrap();
            state.active_exec += usize::from(matches!(active, Some(ChannelKind::Exec)));
            state.active_sftp += usize::from(matches!(
                active,
                Some(ChannelKind::Sftp | ChannelKind::SharedSftp)
            ));
            self.transport.record_counts(&state);
        }
        tokio::spawn(async move {
            channel.await;
            tracing::debug!(?transport_id, ?channel_id, "SSH background channel closed");
            drop(permit);
            let _ = updates.try_send(ChannelUpdate::BackgroundFinished { cached, active });
        });
    }

    fn handle_update(&self, update: ChannelUpdate) {
        match update {
            ChannelUpdate::Opened { events, ready } => {
                let mut state = self.transport.state.lock().unwrap();
                state.active_shells += 1;
                self.transport.record_counts(&state);
                tracing::debug!(transport_id = ?self.transport.id, "SSH PTY shell ready");
                let _ = events.try_send(SshEvent::Phase(ConnectionPhase::Connected));
                let _ = events.try_send(SshEvent::TransportReady(self.transport.clone()));
                let _ = ready.send(());
            }
            ChannelUpdate::Finished { io, active, result } => {
                tracing::debug!(transport_id = ?self.transport.id, ?result, "SSH PTY channel closed");
                self.channel_finished(active, false, None);
                io.finish(result);
            }
            ChannelUpdate::BackgroundFinished { cached, active } => {
                self.channel_finished(false, cached, active);
            }
        }
    }

    fn channel_finished(&self, active_shell: bool, cached: bool, active: Option<ChannelKind>) {
        let mut state = self.transport.state.lock().unwrap();
        state.live_channels -= 1;
        state.cached_channels -= usize::from(cached);
        state.active_shells -= usize::from(active_shell);
        state.active_exec -= usize::from(matches!(active, Some(ChannelKind::Exec)));
        state.active_sftp -= usize::from(matches!(
            active,
            Some(ChannelKind::Sftp | ChannelKind::SharedSftp)
        ));
        self.transport.record_counts(&state);
    }

    fn abort(&self, reason: String, interrupted: Vec<OpenRequest>) {
        tracing::debug!(transport_id = ?self.transport.id, %reason, "SSH transport disconnected");
        {
            let mut state = self.transport.state.lock().unwrap();
            self.disconnected.send_replace(Some(reason.clone()));
            self.pty_requests.close();
            self.background_requests.close();
            state.active_shells = 0;
            state.active_exec = 0;
            state.active_sftp = 0;
            state.live_channels = 0;
            state.cached_channels = 0;
        }
        self.updates.close();
        for request in interrupted {
            request.transport_closed(&reason);
        }
        while let Ok(request) = self
            .pty_requests
            .try_recv()
            .or_else(|_| self.background_requests.try_recv())
        {
            request.transport_closed(&reason);
        }
        while let Ok(update) = self.updates.try_recv() {
            if let ChannelUpdate::Finished { io, .. } = update {
                io.finish(Ok(reason.clone()));
            }
        }
    }
}

async fn wait_for_idle_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

type OpenResult = Result<Channel<client::Msg>, russh::Error>;
type OpenConfirmation<'a> = Pin<Box<dyn Future<Output = OpenResult> + Send + 'a>>;

#[derive(Clone, Copy)]
enum OpenCancellation {
    Canceled(&'static str),
    TimedOut,
}

impl OpenCancellation {
    fn reason(self) -> &'static str {
        match self {
            Self::Canceled(reason) => reason,
            Self::TimedOut => "SSH channel open timed out",
        }
    }

    fn event(self) -> ChannelEvent {
        match self {
            Self::Canceled(_) => ChannelEvent::OpenCanceled,
            Self::TimedOut => ChannelEvent::OpenTimedOut,
        }
    }
}

enum OpenOutcome<'a> {
    Finished {
        request: OpenRequest,
        cancellation: Option<OpenCancellation>,
        result: OpenResult,
    },
    Detached {
        request: OpenRequest,
        cancellation: OpenCancellation,
        confirmation: OpenConfirmation<'a>,
    },
}

async fn confirm_open<'a>(
    client: &'a client::Handle<SessionHandler>,
    mut request: OpenRequest,
    timeline: &TransportTimeline,
) -> OpenOutcome<'a> {
    let mut confirmation: OpenConfirmation<'_> = Box::pin(client.channel_open_session());
    let deadline = request.deadline();
    let cancellation = tokio::select! {
        biased;
        result = &mut confirmation => return OpenOutcome::Finished { request, cancellation: None, result },
        () = wait_for_idle_deadline(deadline) => OpenCancellation::TimedOut,
        reason = request.wait_for_cancel() => OpenCancellation::Canceled(reason),
    };
    timeline.channel(Some(request.channel_kind()), None, cancellation.event());
    // russh still owns the on-wire request. Retain its receiver across the
    // grace period so a later confirmation can be explicitly closed.
    match timeout(OPEN_CANCEL_GRACE, &mut confirmation).await {
        Ok(result) => OpenOutcome::Finished {
            request,
            cancellation: Some(cancellation),
            result,
        },
        Err(_) => OpenOutcome::Detached {
            request,
            cancellation,
            confirmation,
        },
    }
}

struct OpenCleanup {
    kind: ChannelKind,
    permit: Option<BackgroundPermit>,
    // Retain live-channel accounting through a canceled open's first Close attempt.
    live: Option<bool>,
}

enum LateOpen<'a> {
    Confirmation(OpenConfirmation<'a>),
    Confirmed(Channel<client::Msg>),
    Retry(ClosingChannel),
}

enum LateClose<T> {
    Gone,
    Attempted { channel: T, outcome: ChannelEvent },
}

struct ClosingChannel {
    reader: ChannelReadHalf,
    writer: ChannelWriteHalf<client::Msg>,
}

async fn close_late_open(
    source: LateOpen<'_>,
    cleanup: OpenCleanup,
    timeline: &TransportTimeline,
) -> (OpenCleanup, LateClose<ClosingChannel>) {
    let kind = cleanup.kind;
    let channel = match source {
        LateOpen::Retry(channel) => {
            let result =
                close_unused_channel(channel, kind, timeline, LATE_CLOSE_RETRY_DELAY).await;
            return (cleanup, result);
        }
        LateOpen::Confirmed(channel) => channel,
        LateOpen::Confirmation(confirmation) => match confirmation.await {
            Ok(channel) => channel,
            Err(error) => {
                if !matches!(error, russh::Error::ChannelOpenFailure(_)) {
                    timeline.channel(Some(kind), None, ChannelEvent::OpenFailed);
                }
                return (cleanup, LateClose::Gone);
            }
        },
    };
    timeline.channel(Some(kind), Some(channel.id()), ChannelEvent::OpenConfirmed);
    let (reader, writer) = channel.split();
    let result = close_unused_channel(
        ClosingChannel { reader, writer },
        kind,
        timeline,
        Duration::ZERO,
    )
    .await;
    (cleanup, result)
}

async fn close_unused_channel(
    mut channel: ClosingChannel,
    kind: ChannelKind,
    timeline: &TransportTimeline,
    retry_delay: Duration,
) -> LateClose<ClosingChannel> {
    let queue_close = async {
        if !retry_delay.is_zero() {
            sleep(retry_delay).await;
        }
        close_outcome(channel.writer.close()).await
    };
    let peer_closed = async {
        // Drain the inbox while CLOSE waits for space in the russh command queue.
        while let Some(message) = channel.reader.wait().await {
            if matches!(message, ChannelMsg::Close) {
                break;
            }
        }
    };
    let outcome = tokio::select! {
        biased;
        // A busy inbound channel can consume the task's cooperative budget.
        event = queue_close => event,
        () = peer_closed => return LateClose::Gone,
    };
    timeline.channel(Some(kind), Some(channel.writer.id()), outcome);
    // A SendError means russh already closed its session command receiver.
    LateClose::Attempted { channel, outcome }
}

pub(super) async fn wait_for_disconnect(
    disconnected: &mut watch::Receiver<Option<String>>,
) -> String {
    match disconnected.wait_for(Option::is_some).await {
        Ok(reason) => reason.as_ref().unwrap().clone(),
        Err(_) => TRANSPORT_CLOSED.into(),
    }
}

pub(super) async fn resolve_transport_error(
    error: SshError,
    disconnected: &mut watch::Receiver<Option<String>>,
) -> SshError {
    // russh may close its channel queues before reporting the disconnect reason.
    if matches!(error, SshError::TransportClosed(_))
        || matches!(&error, SshError::ChannelIo { source, .. } if matches!(source.as_ref(), russh::Error::SendError))
    {
        return SshError::TransportClosed(wait_for_disconnect(disconnected).await);
    }
    error
}

async fn serve_shell(
    mut channel: Channel<client::Msg>,
    OpenChannel { pty, mut io }: OpenChannel,
    updates: Sender<ChannelUpdate>,
    mut disconnected: watch::Receiver<Option<String>>,
    timeline: Arc<TransportTimeline>,
) {
    let initialization = tokio::select! {
        biased;
        reason = wait_for_disconnect(&mut disconnected) => Ok(Some(reason)),
        reason = io.commands.wait_for_cancel(&io.events) => Ok(Some(reason.into())),
        result = initialize_shell(&mut channel, &pty, &io.events) => result.map(|()| None),
    };
    let (reader, writer) = channel.split();
    let mut active = false;
    let result = match initialization {
        Ok(None) => {
            let (ready, acknowledged) = oneshot::channel();
            let opened = ChannelUpdate::Opened {
                events: io.events.clone(),
                ready,
            };
            if updates.try_send(opened).is_ok() {
                active = true;
                tokio::select! {
                    biased;
                    reason = wait_for_disconnect(&mut disconnected) => Ok(reason),
                    result = async {
                        if acknowledged.await.is_err() {
                            return Err(ChannelError::Other(russh::Error::Disconnect.into()));
                        }
                        run_channel(reader, &writer, &mut io).await
                    } => result,
                }
            } else {
                drop(reader);
                Ok(wait_for_disconnect(&mut disconnected).await)
            }
        }
        Ok(Some(reason)) => {
            drop(reader);
            Ok(reason)
        }
        Err(error) => {
            drop(reader);
            Err(error.into())
        }
    };
    let result = match result {
        Err(ChannelError::Other(ref error))
            if matches!(
                error.downcast_ref::<russh::Error>(),
                Some(russh::Error::Disconnect | russh::Error::SendError)
            ) =>
        {
            Ok(wait_for_disconnect(&mut disconnected).await)
        }
        result => result,
    };

    close_channel(&writer, active, &timeline, ChannelKind::Pty).await;
    if let Err(error) = updates.try_send(ChannelUpdate::Finished { io, active, result })
        && let ChannelUpdate::Finished { io, .. } = error.into_inner()
    {
        io.finish(Ok(wait_for_disconnect(&mut disconnected).await));
    }
}

pub(super) async fn close_channel(
    writer: &ChannelWriteHalf<client::Msg>,
    send_eof: bool,
    timeline: &TransportTimeline,
    kind: ChannelKind,
) {
    let id = Some(writer.id());
    let record = |event| timeline.channel(Some(kind), id, event);
    shutdown_channel(send_eof, writer.eof(), writer.close(), record).await;
}

pub(super) async fn send_channel_eof(
    writer: &ChannelWriteHalf<client::Msg>,
    timeline: &TransportTimeline,
    kind: ChannelKind,
) -> ChannelEvent {
    let event = eof_outcome(writer.eof()).await;
    timeline.channel(Some(kind), Some(writer.id()), event);
    event
}

async fn eof_outcome<E>(eof: impl Future<Output = Result<(), E>>) -> ChannelEvent {
    match timeout(CHANNEL_EOF_TIMEOUT, eof).await {
        Ok(Ok(())) => ChannelEvent::LocalEofQueued,
        Ok(Err(_)) => ChannelEvent::LocalEofFailed,
        Err(_) => ChannelEvent::LocalEofTimedOut,
    }
}

async fn shutdown_channel<E>(
    send_eof: bool,
    eof: impl Future<Output = Result<(), E>>,
    close: impl Future<Output = Result<(), E>>,
    mut record: impl FnMut(ChannelEvent),
) {
    if send_eof {
        record(eof_outcome(eof).await);
    }
    // Close confirmed channels even if EOF could not be queued.
    record(close_outcome(close).await);
}

async fn close_outcome<E>(close: impl Future<Output = Result<(), E>>) -> ChannelEvent {
    match timeout(CHANNEL_CLOSE_TIMEOUT, close).await {
        Ok(Ok(())) => ChannelEvent::LocalCloseQueued,
        Ok(Err(_)) => ChannelEvent::LocalCloseFailed,
        Err(_) => ChannelEvent::LocalCloseTimedOut,
    }
}

async fn initialize_shell(
    channel: &mut Channel<client::Msg>,
    pty: &Pty,
    events: &Sender<SshEvent>,
) -> Result<()> {
    channel
        .request_pty(true, &pty.term, pty.cols, pty.rows, 0, 0, &[])
        .await
        .context("Could not request SSH PTY")?;
    expect_channel_reply(channel, events, "PTY").await?;
    channel
        .request_shell(true)
        .await
        .context("Could not request SSH shell")?;
    expect_channel_reply(channel, events, "shell").await
}

async fn expect_channel_reply(
    channel: &mut Channel<client::Msg>,
    events: &Sender<SshEvent>,
    request: &str,
) -> Result<()> {
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => bail!("SSH server rejected the {request} request"),
            Some(ChannelMsg::Close) => {
                bail!("SSH channel closed while requesting {request}")
            }
            None => return Err(russh::Error::Disconnect.into()),
            Some(message) => forward_channel_output(message, events)?,
        }
    }
}

async fn run_channel(
    reader: ChannelReadHalf,
    writer: &ChannelWriteHalf<client::Msg>,
    io: &mut ChannelIo,
) -> ChannelResult {
    // A write can itself be blocked on an SSH window, so poll both halves.
    let result = tokio::select! {
        () = io.events.closed() => Ok("SSH event receiver closed"),
        result = read_channel(reader, &io.events) => result,
        result = io.commands.write(writer) => result,
    };
    Ok(result?.into())
}

async fn read_channel(
    mut reader: ChannelReadHalf,
    events: &Sender<SshEvent>,
) -> Result<&'static str> {
    while let Some(message) = reader.wait().await {
        if matches!(message, ChannelMsg::Close) {
            return Ok("SSH channel closed by remote host");
        }
        // EOF only closes the peer's data stream. It can still send exit status.
        forward_channel_output(message, events)?;
    }
    Err(russh::Error::Disconnect.into())
}

fn forward_channel_output(message: ChannelMsg, events: &Sender<SshEvent>) -> Result<()> {
    let event = match message {
        ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => SshEvent::Data(data),
        ChannelMsg::ExitStatus { exit_status } => SshEvent::ExitStatus(exit_status),
        _ => return Ok(()),
    };
    if events.len() >= OUTPUT_BACKLOG {
        bail!("SSH channel closed because its output queue filled up");
    }
    events
        .try_send(event)
        .map_err(|_| anyhow::anyhow!("SSH event receiver closed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn late_close_queue_timeout_keeps_cleanup_and_background_slot_until_retry() {
        let id = TransportId::next();
        let actor = TransportActor::new(
            id,
            Arc::new(TransportTimeline::new(id)),
            TransportOptions {
                max_background_channels: 1,
                ..TransportOptions::default()
            },
        );
        let permit = BackgroundPermit {
            _permit: actor
                .transport
                .background_slots
                .clone()
                .acquire_owned()
                .await
                .unwrap(),
        };
        let (ready, response) = oneshot::channel();
        actor.transport.enqueue_open(OpenRequest::Exec {
            command: Vec::new(),
            options: ExecOptions::default(),
            deadline: Instant::now(),
            ready,
            permit,
        });
        let mut request = actor.background_requests.try_recv().unwrap();
        let cancellation = request.cancellation_at_confirmation().unwrap();
        assert!(matches!(cancellation, OpenCancellation::TimedOut));
        let cleanup = actor.track_open_cleanup(request, cancellation, false);
        assert!(matches!(
            response.await.unwrap(),
            Err(SshError::Timeout { .. })
        ));
        let (writer, mut queue) = tokio::sync::mpsc::channel(1);
        writer.try_send(()).unwrap();

        let outcome = close_outcome(writer.send(())).await;
        assert_eq!(outcome, ChannelEvent::LocalCloseTimedOut);
        let (cleanup, writer) = actor
            .finish_cleanup_attempt(
                cleanup,
                LateClose::Attempted {
                    channel: writer,
                    outcome,
                },
            )
            .expect("timed out CLOSE must stay tracked");
        assert_eq!(actor.cleanup_counts.borrow().background, 1);
        assert_eq!(actor.transport.background_slots.available_permits(), 0);
        assert!(matches!(
            actor.transport.open_sftp().now_or_never(),
            Some(Err(SshError::OpenCleanupSaturated))
        ));

        queue.recv().await.unwrap();
        let outcome = close_outcome(writer.send(())).await;
        assert_eq!(outcome, ChannelEvent::LocalCloseQueued);
        assert!(
            actor
                .finish_cleanup_attempt(
                    cleanup,
                    LateClose::Attempted {
                        channel: writer,
                        outcome
                    }
                )
                .is_none()
        );
        assert_eq!(queue.try_recv(), Ok(()));
        assert_eq!(actor.cleanup_counts.borrow().background, 0);
        assert_eq!(actor.transport.background_slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn channel_close_retains_its_budget_after_eof_times_out() {
        let mut events = Vec::new();
        shutdown_channel(
            true,
            std::future::pending::<Result<(), russh::Error>>(),
            async {
                tokio::time::sleep(CHANNEL_EOF_TIMEOUT).await;
                Ok(())
            },
            |event| events.push(event),
        )
        .await;
        assert_eq!(
            events,
            [
                ChannelEvent::LocalEofTimedOut,
                ChannelEvent::LocalCloseQueued
            ]
        );
    }
}

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use async_channel::{Receiver, Sender};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Disconnect, client};
use tokio::runtime::Handle;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot, watch};
use tokio::time::{Instant, sleep_until};

use super::{
    COMMAND_CAPACITY, ConnectionPhase, EVENT_CAPACITY, ExecChannel, ExecOptions, ExecResult,
    RemoteFs, SHUTDOWN_TIMEOUT, SessionHandler, SshChannel, SshCommand, SshError, SshEvent,
    TransportGuard,
    exec::serve_exec,
    sftp::{DEFAULT_SFTP_IDLE_TIMEOUT, OPERATION_TIMEOUT, SharedSftp, serve_sftp},
};

// russh waits for a bounded inbox on each channel inside its connection loop.
// Drain that inbox independently of the pane and cap the extra output backlog.
const OUTPUT_BACKLOG: usize = 2048;
pub(super) const TRANSPORT_CLOSED: &str = "SSH transport closed";
const SFTP_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MAX_BACKGROUND_CHANNELS: usize = 4;

/// Identifier for one authenticated SSH connection in this process.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TransportId(u64);

impl TransportId {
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
    requests: Sender<OpenRequest>,
    state: Arc<Mutex<TransportState>>,
    disconnected: watch::Receiver<Option<String>>,
    background_slots: Arc<Semaphore>,
    admission_finished: Arc<Notify>,
    pub(super) shared_sftp: Arc<SharedSftp>,
}

impl SshTransport {
    pub fn id(&self) -> TransportId {
        self.id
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
        let (permit, admission) = self.acquire_background(deadline, "exec", true).await?;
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
        let (permit, admission) = self.acquire_background(deadline, "SFTP", false).await?;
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
        yield_cached_sftp: bool,
    ) -> Result<(BackgroundPermit, BackgroundAdmission<'_>), SshError> {
        let admission = self.begin_background_admission()?;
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
        let acquire = self.background_slots.clone().acquire_owned();
        tokio::pin!(acquire);
        loop {
            tokio::select! {
                biased;
                reason = wait_for_disconnect(&mut disconnected) => {
                    return Err(SshError::TransportClosed(reason));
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

    fn begin_background_admission(&self) -> Result<BackgroundAdmission<'_>, SshError> {
        // A request waiting for a slot can still use the connection after
        // the channel holding that slot has closed.
        let mut state = self.state.lock().unwrap();
        if let Some(reason) = self.closed_reason() {
            return Err(SshError::TransportClosed(reason));
        }
        state.background_admissions += 1;
        Ok(BackgroundAdmission(self))
    }

    pub(super) fn closed_reason(&self) -> Option<String> {
        self.disconnected.borrow().clone()
    }

    pub(super) async fn wait_closed(&self) -> String {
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
        match self.requests.try_send(request) {
            Ok(()) => {
                state.live_channels += 1;
                state.cached_channels += usize::from(cached);
            }
            Err(error) => error.into_inner().transport_closed(
                &self
                    .closed_reason()
                    .unwrap_or_else(|| TRANSPORT_CLOSED.into()),
            ),
        }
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

#[derive(Debug, Default)]
struct TransportState {
    active_shells: usize,
    // Includes queued opens, confirmations on the wire, and confirmed channels.
    live_channels: usize,
    cached_channels: usize,
    background_admissions: usize,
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

    fn open_failed(self, error: russh::Error, canceled: Option<&'static str>) {
        match self {
            Self::Shell(request) => request.io.finish(match (canceled, error) {
                (Some(reason), _) => Ok(reason.into()),
                (None, russh::Error::ChannelOpenFailure(reason)) => {
                    Err(ChannelError::Rejected(reason))
                }
                (None, error) => Err(anyhow::Error::new(error)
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
    },
}

struct TransportActor {
    transport: SshTransport,
    requests: Receiver<OpenRequest>,
    updates: Receiver<ChannelUpdate>,
    update_tx: Sender<ChannelUpdate>,
    disconnected: watch::Sender<Option<String>>,
    disconnect_reason: Arc<OnceLock<String>>,
}

pub(super) async fn run_transport(
    mut client: client::Handle<SessionHandler>,
    guard: TransportGuard,
    mut connection_ended: oneshot::Receiver<()>,
    initial: OpenChannel,
    id: TransportId,
    disconnect_reason: Arc<OnceLock<String>>,
    options: TransportOptions,
) {
    let (request_tx, requests) = async_channel::unbounded();
    let (update_tx, updates) = async_channel::unbounded();
    let (disconnected, connection_status) = watch::channel(None);
    let actor = TransportActor {
        transport: SshTransport {
            id,
            requests: request_tx,
            state: Arc::default(),
            disconnected: connection_status,
            background_slots: Arc::new(Semaphore::new(options.max_background_channels)),
            admission_finished: Arc::new(Notify::new()),
            shared_sftp: Arc::new(SharedSftp::new(
                id,
                options.sftp_idle_timeout,
                options.sftp_operation_timeout,
            )),
        },
        requests,
        updates,
        update_tx,
        disconnected,
        disconnect_reason,
    };
    actor.transport.enqueue_open(OpenRequest::Shell(initial));

    if let Some(interrupted) = actor.run(&client, &mut connection_ended).await {
        let result = (&mut client).await;
        let reason = actor
            .disconnect_reason
            .get()
            .cloned()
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
    let flushed = match tokio::time::timeout(SHUTDOWN_TIMEOUT, shutdown).await {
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
    /// Return interrupted opens when the peer disconnects, or `None` when idle.
    async fn run(
        &self,
        client: &client::Handle<SessionHandler>,
        connection_ended: &mut oneshot::Receiver<()>,
    ) -> Option<Vec<OpenRequest>> {
        // Confirmation borrows the russh handle. Poll opens independently so a
        // delayed response cannot hold up other channel requests.
        let mut opens = FuturesUnordered::new();
        let mut sftp_changes = self.transport.shared_sftp.subscribe();
        let transport_id = self.transport.id;
        let mut interrupted = loop {
            if client.is_closed() || self.disconnect_reason.get().is_some() {
                break Vec::new();
            }
            if self.stop_if_idle() {
                return None;
            }
            let idle_deadline = self.transport.shared_sftp.idle_deadline();
            tokio::select! {
                biased;
                _ = &mut *connection_ended => break Vec::new(),
                Ok(update) = self.updates.recv() => self.handle_update(update),
                Some((request, canceled, result)) = opens.next(), if !opens.is_empty() => {
                    match result {
                        Ok(channel) => self.serve(channel, request, canceled),
                        Err(_) if client.is_closed() || self.disconnect_reason.get().is_some() => {
                            break vec![request];
                        }
                        Err(error) => {
                            tracing::warn!(?transport_id, kind = request.kind(), %error, "SSH session channel open failed");
                            self.channel_finished(false, request.is_cached());
                            request.open_failed(error, canceled);
                        }
                    }
                }
                () = self.transport.admission_finished.notified() => {},
                _ = sftp_changes.changed() => {},
                () = wait_for_idle_deadline(idle_deadline) => {
                    self.transport.shared_sftp.evict_expired();
                }
                Ok(request) = self.requests.recv() => {
                    if request.prepare() {
                        tracing::debug!(?transport_id, kind = request.kind(), "Opening SSH session channel");
                        opens.push(confirm_open(client, request));
                    } else {
                        self.channel_finished(false, request.is_cached());
                        request.transport_closed("SSH channel open canceled");
                    }
                }
            }
        };

        // Once russh releases the session, its open confirmation inboxes close too.
        while let Some((request, _, _)) = opens.next().await {
            interrupted.push(request);
        }
        Some(interrupted)
    }

    fn stop_if_idle(&self) -> bool {
        let state = self.transport.state.lock().unwrap();
        if state.live_channels == 0 && state.background_admissions == 0 {
            self.disconnected
                .send_replace(Some(TRANSPORT_CLOSED.into()));
            self.requests.close();
            return true;
        }
        if state.cached_channels > 0 && state.live_channels == state.cached_channels {
            self.transport.shared_sftp.evict_if_idle();
        }
        false
    }

    fn serve(
        &self,
        channel: Channel<client::Msg>,
        request: OpenRequest,
        canceled: Option<&'static str>,
    ) {
        let disconnected = self.disconnected.subscribe();
        let channel_id = channel.id();
        tracing::debug!(transport_id = ?self.transport.id, ?channel_id, kind = request.kind(), "SSH session channel confirmed");
        let cached = request.is_cached();
        match request {
            OpenRequest::Shell(request) => {
                tokio::spawn(serve_shell(
                    channel,
                    request,
                    canceled,
                    self.update_tx.clone(),
                    disconnected,
                ));
            }
            OpenRequest::Exec { permit, .. } | OpenRequest::Sftp { permit, .. }
                if canceled.is_some() =>
            {
                self.spawn_background(permit, cached, channel_id, async move {
                    let (reader, writer) = channel.split();
                    drop(reader);
                    close_channel(&writer, false).await;
                });
            }
            OpenRequest::Exec {
                command,
                options,
                deadline,
                ready,
                permit,
            } => {
                self.spawn_background(
                    permit,
                    false,
                    channel_id,
                    serve_exec(channel, command, options, deadline, ready, disconnected),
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
                    permit,
                    cache.is_some(),
                    channel_id,
                    serve_sftp(channel, ready, deadline, disconnected, cache),
                );
            }
        }
    }

    fn spawn_background(
        &self,
        permit: BackgroundPermit,
        cached: bool,
        channel_id: russh::ChannelId,
        channel: impl Future<Output = ()> + Send + 'static,
    ) {
        let updates = self.update_tx.clone();
        let transport_id = self.transport.id;
        tokio::spawn(async move {
            channel.await;
            tracing::debug!(?transport_id, ?channel_id, "SSH background channel closed");
            drop(permit);
            let _ = updates.try_send(ChannelUpdate::BackgroundFinished { cached });
        });
    }

    fn handle_update(&self, update: ChannelUpdate) {
        match update {
            ChannelUpdate::Opened { events, ready } => {
                self.transport.state.lock().unwrap().active_shells += 1;
                tracing::debug!(transport_id = ?self.transport.id, "SSH PTY shell ready");
                let _ = events.try_send(SshEvent::Phase(ConnectionPhase::Connected));
                let _ = events.try_send(SshEvent::TransportReady(self.transport.clone()));
                let _ = ready.send(());
            }
            ChannelUpdate::Finished { io, active, result } => {
                tracing::debug!(transport_id = ?self.transport.id, ?result, "SSH PTY channel closed");
                self.channel_finished(active, false);
                io.finish(result);
            }
            ChannelUpdate::BackgroundFinished { cached } => self.channel_finished(false, cached),
        }
    }

    fn channel_finished(&self, active_shell: bool, cached: bool) {
        let mut state = self.transport.state.lock().unwrap();
        state.live_channels -= 1;
        state.cached_channels -= usize::from(cached);
        state.active_shells -= usize::from(active_shell);
    }

    fn abort(&self, reason: String, interrupted: Vec<OpenRequest>) {
        tracing::debug!(transport_id = ?self.transport.id, %reason, "SSH transport disconnected");
        {
            let mut state = self.transport.state.lock().unwrap();
            self.disconnected.send_replace(Some(reason.clone()));
            self.requests.close();
            state.active_shells = 0;
            state.live_channels = 0;
            state.cached_channels = 0;
        }
        self.updates.close();
        for request in interrupted {
            request.transport_closed(&reason);
        }
        while let Ok(request) = self.requests.try_recv() {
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

async fn confirm_open(
    client: &client::Handle<SessionHandler>,
    mut request: OpenRequest,
) -> (
    OpenRequest,
    Option<&'static str>,
    Result<Channel<client::Msg>, russh::Error>,
) {
    let confirmation = client.channel_open_session();
    tokio::pin!(confirmation);
    tokio::select! {
        biased;
        result = &mut confirmation => (request, None, result),
        reason = request.wait_for_cancel() => {
            // Keep polling a canceled open so a late confirmation is explicitly closed.
            (request, Some(reason), confirmation.await)
        }
    }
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
    canceled: Option<&'static str>,
    updates: Sender<ChannelUpdate>,
    mut disconnected: watch::Receiver<Option<String>>,
) {
    let initialization = if let Some(reason) = canceled {
        Ok(Some(reason.into()))
    } else {
        tokio::select! {
            biased;
            reason = wait_for_disconnect(&mut disconnected) => Ok(Some(reason)),
            reason = io.commands.wait_for_cancel(&io.events) => Ok(Some(reason.into())),
            result = initialize_shell(&mut channel, &pty, &io.events) => result.map(|()| None),
        }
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

    close_channel(&writer, active).await;
    if let Err(error) = updates.try_send(ChannelUpdate::Finished { io, active, result })
        && let ChannelUpdate::Finished { io, .. } = error.into_inner()
    {
        io.finish(Ok(wait_for_disconnect(&mut disconnected).await));
    }
}

async fn close_channel(writer: &ChannelWriteHalf<client::Msg>, send_eof: bool) {
    let shutdown = async {
        if send_eof {
            let _ = writer.eof().await;
        }
        // Close confirmed channels even when a setup request was never sent.
        let _ = writer.close().await;
    };
    let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, shutdown).await;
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

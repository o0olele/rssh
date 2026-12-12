use std::{
    collections::VecDeque,
    future::pending,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

use async_channel::{Receiver, Sender};
use bytes::Bytes;
use parking_lot::Mutex;
use rssh_config::AppSettings;
use rssh_ssh::{
    ChannelOpenFailure, ConnectionPhase, HostKeyChallenge, KeyboardInteractiveChallenge,
    SshCommand, SshConnectConfig, SshEvent, SshSessionHandle, SshTransport, TransportDiagnostics,
    spawn_ssh_session,
};
use rssh_terminal::TerminalEngine;
use rssh_zmodem::{
    CancellationToken, ConflictAction, ConflictDecision, ConflictInfo, StreamDetector, StreamEvent,
    TransferDirection, TransferId, TransferIo, TransferOutcome, TransferProgress, TransferStatus,
    ZmodemTrigger, run_zmodem_download, run_zmodem_download_with_selection, run_zmodem_upload,
    run_zmodem_upload_with_selection,
};
use tokio::{
    runtime::{Builder, Runtime},
    sync::{oneshot, watch},
    time::Instant,
};

const VIEW_CAPACITY: usize = 32;
const INPUT_CAPACITY: usize = 64;
const WIRE_CAPACITY: usize = 4;
const HANDSHAKE_WAIT: Duration = Duration::from_secs(30);

pub fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .enable_all()
            .thread_name("rssh-io")
            .build()
            .expect("start the RSSH Tokio runtime")
    })
}

#[derive(Debug)]
pub enum SessionEvent {
    Phase(ConnectionPhase),
    Connected(SshTransport),
    ChannelOpenFailed(ChannelOpenFailure),
    HostKeyChallenge(HostKeyChallenge),
    KeyboardInteractiveChallenge(KeyboardInteractiveChallenge),
    TerminalChanged,
    Error(String),
    ExitStatus(u32),
    Disconnected(String),
    SelectFiles(oneshot::Sender<Vec<PathBuf>>),
    SelectDirectory(oneshot::Sender<Option<PathBuf>>),
    Conflict {
        info: ConflictInfo,
        responder: oneshot::Sender<ConflictDecision>,
    },
    TransferProgress(TransferProgress),
    TransferFinished {
        direction: TransferDirection,
        status: TransferStatus,
        paths: Vec<PathBuf>,
    },
}

#[derive(Clone)]
pub struct PaneInput {
    commands: Sender<Input>,
    grid: watch::Sender<(u32, u32)>,
    transfer_cancel: Arc<Mutex<Option<CancellationToken>>>,
}

impl PaneInput {
    pub fn send_input(&self, bytes: Vec<u8>) -> bool {
        if bytes.is_empty() || self.transfer_cancel.lock().is_some() {
            return false;
        }
        self.commands.try_send(Input::Write(bytes)).is_ok()
    }

    pub fn resize(&self, cols: usize, rows: usize) {
        let dimensions = (cols as u32, rows as u32);
        self.grid.send_if_modified(|current| {
            let changed = *current != dimensions;
            *current = dimensions;
            changed
        });
    }
}

pub struct PaneSession {
    pub terminal: Arc<Mutex<TerminalEngine>>,
    pub phase: ConnectionPhase,
    pub steps: Vec<ConnectionPhase>,
    pub last_error: Option<String>,
    pub channel_open_failure: Option<ChannelOpenFailure>,
    pub is_clone: bool,
    pub exit_status: Option<u32>,
    pub transfer: Option<TransferProgress>,
    transport: Option<SshTransport>,
    transport_diagnostics: Option<TransportDiagnostics>,
    disconnect_reason: Option<String>,
    input: PaneInput,
    download: watch::Sender<DownloadDefaults>,
    shutdown: CancellationToken,
}

impl PaneSession {
    #[cfg(all(test, target_os = "windows"))]
    pub(crate) fn connected_for_test(
        settings: &AppSettings,
    ) -> (
        Self,
        impl Fn() -> Result<Vec<u8>, async_channel::TryRecvError> + use<>,
    ) {
        let (commands, receiver) = async_channel::bounded(INPUT_CAPACITY);
        let (grid, _) = watch::channel((80, 24));
        let (download, _) = watch::channel(DownloadDefaults::from(settings));
        let session = Self {
            terminal: Arc::new(Mutex::new(TerminalEngine::new(80, 24))),
            phase: ConnectionPhase::Connected,
            steps: vec![ConnectionPhase::Connected],
            last_error: None,
            channel_open_failure: None,
            is_clone: false,
            exit_status: None,
            transfer: None,
            transport: None,
            transport_diagnostics: None,
            disconnect_reason: None,
            input: PaneInput {
                commands,
                grid,
                transfer_cancel: Arc::new(Mutex::new(None)),
            },
            download,
            shutdown: CancellationToken::new(),
        };
        let receive_write = move || match receiver.try_recv()? {
            Input::Write(bytes) => Ok(bytes),
            _ => panic!("expected a terminal input write"),
        };
        (session, receive_write)
    }

    #[cfg(all(test, target_os = "windows"))]
    pub(crate) fn begin_transfer_for_test(&self) -> CancellationToken {
        let cancellation = CancellationToken::new();
        *self.input.transfer_cancel.lock() = Some(cancellation.clone());
        cancellation
    }

    pub fn connect(
        config: SshConnectConfig,
        settings: &AppSettings,
    ) -> (Self, Receiver<SessionEvent>) {
        let dimensions = (config.cols, config.rows);
        let ssh = spawn_ssh_session(runtime().handle(), config);
        Self::start(ssh, dimensions, settings, false)
    }

    pub fn connect_cloned(
        transport: SshTransport,
        dimensions: (u32, u32),
        settings: &AppSettings,
    ) -> (Self, Receiver<SessionEvent>) {
        let (cols, rows) = dimensions;
        let ssh =
            transport.open_shell_channel(runtime().handle(), cols, rows, "xterm-256color".into());
        Self::start(ssh, dimensions, settings, true)
    }

    fn start(
        ssh: SshSessionHandle,
        dimensions: (u32, u32),
        settings: &AppSettings,
        is_clone: bool,
    ) -> (Self, Receiver<SessionEvent>) {
        let (cols, rows) = dimensions;
        let terminal = Arc::new(Mutex::new(TerminalEngine::new(
            cols as usize,
            rows as usize,
        )));
        let (view, events) = async_channel::bounded(VIEW_CAPACITY);
        let (commands, input) = async_channel::bounded(INPUT_CAPACITY);
        let (grid, sizes) = watch::channel(dimensions);
        let (download, defaults) = watch::channel(DownloadDefaults::from(settings));
        let transfer_cancel = Arc::new(Mutex::new(None));
        let shutdown = CancellationToken::new();
        let worker = Worker {
            terminal: terminal.clone(),
            view: view.clone(),
            ssh,
            input,
            sizes,
            defaults,
            transfer_cancel: transfer_cancel.clone(),
            next_download: None,
        };
        let lifetime = shutdown.clone();
        let active_transfer = transfer_cancel.clone();
        runtime().spawn(async move {
            tokio::select! {
                () = lifetime.cancelled() => {},
                () = view.closed() => {},
                () = worker.run() => {},
            }
            active_transfer.lock().take();
        });

        (
            Self {
                terminal,
                phase: if is_clone {
                    ConnectionPhase::OpeningPty
                } else {
                    ConnectionPhase::ConnectingTcp
                },
                steps: Vec::new(),
                last_error: None,
                channel_open_failure: None,
                is_clone,
                exit_status: None,
                transfer: None,
                transport: None,
                transport_diagnostics: None,
                disconnect_reason: None,
                input: PaneInput {
                    commands,
                    grid,
                    transfer_cancel,
                },
                download,
                shutdown,
            },
            events,
        )
    }

    pub fn input(&self) -> PaneInput {
        self.input.clone()
    }

    pub fn send_input(&self, bytes: Vec<u8>) -> bool {
        self.input.send_input(bytes)
    }

    pub fn transport(&self) -> Option<&SshTransport> {
        self.transport
            .as_ref()
            .filter(|_| self.phase == ConnectionPhase::Connected)
    }

    /// The transport's diagnostic handle remains available after the pane disconnects.
    pub fn transport_diagnostics(&self) -> Option<&TransportDiagnostics> {
        self.transport_diagnostics.as_ref()
    }

    /// Terminal display text. The transport handle provides the sanitized summary.
    pub fn disconnect_reason(&self) -> Option<&str> {
        self.disconnect_reason.as_deref()
    }

    pub fn update(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::Phase(phase) => self.set_phase(*phase),
            SessionEvent::Connected(transport) => {
                self.transport_diagnostics = Some(transport.diagnostics());
                self.transport = Some(transport.clone());
                self.set_phase(ConnectionPhase::Connected);
            }
            SessionEvent::ChannelOpenFailed(reason) => {
                self.last_error = Some(reason.description().into());
                self.channel_open_failure = Some(reason.clone());
            }
            SessionEvent::Error(error) => self.last_error = Some(error.clone()),
            SessionEvent::ExitStatus(status) => self.exit_status = Some(*status),
            SessionEvent::Disconnected(reason) => {
                self.disconnect_reason = Some(reason.clone());
                self.set_phase(ConnectionPhase::Disconnected);
            }
            SessionEvent::TransferProgress(progress)
                if self.phase != ConnectionPhase::Disconnected =>
            {
                self.transfer = Some(progress.clone());
            }
            SessionEvent::TransferFinished { .. } => self.transfer = None,
            _ => {}
        }
    }

    fn set_phase(&mut self, phase: ConnectionPhase) {
        self.phase = phase;
        if self.steps.last() != Some(&phase) {
            self.steps.push(phase);
        }
        if phase == ConnectionPhase::Disconnected {
            self.transfer = None;
            self.transport = None;
        }
    }

    pub fn queue_upload(&self, files: Vec<PathBuf>) -> bool {
        self.phase == ConnectionPhase::Connected
            && !files.is_empty()
            && self.input.transfer_cancel.lock().is_none()
            && self.input.commands.try_send(Input::Upload(files)).is_ok()
    }

    pub fn cancel_transfer(&self) -> bool {
        let transfer = self.input.transfer_cancel.lock();
        if let Some(cancellation) = transfer.as_ref() {
            cancellation.cancel();
            return true;
        }
        false
    }

    pub fn set_next_download_directory(&self, directory: PathBuf) -> bool {
        self.input
            .commands
            .try_send(Input::DownloadDirectory(directory))
            .is_ok()
    }

    pub fn update_download_settings(&self, settings: &AppSettings) {
        self.download.send_replace(DownloadDefaults::from(settings));
    }
}

impl Drop for PaneSession {
    fn drop(&mut self) {
        self.input.commands.close();
        self.shutdown.cancel();
    }
}

enum Input {
    Write(Vec<u8>),
    Upload(Vec<PathBuf>),
    DownloadDirectory(PathBuf),
}

struct PendingUpload {
    files: Vec<PathBuf>,
    id: TransferId,
    cancel: CancellationToken,
    deadline: Instant,
}

impl PendingUpload {
    async fn wait_for_clear(upload: Option<&Self>) -> TransferStatus {
        let Some(upload) = upload else {
            return pending().await;
        };
        tokio::select! {
            () = upload.cancel.cancelled() => TransferStatus::Cancelled,
            () = tokio::time::sleep_until(upload.deadline) =>
                TransferStatus::Failed("The remote shell did not start rz".into()),
        }
    }
}

struct DownloadDefaults {
    fixed_directory: Option<PathBuf>,
}

impl From<&AppSettings> for DownloadDefaults {
    fn from(settings: &AppSettings) -> Self {
        Self {
            fixed_directory: settings
                .default_download_dir
                .clone()
                .filter(|_| settings.always_use_download_dir),
        }
    }
}

struct Worker {
    terminal: Arc<Mutex<TerminalEngine>>,
    view: Sender<SessionEvent>,
    ssh: SshSessionHandle,
    input: Receiver<Input>,
    sizes: watch::Receiver<(u32, u32)>,
    defaults: watch::Receiver<DownloadDefaults>,
    transfer_cancel: Arc<Mutex<Option<CancellationToken>>>,
    next_download: Option<PathBuf>,
}

impl Worker {
    async fn run(mut self) {
        let mut detector = StreamDetector::new();
        let mut outcome: Option<TransferOutcome> = None;
        let mut replay = VecDeque::new();
        let mut upload = None;

        loop {
            let event = if let Some(bytes) = replay.pop_front() {
                Ok(SshEvent::Data(bytes))
            } else {
                tokio::select! {
                    event = self.ssh.events.recv() => event,
                    input = self.input.recv() => {
                        match input {
                            Ok(Input::Write(bytes)) if upload.is_none() => self.write(bytes).await,
                            Ok(Input::Upload(files)) if upload.is_none() =>
                                upload = Some(self.start_upload(files).await),
                            Ok(Input::DownloadDirectory(directory)) =>
                                self.next_download = Some(directory),
                            Ok(_) => {},
                            Err(_) => break,
                        }
                        continue;
                    }
                    result = self.sizes.changed() => {
                        if result.is_ok() {
                            self.resize().await;
                        }
                        continue;
                    }
                    status = PendingUpload::wait_for_clear(upload.as_ref()) => {
                        if status == TransferStatus::Cancelled {
                            self.write(vec![3]).await;
                        }
                        upload = None;
                        self.finish_transfer(TransferDirection::Upload, status, Vec::new()).await;
                        continue;
                    }
                }
            };

            let Ok(event) = event else { break };
            let SshEvent::Data(mut data) = event else {
                if let SshEvent::Disconnected(reason) = event {
                    if let Some(outcome) = &mut outcome {
                        let literal = outcome.flush_terminal();
                        self.advance(&literal).await;
                    }
                    self.advance(&detector.flush_terminal()).await;
                    self.emit(SessionEvent::Disconnected(reason)).await;
                    break;
                }
                self.forward(event).await;
                continue;
            };

            if let Some(outcome) = &mut outcome {
                data = outcome.resume_terminal(&data);
            }
            let mut started = None;
            for event in detector.push(&data) {
                match event {
                    StreamEvent::Terminal(bytes) => self.advance(&bytes).await,
                    StreamEvent::Started(trigger) => started = Some(trigger),
                    StreamEvent::Protocol(bytes) => {
                        let trigger = started.expect("protocol takeover includes a trigger");
                        let mut result = self.transfer(trigger, bytes, upload.take()).await;
                        detector.restore_pass_through();
                        self.advance(&result.outcome.terminal_bytes).await;
                        if let Some(reason) = result.disconnect {
                            let literal = result.outcome.flush_terminal();
                            self.advance(&literal).await;
                            self.emit(SessionEvent::Disconnected(reason)).await;
                            return;
                        }
                        result.replay.append(&mut replay);
                        replay = result.replay;
                        outcome = Some(result.outcome);
                    }
                    StreamEvent::Cancelled if upload.take().is_some() => {
                        self.finish_transfer(
                            TransferDirection::Upload,
                            TransferStatus::Cancelled,
                            Vec::new(),
                        )
                        .await;
                    }
                    StreamEvent::Cancelled | StreamEvent::ModemClose => {}
                }
            }
        }
    }

    async fn start_upload(&self, files: Vec<PathBuf>) -> PendingUpload {
        let total = files.len();
        let upload = PendingUpload {
            files,
            id: TransferId::new(),
            cancel: CancellationToken::new(),
            deadline: Instant::now() + HANDSHAKE_WAIT,
        };
        *self.transfer_cancel.lock() = Some(upload.cancel.clone());
        self.write(StreamDetector::manual_upload_command().to_vec())
            .await;
        self.emit(SessionEvent::TransferProgress(TransferProgress {
            id: upload.id,
            direction: TransferDirection::Upload,
            file_name: String::new(),
            file_index: 0,
            total_files: Some(total),
            bytes_transferred: 0,
            file_total_bytes: None,
            throughput_bps: 0.0,
            eta_secs: None,
            status: TransferStatus::Pending,
            saved_paths: Vec::new(),
        }))
        .await;
        upload
    }

    async fn transfer(
        &mut self,
        trigger: ZmodemTrigger,
        first: Vec<u8>,
        upload: Option<PendingUpload>,
    ) -> TransferResult {
        let direction = match trigger {
            ZmodemTrigger::RemoteReceive => TransferDirection::Upload,
            ZmodemTrigger::RemoteSend => TransferDirection::Download,
        };
        let upload = upload.filter(|_| direction == TransferDirection::Upload);
        let (id, cancel, files) = upload.map_or_else(
            || (TransferId::new(), CancellationToken::new(), None),
            |upload| (upload.id, upload.cancel, Some(upload.files)),
        );
        *self.transfer_cancel.lock() = Some(cancel.clone());
        let (wire_in, wire_rx) = async_channel::bounded(WIRE_CAPACITY);
        let (wire_tx, wire_out) = async_channel::bounded(WIRE_CAPACITY);
        let (progress_tx, progress) = async_channel::bounded(VIEW_CAPACITY);
        let io = TransferIo {
            id,
            wire_rx: wire_rx.clone(),
            wire_tx,
            cancel: cancel.clone(),
            progress_tx,
        };

        // The parser receives the detected handshake before any later SSH bytes.
        wire_in
            .try_send(first.into())
            .expect("empty ZMODEM channel");
        let defaults = if direction == TransferDirection::Download {
            let fixed = self.defaults.borrow().fixed_directory.clone();
            self.next_download.take().or(fixed)
        } else {
            None
        };
        let mut source_paths = Vec::new();
        let mut disconnect = None;
        let mut next_wire: Option<Bytes> = None;
        let mut next_write: Option<Bytes> = None;
        let mut wire_closed = false;
        let mut progress_closed = false;
        let outcome = {
            let transfer = run_transfer(
                direction,
                io,
                files,
                defaults,
                self.view.clone(),
                &mut source_paths,
            );
            tokio::pin!(transfer);
            loop {
                tokio::select! {
                    result = &mut transfer => break result,
                    message = wire_out.recv(), if !wire_closed && next_write.is_none() => {
                        match message {
                            Ok(bytes) => next_write = Some(bytes),
                            Err(_) => wire_closed = true,
                        }
                    }
                    _ = async {
                        let bytes = next_write.as_ref().expect("pending ZMODEM write").clone();
                        self.ssh.commands.send(SshCommand::Write(bytes)).await
                    }, if next_write.is_some() => next_write = None,
                    event = progress.recv(), if !progress_closed => {
                        match event {
                            Ok(event) => { let _ = self.view.try_send(SessionEvent::TransferProgress(event)); }
                            Err(_) => progress_closed = true,
                        }
                    }
                    result = self.input.recv() => {
                        if let Ok(Input::DownloadDirectory(directory)) = result {
                            self.next_download = Some(directory);
                        }
                    }
                    result = self.sizes.changed() => {
                        if result.is_ok() { self.resize().await; }
                    }
                    result = async {
                        wire_in.send(next_wire.as_ref().expect("pending ZMODEM data").clone()).await
                    }, if next_wire.is_some() => {
                        if result.is_ok() { next_wire = None; }
                    }
                    event = self.ssh.events.recv(), if next_wire.is_none() && disconnect.is_none() => {
                        match event {
                            Ok(SshEvent::Data(data)) => next_wire = Some(data),
                            Ok(SshEvent::Disconnected(reason)) => {
                                disconnect = Some(reason);
                                wire_in.close();
                                cancel.cancel();
                            }
                            Ok(event) => self.forward(event).await,
                            Err(_) => {
                                disconnect = Some("SSH transport closed".into());
                                wire_in.close();
                                cancel.cancel();
                            }
                        }
                    }
                }
            }
        };

        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            let writes = std::iter::from_fn(|| wire_out.try_recv().ok());
            for bytes in next_write.into_iter().chain(writes) {
                if self
                    .ssh
                    .commands
                    .send(SshCommand::Write(bytes))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        })
        .await;
        let mut replay = VecDeque::new();
        while let Ok(bytes) = wire_rx.try_recv() {
            replay.push_back(bytes);
        }
        replay.extend(next_wire);
        let paths = if direction == TransferDirection::Upload
            && outcome.status == TransferStatus::Completed
        {
            source_paths
        } else {
            outcome.saved_paths.clone()
        };
        self.finish_transfer(direction, outcome.status.clone(), paths)
            .await;
        TransferResult {
            outcome,
            replay,
            disconnect,
        }
    }

    async fn resize(&mut self) {
        let (cols, rows) = *self.sizes.borrow_and_update();
        let _ = self
            .ssh
            .commands
            .send(SshCommand::Resize { cols, rows })
            .await;
    }

    async fn write(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self
                .ssh
                .commands
                .send(SshCommand::Write(bytes.into()))
                .await;
        }
    }

    async fn advance(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let writes = {
            let terminal = self.terminal.lock();
            terminal.advance_bytes(bytes);
            terminal.take_pending_writes()
        };
        for bytes in writes {
            self.write(bytes).await;
        }
        // The terminal grid is shared. An already queued UI event can repaint it.
        let _ = self.view.try_send(SessionEvent::TerminalChanged);
    }

    async fn forward(&self, event: SshEvent) {
        let event = match event {
            SshEvent::Phase(ConnectionPhase::Connected) => return,
            SshEvent::Phase(phase) => SessionEvent::Phase(phase),
            SshEvent::TransportReady(transport) => SessionEvent::Connected(transport),
            SshEvent::ChannelOpenFailed(reason) => SessionEvent::ChannelOpenFailed(reason),
            SshEvent::HostKeyChallenge(challenge) => SessionEvent::HostKeyChallenge(challenge),
            SshEvent::KeyboardInteractiveChallenge(challenge) => {
                SessionEvent::KeyboardInteractiveChallenge(challenge)
            }
            SshEvent::ExitStatus(status) => SessionEvent::ExitStatus(status),
            SshEvent::Error(error) => SessionEvent::Error(error),
            SshEvent::Disconnected(reason) => SessionEvent::Disconnected(reason),
            SshEvent::Data(_) => unreachable!("terminal data is routed separately"),
        };
        self.emit(event).await;
    }

    async fn emit(&self, event: SessionEvent) {
        let _ = self.view.send(event).await;
    }

    async fn finish_transfer(
        &self,
        direction: TransferDirection,
        status: TransferStatus,
        paths: Vec<PathBuf>,
    ) {
        *self.transfer_cancel.lock() = None;
        self.emit(SessionEvent::TransferFinished {
            direction,
            status,
            paths,
        })
        .await;
    }
}

struct TransferResult {
    outcome: TransferOutcome,
    replay: VecDeque<Bytes>,
    disconnect: Option<String>,
}

async fn run_transfer(
    direction: TransferDirection,
    io: TransferIo,
    files: Option<Vec<PathBuf>>,
    directory: Option<PathBuf>,
    view: Sender<SessionEvent>,
    sources: &mut Vec<PathBuf>,
) -> TransferOutcome {
    match direction {
        TransferDirection::Upload => {
            if let Some(files) = files {
                sources.clone_from(&files);
                return run_zmodem_upload(files, io).await;
            }

            let selection = async {
                let (responder, selection) = oneshot::channel();
                view.send(SessionEvent::SelectFiles(responder)).await.ok()?;
                let files = selection.await.ok()?;
                sources.clone_from(&files);
                (!files.is_empty()).then_some(files)
            };
            run_zmodem_upload_with_selection(io, selection).await
        }
        TransferDirection::Download => {
            let resolver = |info| resolve_conflict(view.clone(), info);
            if let Some(directory) = directory {
                if tokio::fs::metadata(&directory)
                    .await
                    .is_ok_and(|metadata| metadata.is_dir())
                {
                    return run_zmodem_download(directory, io, resolver).await;
                }
            }
            let selection = async {
                let (responder, selection) = oneshot::channel();
                view.send(SessionEvent::SelectDirectory(responder))
                    .await
                    .ok()?;
                selection.await.ok().flatten()
            };
            run_zmodem_download_with_selection(io, resolver, selection).await
        }
    }
}

async fn resolve_conflict(view: Sender<SessionEvent>, info: ConflictInfo) -> ConflictDecision {
    let (responder, decision) = oneshot::channel();
    let _ = view.send(SessionEvent::Conflict { info, responder }).await;
    decision.await.unwrap_or(ConflictDecision {
        action: ConflictAction::Skip,
        apply_to_all: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rssh_ssh::ResolvedAuth;

    const DEADLINE: Duration = Duration::from_secs(3);

    struct TestPane {
        terminal: Arc<Mutex<TerminalEngine>>,
        input: Sender<Input>,
        ssh_events: Sender<SshEvent>,
        ssh_commands: Receiver<SshCommand>,
        view: Receiver<SessionEvent>,
        _grid: watch::Sender<(u32, u32)>,
        task: tokio::task::JoinHandle<()>,
    }

    impl TestPane {
        fn new() -> Self {
            Self::with_settings(AppSettings::default())
        }

        fn with_settings(settings: AppSettings) -> Self {
            let terminal = Arc::new(Mutex::new(TerminalEngine::new(80, 24)));
            let (view, events) = async_channel::bounded(VIEW_CAPACITY);
            let (commands, input_rx) = async_channel::bounded(INPUT_CAPACITY);
            let (ssh_commands, commands_rx) = async_channel::bounded(INPUT_CAPACITY);
            let (ssh_events, ssh_rx) = async_channel::bounded(VIEW_CAPACITY);
            let (grid, sizes) = watch::channel((80, 24));
            let (_, defaults) = watch::channel(DownloadDefaults::from(&settings));
            let worker = Worker {
                terminal: terminal.clone(),
                view,
                ssh: SshSessionHandle {
                    commands: ssh_commands,
                    events: ssh_rx,
                },
                input: input_rx,
                sizes,
                defaults,
                transfer_cancel: Arc::new(Mutex::new(None)),
                next_download: None,
            };
            let task = tokio::spawn(worker.run());

            Self {
                terminal,
                input: commands,
                ssh_events,
                ssh_commands: commands_rx,
                view: events,
                _grid: grid,
                task,
            }
        }

        fn receive(&self, bytes: &'static [u8]) {
            self.ssh_events
                .try_send(SshEvent::Data(Bytes::from_static(bytes)))
                .unwrap();
        }

        async fn ssh_write(&self) -> Bytes {
            let command = tokio::time::timeout(DEADLINE, self.ssh_commands.recv())
                .await
                .expect("waiting for SSH write")
                .unwrap();
            let SshCommand::Write(bytes) = command else {
                panic!("expected SSH write, got {command:?}");
            };
            bytes
        }

        async fn event(&self) -> SessionEvent {
            tokio::time::timeout(DEADLINE, self.view.recv())
                .await
                .expect("waiting for bridge event")
                .unwrap()
        }

        async fn terminal_changed(&self) {
            while !matches!(self.event().await, SessionEvent::TerminalChanged) {}
        }

        fn screen_text(&self) -> String {
            self.terminal
                .lock()
                .snapshot()
                .cells
                .iter()
                .map(|cell| cell.character)
                .collect()
        }
    }

    impl Drop for TestPane {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[tokio::test]
    async fn changed_host_key_challenge_keeps_comparison_and_response_channel() {
        use rssh_ssh::{HostKeyDecision, HostKeyInfo};

        let pane = TestPane::new();
        for decision in [
            HostKeyDecision::Reject,
            HostKeyDecision::AcceptOnce,
            HostKeyDecision::ReplaceAndTrust,
        ] {
            let (responder, response) = oneshot::channel();
            pane.ssh_events
                .try_send(SshEvent::HostKeyChallenge(HostKeyChallenge {
                    host: "bastion.example".into(),
                    port: 2222,
                    info: HostKeyInfo {
                        algorithm: "ED25519".into(),
                        fingerprint: "SHA256:new".into(),
                        key_line_type: "ssh-ed25519".into(),
                        key_base64: String::new(),
                    },
                    is_changed: true,
                    expected_algorithm: Some("ECDSA".into()),
                    expected_fingerprint: Some("SHA256:old".into()),
                    responder,
                }))
                .unwrap();

            let SessionEvent::HostKeyChallenge(challenge) = pane.event().await else {
                panic!("expected the host key change challenge");
            };
            assert!(challenge.is_changed);
            assert_eq!(challenge.host, "bastion.example");
            assert_eq!(challenge.port, 2222);
            assert_eq!(challenge.expected_algorithm.as_deref(), Some("ECDSA"));
            assert_eq!(
                challenge.expected_fingerprint.as_deref(),
                Some("SHA256:old")
            );
            assert_eq!(challenge.info.algorithm, "ED25519");
            assert_eq!(challenge.info.fingerprint, "SHA256:new");
            challenge.responder.send(decision).unwrap();
            assert_eq!(response.await.unwrap(), decision);
        }
    }

    #[tokio::test]
    async fn keyboard_challenge_keeps_its_order_and_response_channel() {
        let pane = TestPane::new();
        let (responder, response) = oneshot::channel();
        pane.ssh_events
            .try_send(SshEvent::Phase(ConnectionPhase::Authenticating))
            .unwrap();
        pane.ssh_events
            .try_send(SshEvent::KeyboardInteractiveChallenge(
                KeyboardInteractiveChallenge {
                    name: "Bastion".into(),
                    instructions: "Enter your code".into(),
                    prompts: vec![rssh_ssh::KeyboardInteractivePrompt {
                        prompt: "OTP:".into(),
                        echo: false,
                    }],
                    responder,
                },
            ))
            .unwrap();

        assert!(matches!(
            pane.event().await,
            SessionEvent::Phase(ConnectionPhase::Authenticating)
        ));
        let SessionEvent::KeyboardInteractiveChallenge(challenge) = pane.event().await else {
            panic!("expected the OTP challenge");
        };
        assert_eq!(challenge.name, "Bastion");
        assert_eq!(challenge.instructions, "Enter your code");
        assert_eq!(challenge.prompts[0].prompt, "OTP:");
        assert!(!challenge.prompts[0].echo);
        challenge.responder.send(vec!["001234".into()]).unwrap();
        assert_eq!(response.await.unwrap(), ["001234"]);
    }

    #[tokio::test]
    async fn terminal_bytes_produce_ordered_ssh_replies() {
        let pane = TestPane::new();
        pane.receive(b"abc\x1b[");
        pane.receive(b"6n");
        assert_eq!(pane.ssh_write().await.as_ref(), b"\x1b[1;4R");
        pane.terminal_changed().await;
        assert!(pane.screen_text().starts_with("abc"));
    }

    #[tokio::test]
    async fn manual_upload_consumes_preselected_files_without_a_picker() {
        let pane = TestPane::new();
        let missing = PathBuf::from(format!("nonexistent-{}", uuid::Uuid::new_v4()));
        pane.input.try_send(Input::Upload(vec![missing])).unwrap();
        assert_eq!(pane.ssh_write().await.as_ref(), b"rz\r");

        pane.receive(b"**\x18");
        pane.receive(b"B0100000023be50\r\n\x11");

        loop {
            match pane.event().await {
                SessionEvent::SelectFiles(_) => panic!("manual upload opened a second picker"),
                SessionEvent::TransferFinished {
                    direction, status, ..
                } => {
                    assert_eq!(direction, TransferDirection::Upload);
                    assert!(
                        matches!(status, TransferStatus::Failed(error) if error.contains("nonexistent-"))
                    );
                    break;
                }
                _ => {}
            }
        }

        pane.receive(b"\x18\x18\x18\x18\x18shell$ ");
        pane.terminal_changed().await;
        assert!(pane.screen_text().starts_with("shell$ "));
    }

    #[tokio::test]
    async fn remote_cancel_closes_the_native_picker_request_and_restores_prompt() {
        let pane = TestPane::new();
        pane.receive(b"**\x18B00000000000000\r\n\x11");
        let picker = loop {
            if let SessionEvent::SelectDirectory(picker) = pane.event().await {
                break picker;
            }
        };

        pane.receive(b"\x18\x18");
        pane.receive(b"\x18\x18\x18\x18\x08\x08shell$ ");

        loop {
            if let SessionEvent::TransferFinished {
                direction, status, ..
            } = pane.event().await
            {
                assert_eq!(direction, TransferDirection::Download);
                assert_eq!(status, TransferStatus::Cancelled);
                break;
            }
        }
        assert!(picker.is_closed());
        pane.terminal_changed().await;
        assert!(pane.screen_text().starts_with("shell$ "));
    }

    #[tokio::test]
    async fn remote_sender_downloads_to_the_fixed_directory_and_restores_pty() {
        let source = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        let file = source.path().join("sample.dat");
        let expected: Vec<u8> = (0..120_000).map(|index| (index % 251) as u8).collect();
        tokio::fs::write(&file, &expected).await.unwrap();
        let pane = TestPane::with_settings(AppSettings {
            always_use_download_dir: true,
            default_download_dir: Some(downloads.path().to_path_buf()),
            ..AppSettings::default()
        });
        let (remote_input, wire_rx) = async_channel::bounded(WIRE_CAPACITY);
        let (wire_tx, remote_output) = async_channel::bounded(WIRE_CAPACITY);
        let (progress_tx, _) = async_channel::bounded(1);
        let remote = tokio::spawn(run_zmodem_upload(
            vec![file],
            TransferIo {
                id: TransferId::new(),
                wire_rx,
                wire_tx,
                cancel: CancellationToken::new(),
                progress_tx,
            },
        ));
        let paths = tokio::time::timeout(DEADLINE, async {
            let mut remote_closed = false;
            loop {
                tokio::select! {
                    frame = remote_output.recv(), if !remote_closed => {
                        match frame {
                            Ok(frame) => pane.ssh_events.send(SshEvent::Data(frame)).await.unwrap(),
                            Err(_) => remote_closed = true,
                        }
                    }
                    reply = pane.ssh_write() => { let _ = remote_input.send(reply).await; }
                    event = pane.event() => match event {
                        SessionEvent::SelectDirectory(_) => panic!("fixed download directory opened a picker"),
                        SessionEvent::TransferFinished { direction, status, paths } => {
                            assert_eq!(direction, TransferDirection::Download);
                            assert_eq!(status, TransferStatus::Completed);
                            break paths;
                        }
                        _ => {},
                    },
                }
            }
        })
        .await
        .expect("in-memory SSH/ZMODEM transfer timed out");
        assert_eq!(remote.await.unwrap().status, TransferStatus::Completed);
        let downloaded = downloads.path().join("sample.dat");
        assert_eq!(paths, [tokio::fs::canonicalize(&downloaded).await.unwrap()]);
        assert_eq!(tokio::fs::read(downloaded).await.unwrap(), expected);

        pane.receive(b"shell$ ");
        pane.terminal_changed().await;
        assert!(pane.screen_text().contains("shell$ "));
    }

    async fn real_event(pane: &mut PaneSession, events: &Receiver<SessionEvent>) -> SessionEvent {
        let event = tokio::time::timeout(Duration::from_secs(20), events.recv())
            .await
            .expect("SSH fixture stopped sending events")
            .expect("SSH fixture disconnected");
        pane.update(&event);
        if let SessionEvent::Error(error) = &event {
            panic!("SSH fixture error: {error}");
        }
        event
    }

    async fn connect_fixture(
        config: SshConnectConfig,
        settings: &AppSettings,
        expected_fingerprint: Option<&str>,
    ) -> (PaneSession, Receiver<SessionEvent>) {
        use rssh_ssh::HostKeyDecision;

        let (mut pane, events) = PaneSession::connect(config, settings);
        let mut saw_host_key_challenge = false;
        loop {
            match real_event(&mut pane, &events).await {
                SessionEvent::HostKeyChallenge(challenge) => {
                    let expected = expected_fingerprint
                        .expect("a previously trusted key prompted on reconnect");
                    assert_eq!(challenge.info.fingerprint, expected);
                    assert!(!challenge.is_changed);
                    challenge
                        .responder
                        .send(HostKeyDecision::AcceptAndTrust)
                        .unwrap();
                    saw_host_key_challenge = true;
                }
                SessionEvent::Connected(_) => {
                    assert_eq!(saw_host_key_challenge, expected_fingerprint.is_some());
                    return (pane, events);
                }
                _ => {}
            }
        }
    }

    async fn expect_marker(pane: &mut PaneSession, events: &Receiver<SessionEvent>, marker: &str) {
        loop {
            let present = {
                let screen = pane.terminal.lock().snapshot();
                screen
                    .cells
                    .iter()
                    .map(|cell| cell.character)
                    .collect::<String>()
                    .contains(marker)
            };
            if present {
                return;
            }
            real_event(pane, events).await;
        }
    }

    async fn expect_real_transfer(
        pane: &mut PaneSession,
        events: &Receiver<SessionEvent>,
        direction: TransferDirection,
    ) -> Vec<PathBuf> {
        loop {
            match real_event(pane, events).await {
                SessionEvent::SelectDirectory(_) | SessionEvent::SelectFiles(_) => {
                    panic!("a preselected transfer opened an unexpected native picker")
                }
                SessionEvent::TransferFinished {
                    direction: actual,
                    status,
                    paths,
                } => {
                    assert_eq!(actual, direction);
                    assert_eq!(status, TransferStatus::Completed);
                    return paths;
                }
                _ => {}
            }
        }
    }

    // Point RSSH_LRZSZ_TEST_{PORT,USER,KEY,FINGERPRINT} at a dedicated loopback
    // OpenSSH fixture with rz, sz, and a writable shell working directory.
    #[tokio::test]
    #[ignore = "requires a local OpenSSH fixture with lrzsz"]
    async fn loopback_openssh_lrzsz_batch_transfers_and_reconnect() {
        let port: u16 = std::env::var("RSSH_LRZSZ_TEST_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let user = std::env::var("RSSH_LRZSZ_TEST_USER").unwrap();
        let key = PathBuf::from(std::env::var_os("RSSH_LRZSZ_TEST_KEY").unwrap());
        let fingerprint = std::env::var("RSSH_LRZSZ_TEST_FINGERPRINT").unwrap();
        let source = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        let upload_a = source.path().join("upload-a.bin");
        let upload_b = source.path().join("upload-b.bin");
        tokio::fs::write(&upload_a, b"RSSH fixture upload A")
            .await
            .unwrap();
        let upload_data: Vec<u8> = (0..65_536).map(|index| (index % 251) as u8).collect();
        tokio::fs::write(&upload_b, upload_data).await.unwrap();
        let settings = AppSettings {
            default_download_dir: Some(downloads.path().to_path_buf()),
            always_use_download_dir: true,
            ..AppSettings::default()
        };
        let config = || {
            let mut config = SshConnectConfig::new(
                "127.0.0.1",
                port,
                &user,
                ResolvedAuth::PrivateKey {
                    key_path: key.clone(),
                    passphrase: None,
                },
            );
            config.known_hosts_path = Some(source.path().join("known_hosts"));
            config
        };

        let (mut pane, events) = connect_fixture(config(), &settings, Some(&fingerprint)).await;
        let prepare = "rz() { command rz \"$@\" && printf '\\nRSSH_%s_DONE\\n' RECEIVE; }; \
                       RSSH_FIXTURE=$(mktemp -d rssh-wave3.XXXXXX) && cd \"$RSSH_FIXTURE\" && \
                       printf 'RSSH fixture download A\\n' > download-a.bin && \
                       head -c 65536 /dev/zero > download-b.bin && printf '\\nRSSH_%s_READY\\n' SSH";
        assert!(pane.send_input(format!("{prepare}\r").into_bytes()));
        expect_marker(&mut pane, &events, "RSSH_SSH_READY").await;

        assert!(pane.send_input(b"sz download-a.bin download-b.bin\r".to_vec()));
        let paths = expect_real_transfer(&mut pane, &events, TransferDirection::Download).await;
        let download_a = downloads.path().join("download-a.bin");
        let download_b = downloads.path().join("download-b.bin");
        assert_eq!(
            paths,
            [
                tokio::fs::canonicalize(&download_a).await.unwrap(),
                tokio::fs::canonicalize(&download_b).await.unwrap(),
            ]
        );
        assert_eq!(
            tokio::fs::read(download_a).await.unwrap(),
            b"RSSH fixture download A\n"
        );
        assert_eq!(tokio::fs::read(download_b).await.unwrap(), vec![0; 65_536]);

        assert!(pane.queue_upload(vec![upload_a.clone(), upload_b.clone()]));
        let paths = expect_real_transfer(&mut pane, &events, TransferDirection::Upload).await;
        assert_eq!(paths, [upload_a, upload_b]);
        // Local completion queues the final OO bytes. Wait for rz to release
        // the remote PTY before sending the next shell command.
        expect_marker(&mut pane, &events, "RSSH_RECEIVE_DONE").await;
        // Decode hash characters in the shell, so the echoed command cannot
        // satisfy the marker check. sha256sum checks both files on the remote.
        let verify = "printf '%s  upload-a.bin\\n%s  upload-b.bin\\n' \
                      74da0508f7516972ead3a1cdb94a3805a730a82931bee1375c75b4ff9cffc5e5 \
                      4b640d85ab3ba30fd02c9fc9db4a8928f416322ad27022ea58a65aaee68a4df2 \
                      | sha256sum --check && \
                      rm -- upload-a.bin upload-b.bin download-a.bin download-b.bin && \
                      cd .. && rmdir -- \"$RSSH_FIXTURE\" && printf '\\nRSSH_%s_OK\\n' UPLOAD";
        assert!(pane.send_input(format!("{verify}\r").into_bytes()));
        expect_marker(&mut pane, &events, "RSSH_UPLOAD_OK").await;

        drop(pane);
        drop(events);
        let (mut pane, events) = connect_fixture(config(), &settings, None).await;
        assert!(pane.send_input(b"printf '\\nRSSH_%s_READY\\n' RECONNECT\r".to_vec()));
        expect_marker(&mut pane, &events, "RSSH_RECONNECT_READY").await;
    }
}

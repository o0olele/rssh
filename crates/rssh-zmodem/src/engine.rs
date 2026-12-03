use std::{
    future::{Future, ready},
    io::{self, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use async_channel::{Receiver, Sender};
use bytes::Bytes;
use chrono::DateTime;
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncSeekExt},
    sync::watch,
};
use zmodem2::{Action, Event, FileInfo, Position};

use crate::{
    ConflictDecision, ConflictInfo, TransferDirection, TransferId, TransferProgress,
    TransferStatus,
    download::{DownloadFile, DownloadOffer},
    progress::Progress,
    sanitize_filename,
    wire::{ReceiverCaps, TerminalTail, TransferError, Wire},
};

/// A cloneable, one-shot signal that can interrupt wire I/O and conflict prompts.
#[derive(Clone, Debug)]
pub struct CancellationToken(watch::Sender<bool>);

impl CancellationToken {
    pub fn new() -> Self {
        Self(watch::channel(false).0)
    }

    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn cancelled(&self) {
        let _ = self.0.subscribe().wait_for(|cancelled| *cancelled).await;
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

/// A transfer owns reads from `wire_rx` until its outcome is returned. Feed
/// it the detected handshake first, followed by subsequent channel bytes in
/// order. Keep a receiver clone to recover any queued bytes after handoff.
pub struct TransferIo {
    pub id: TransferId,
    pub wire_rx: Receiver<Bytes>,
    pub wire_tx: Sender<Bytes>,
    pub cancel: CancellationToken,
    /// Best-effort progress snapshots. The outcome carries the final status.
    pub progress_tx: Sender<TransferProgress>,
}

#[derive(Debug)]
pub struct TransferOutcome {
    pub status: TransferStatus,
    /// Write these bytes to the terminal before processing queued or new input.
    pub terminal_bytes: Bytes,
    pub saved_paths: Vec<PathBuf>,
    tail: TerminalTail,
}

impl TransferOutcome {
    /// Filter a close sequence that straddles handoff. Call in order for queued
    /// and new remote bytes, then feed the returned bytes to the interceptor.
    pub fn resume_terminal(&mut self, bytes: &[u8]) -> Bytes {
        self.tail.filter(bytes)
    }

    /// Release any undecided literal bytes when the underlying channel closes.
    pub fn flush_terminal(&mut self) -> Bytes {
        Bytes::from_static(self.tail.flush())
    }
}

/// The ZMODEM wire offset and file size have a 32-bit upper bound.
pub fn validate_upload_size(size: u64) -> io::Result<u32> {
    u32::try_from(size).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("ZMODEM file size {size} exceeds the 4 GiB − 1 limit (4,294,967,295 bytes)"),
        )
    })
}

/// Send selected files to a remote `rz` session or a directly connected receiver.
pub async fn run_zmodem_upload(files: Vec<PathBuf>, io: TransferIo) -> TransferOutcome {
    let total_files = Some(files.len());
    run_upload(io, total_files, ready(Some(files))).await
}

/// Prepare an upload while keeping the wire responsive to peer cancellation.
pub async fn run_zmodem_upload_with_selection(
    io: TransferIo,
    selection: impl Future<Output = Option<Vec<PathBuf>>>,
) -> TransferOutcome {
    run_upload(io, None, selection).await
}

async fn run_upload(
    io: TransferIo,
    total_files: Option<usize>,
    selection: impl Future<Output = Option<Vec<PathBuf>>>,
) -> TransferOutcome {
    let mut wire = Wire::new(io.wire_rx, io.wire_tx, io.cancel);
    let mut progress = Progress::new(
        io.id,
        TransferDirection::Upload,
        total_files,
        io.progress_tx,
    );
    if total_files.is_none() {
        progress.status(TransferStatus::AwaitingFileSelection);
    }
    let result = match wire.await_operation(selection).await {
        Ok(Some(files)) => {
            progress.set_total_files(files.len());
            upload(files, &mut wire, &mut progress).await
        }
        Ok(None) => Err(TransferError::LocalCancel),
        Err(error) => Err(error),
    };
    let (status, tail, terminal_bytes) = finish(result, &mut wire, false).await;
    progress.status(status.clone());
    TransferOutcome {
        status,
        terminal_bytes,
        saved_paths: progress.into_saved_paths(),
        tail,
    }
}

/// Receive a batch from remote `sz`. The resolver is called only for conflicts.
pub async fn run_zmodem_download<F, Decision>(
    directory: PathBuf,
    io: TransferIo,
    resolver: F,
) -> TransferOutcome
where
    F: FnMut(ConflictInfo) -> Decision,
    Decision: Future<Output = ConflictDecision>,
{
    run_download(io, resolver, ready(Some(directory)), false).await
}

/// Prepare a download while keeping the wire responsive to peer cancellation.
pub async fn run_zmodem_download_with_selection<F, Decision>(
    io: TransferIo,
    resolver: F,
    selection: impl Future<Output = Option<PathBuf>>,
) -> TransferOutcome
where
    F: FnMut(ConflictInfo) -> Decision,
    Decision: Future<Output = ConflictDecision>,
{
    run_download(io, resolver, selection, true).await
}

async fn run_download<F, Decision>(
    io: TransferIo,
    resolver: F,
    selection: impl Future<Output = Option<PathBuf>>,
    needs_selection: bool,
) -> TransferOutcome
where
    F: FnMut(ConflictInfo) -> Decision,
    Decision: Future<Output = ConflictDecision>,
{
    let mut wire = Wire::new(io.wire_rx, io.wire_tx, io.cancel);
    let mut progress = Progress::new(io.id, TransferDirection::Download, None, io.progress_tx);
    let mut active = None;
    if needs_selection {
        progress.status(TransferStatus::AwaitingFileSelection);
    }
    let result = match wire.await_operation(selection).await {
        Ok(Some(directory)) => {
            download(&directory, &mut wire, &mut progress, &mut active, resolver).await
        }
        Ok(None) => Err(TransferError::LocalCancel),
        Err(error) => Err(error),
    };
    let (status, tail, terminal_bytes) = finish(result, &mut wire, true).await;
    if let Some(file) = &mut active {
        // Tokio may still be flushing an accepted write on a blocking worker.
        if let Err(error) = file.preserve().await {
            tracing::warn!(%error, "could not flush the partial ZMODEM download");
        }
    }
    progress.status(status.clone());
    TransferOutcome {
        status,
        terminal_bytes,
        saved_paths: progress.into_saved_paths(),
        tail,
    }
}

async fn finish(
    result: Result<(), TransferError>,
    wire: &mut Wire,
    expect_oo: bool,
) -> (TransferStatus, TerminalTail, Bytes) {
    let (status, (tail, terminal)) = match result {
        Ok(()) => (TransferStatus::Completed, wire.finish(expect_oo).await),
        Err(TransferError::PeerCancel) => (TransferStatus::Cancelled, wire.cancelled(true)),
        Err(TransferError::LocalCancel) => {
            wire.send_cancel().await;
            (TransferStatus::Cancelled, wire.cancelled(false))
        }
        Err(error) => {
            if !matches!(error, TransferError::WireClosed) {
                wire.send_cancel().await;
            }
            (
                TransferStatus::Failed(error.to_string()),
                wire.cancelled(false),
            )
        }
    };
    (status, tail, terminal)
}

struct UploadOffer {
    path: PathBuf,
    name: String,
    size: u32,
    modified: Option<u32>,
}

impl UploadOffer {
    async fn inspect(path: PathBuf) -> Result<Self, TransferError> {
        let metadata = fs::metadata(&path)
            .await
            .map_err(|error| upload_io(&path, error))?;
        if !metadata.is_file() {
            return Err(TransferError::Invalid(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        let size = validate_upload_size(metadata.len()).map_err(|error| upload_io(&path, error))?;
        let name = path
            .file_name()
            .expect("regular file has a filename")
            .to_string_lossy()
            .into_owned();
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|duration| u32::try_from(duration.as_secs()).ok());
        Ok(Self {
            path,
            name,
            size,
            modified,
        })
    }

    async fn start(
        self,
        sender: &mut zmodem2::Sender,
        progress: &mut Progress,
    ) -> Result<UploadFile, TransferError> {
        let file = File::open(&self.path)
            .await
            .map_err(|error| upload_io(&self.path, error))?;
        let size = file
            .metadata()
            .await
            .map_err(|error| upload_io(&self.path, error))?
            .len();
        validate_upload_size(size).map_err(|error| upload_io(&self.path, error))?;
        if size != u64::from(self.size) {
            return Err(TransferError::Invalid(format!(
                "{} changed size before upload",
                self.path.display()
            )));
        }
        let mut info = FileInfo::new(self.name.as_bytes(), Some(Position::new(self.size)));
        if let Some(modified) = self.modified {
            info = info.with_modified(modified);
        }
        sender.start_file(info)?;
        progress.file(self.name, Some(size));
        progress.start_at(0);
        Ok(UploadFile {
            path: self.path,
            file,
            position: 0,
        })
    }
}

struct UploadFile {
    path: PathBuf,
    file: File,
    position: u64,
}

impl UploadFile {
    async fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), TransferError> {
        if self.position != offset {
            self.file
                .seek(SeekFrom::Start(offset))
                .await
                .map_err(|error| upload_io(&self.path, error))?;
        }
        self.file
            .read_exact(buffer)
            .await
            .map_err(|error| upload_io(&self.path, error))?;
        self.position = offset + buffer.len() as u64;
        Ok(())
    }
}

fn upload_io(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

async fn upload(
    files: Vec<PathBuf>,
    wire: &mut Wire,
    progress: &mut Progress,
) -> Result<(), TransferError> {
    if files.is_empty() {
        progress.status(TransferStatus::AwaitingFileSelection);
        return Err(TransferError::LocalCancel);
    }
    let mut offers = Vec::with_capacity(files.len());
    for path in files {
        offers.push(wire.await_operation(UploadOffer::inspect(path)).await??);
    }
    let mut files = offers.into_iter();
    let mut sender = zmodem2::Sender::new()?;
    let first = files.next().expect("nonempty upload preflight");
    let mut active = first.start(&mut sender, progress).await?;
    let mut caps = ReceiverCaps::default();
    let mut file_bytes = Vec::new();
    let mut queued_position = None;
    loop {
        match sender.poll() {
            Action::WriteWire(bytes) => {
                let sent = wire.write(bytes).await?;
                sender.wire_written(sent);
                if let Some(position) = queued_position.take() {
                    progress.update_position(position);
                }
            }
            Action::ReadFile { offset, max_len } => {
                wire.check_cancel()?;
                let offset = u64::from(offset.get());
                if offset != progress.position() {
                    progress.set_offset(offset);
                }
                file_bytes.resize(max_len, 0);
                active.read_at(offset, &mut file_bytes).await?;
                sender.submit_file(&file_bytes)?;
                queued_position = Some(active.position);
            }
            Action::Event(Event::FileCompleted) => {
                if let Some(next) = files.next() {
                    wire.check_cancel()?;
                    active = next.start(&mut sender, progress).await?;
                } else {
                    sender.finish()?;
                }
            }
            Action::Event(Event::SessionCompleted) => {
                // The event comes before the queued final OO write.
                if let Action::WriteWire(bytes) = sender.poll() {
                    let sent = wire.write(bytes).await?;
                    sender.wire_written(sent);
                }
                return Ok(());
            }
            Action::Event(Event::Aborted) => return Err(TransferError::PeerCancel),
            Action::Idle => {
                wire.check_cancel()?;
                if !wire.input().is_empty() {
                    let consumed = sender.submit_wire(wire.input())?;
                    caps.inspect(&wire.input()[..consumed])?;
                    wire.advance(consumed);
                    check_consumed(consumed)?;
                } else if !wire.read().await? {
                    sender.timeout()?;
                }
            }
            _ => {
                return Err(TransferError::Invalid(
                    "unexpected ZMODEM sender action".into(),
                ));
            }
        }
    }
}

async fn download<F, Decision>(
    directory: &Path,
    wire: &mut Wire,
    progress: &mut Progress,
    active: &mut Option<DownloadFile>,
    mut resolver: F,
) -> Result<(), TransferError>
where
    F: FnMut(ConflictInfo) -> Decision,
    Decision: Future<Output = ConflictDecision>,
{
    let mut receiver = zmodem2::Receiver::with_flow_control(0, true)?;
    receiver.set_manual_file_accept(true);
    let mut batch_action = None;
    loop {
        match receiver.poll() {
            Action::WriteWire(bytes) => {
                let sent = wire.write(bytes).await?;
                receiver.wire_written(sent);
            }
            Action::Event(Event::FileStarted(info)) => {
                let name = sanitize_filename(&String::from_utf8_lossy(info.name));
                // Upstream reports zero for both a zero-length file and missing size metadata.
                let size = info
                    .size
                    .map(|value| u64::from(value.get()))
                    .filter(|&size| size != 0);
                let modified = info
                    .modified
                    .and_then(|value| DateTime::from_timestamp(i64::from(value), 0));
                progress.file(name.clone(), size);
                let offer = wire
                    .await_operation(DownloadOffer::inspect(directory, &name, size, modified))
                    .await??;
                let action = if let Some(conflict) = offer.conflict() {
                    if let Some(action) = batch_action {
                        Some(action)
                    } else {
                        progress.status(TransferStatus::AwaitingConflictDecision);
                        let decision = wire.await_operation(resolver(conflict)).await?;
                        if decision.apply_to_all {
                            batch_action = Some(decision.action);
                        }
                        Some(decision.action)
                    }
                } else {
                    None
                };
                *active = wire.await_operation(offer.open(action)).await??;
                if let Some(file) = active {
                    receiver.accept_file_at(file.offset())?;
                    progress.start_at(u64::from(file.offset()));
                } else {
                    receiver.skip_file()?;
                    progress.start_at(0);
                }
            }
            Action::WriteFile(bytes) => {
                let file = active.as_mut().ok_or_else(|| {
                    TransferError::Invalid("ZMODEM data arrived before file acceptance".into())
                })?;
                let count = bytes.len();
                file.write_all(bytes).await?;
                receiver.file_written(count)?;
                progress.update_position(progress.position() + count as u64);
            }
            Action::Event(Event::FileCompleted) => {
                let file = active.take().ok_or_else(|| {
                    TransferError::Invalid("ZMODEM completed a file before acceptance".into())
                })?;
                progress.saved(file.commit().await?);
            }
            Action::Event(Event::SessionCompleted) => {
                if active.is_some() {
                    return Err(TransferError::Invalid(
                        "ZMODEM session ended before ZEOF".into(),
                    ));
                }
                // Upstream signals completion before its ZFIN response is sent.
                if let Action::WriteWire(bytes) = receiver.poll() {
                    let sent = wire.write(bytes).await?;
                    receiver.wire_written(sent);
                }
                return Ok(());
            }
            Action::Event(Event::Aborted) => return Err(TransferError::PeerCancel),
            Action::Idle => {
                wire.check_cancel()?;
                if !wire.input().is_empty() {
                    let consumed = receiver.submit_wire(wire.input())?;
                    wire.advance(consumed);
                    check_consumed(consumed)?;
                } else if !wire.read().await? {
                    receiver.timeout()?;
                }
            }
            _ => {
                return Err(TransferError::Invalid(
                    "unexpected ZMODEM receiver action".into(),
                ));
            }
        }
    }
}

fn check_consumed(consumed: usize) -> Result<(), TransferError> {
    if consumed == 0 {
        return Err(TransferError::Invalid(
            "ZMODEM parser stalled with buffered data".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_upload_size;

    #[test]
    fn upload_size_uses_the_full_wire_range_without_truncating() {
        assert_eq!(validate_upload_size(0).unwrap(), 0);
        assert_eq!(validate_upload_size(u64::from(u32::MAX)).unwrap(), u32::MAX);
        let error = validate_upload_size(u64::from(u32::MAX) + 1).unwrap_err();
        assert!(error.to_string().contains("4,294,967,295"));
        assert!(validate_upload_size(u64::MAX).is_err());
    }
}

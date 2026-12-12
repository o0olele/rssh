use std::fmt;
use std::future::pending;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, Weak};
use std::task::{Context, Poll, ready};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{Buf as _, Bytes};
use futures_util::FutureExt as _;
use rssh_config::diagnostics::{ChannelKind, SharedSftpEvent, SharedSftpEviction};
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf, client};
use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::rawsession::Limits;
use russh_sftp::protocol::{self, FileAttributes, FileType, OpenFlags, SftpHandle, StatusCode};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Mutex, MutexGuard, Notify, mpsc, oneshot, watch};
use tokio::time::{Instant, timeout, timeout_at};

use super::{
    SshError, SshTransport, TransportId,
    diagnostics::TransportTimeline,
    transport::{TRANSPORT_CLOSED, close_channel, resolve_transport_error, wait_for_disconnect},
};

const SUBSYSTEM: &str = "sftp";
const OPEN_OPERATION: &str = "opening SFTP";
const CHANNEL_OPERATION: &str = "using SFTP";
const FILE_CHUNK: usize = 32 * 1024;
const DATA_PACKET_OVERHEAD: usize = 13;
const WRITE_PACKET_OVERHEAD: usize = 25;
const INBOUND_PACKETS: usize = 128;
const INBOUND_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
pub(super) const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const DEFAULT_SFTP_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteTextFile {
    pub text: String,
    /// The requested one-based starting line.
    pub start_line: u32,
    /// Available when the read reached the end of the file.
    pub total_lines: Option<u64>,
    /// Additional text follows the byte or line limit.
    pub truncated: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteWriteResult {
    pub bytes_written: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteFileKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteDirEntry {
    pub name: String,
    pub kind: RemoteFileKind,
    pub size: Option<u64>,
    pub modified_at: Option<SystemTime>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteDirListing {
    pub entries: Vec<RemoteDirEntry>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteFileStat {
    pub path: String,
    pub kind: RemoteFileKind,
    pub size: Option<u64>,
    pub modified_at: Option<SystemTime>,
    /// SFTP v3 reports the Unix mode, including file type bits.
    pub permissions: Option<u32>,
}

/// Remote file operations on one SFTP channel of an authenticated transport.
///
/// Methods use remote paths with slash separators. Operations are serialized
/// and have a 30-second budget once started. Canceling an in-flight operation,
/// hitting a timeout, or dropping this handle closes its SFTP channel.
pub struct RemoteFs {
    client: Mutex<SftpClient>,
    close: watch::Sender<Option<SharedSftpEviction>>,
    ended: watch::Receiver<Option<SshError>>,
    peer_closed: Arc<AtomicBool>,
    operation_timeout: Duration,
}

impl fmt::Debug for RemoteFs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("RemoteFs").finish_non_exhaustive()
    }
}

impl RemoteFs {
    /// Read UTF-8 from the given one-based line (default 1). The returned
    /// text retains line endings. Reading stops once either limit clips text
    /// or EOF is reached.
    pub async fn read_text_file(
        &self,
        path: &str,
        start_line: Option<u32>,
        max_lines: Option<u32>,
        max_bytes: usize,
    ) -> Result<RemoteTextFile, SshError> {
        validate_path(path)?;
        let start_line = start_line.unwrap_or(1);
        if start_line == 0 {
            return Err(SshError::InvalidInput("start_line must be at least 1"));
        }
        self.run("reading remote text", async |client| {
            let handle = client
                .raw
                .open(path, OpenFlags::READ, FileAttributes::empty())
                .await?
                .handle;
            let result = client
                .read_text(&handle, start_line, max_lines, max_bytes)
                .await;
            client.finish_handle(handle, result).await
        })
        .await
    }

    /// Create or replace the file's contents and wait for the server to
    /// acknowledge every write and close. An interrupted write may be partial.
    pub async fn write_text_file(
        &self,
        path: &str,
        content: &str,
        create_parent_dirs: bool,
    ) -> Result<RemoteWriteResult, SshError> {
        validate_path(path)?;
        self.run("writing remote text", async |client| {
            if create_parent_dirs {
                client.create_parent_dirs(path).await?;
            }
            let handle = client
                .raw
                .open(
                    path,
                    OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                    FileAttributes::empty(),
                )
                .await?
                .handle;
            let result = client.write_bytes(&handle, content.as_bytes()).await;
            let written = result.map(|()| RemoteWriteResult {
                bytes_written: content.len(),
            });
            client.finish_handle(handle, written).await
        })
        .await
    }

    /// Enumerate up to `max_entries` entries in server order, skipping `.`
    /// and `..`. File names with invalid UTF-8 are displayed lossily.
    pub async fn list_dir(
        &self,
        path: &str,
        max_entries: usize,
    ) -> Result<RemoteDirListing, SshError> {
        validate_path(path)?;
        self.run("listing remote directory", async |client| {
            let handle = client.raw.opendir(path).await?.handle;
            let result = client.list_entries(&handle, max_entries).await;
            client.finish_handle(handle, result).await
        })
        .await
    }

    /// Return metadata for the path itself, including symbolic links.
    pub async fn stat(&self, path: &str) -> Result<RemoteFileStat, SshError> {
        validate_path(path)?;
        self.run("reading remote metadata", async |client| {
            let attrs = client.raw.lstat(path).await?.attrs;
            Ok(RemoteFileStat {
                path: path.into(),
                kind: file_kind(&attrs),
                size: attrs.size,
                modified_at: modified_at(&attrs),
                permissions: attrs.permissions,
            })
        })
        .await
    }

    async fn run<T>(
        &self,
        name: &'static str,
        operation: impl AsyncFnOnce(&mut SftpClient) -> Result<T, SshError>,
    ) -> Result<T, SshError> {
        let mut ended = self.ended.clone();
        let mut client = tokio::select! {
            biased;
            error = wait_for_end(&mut ended) => return Err(error),
            client = self.client.lock() => client,
        };
        if self.close.borrow().is_some() || self.peer_closed.load(Ordering::Acquire) {
            return Err(channel_closed());
        }
        let mut cancel = CancelOnDrop(Some(&self.close));
        let operation = async {
            match timeout(self.operation_timeout, operation(&mut client)).await {
                Err(_) | Ok(Err(SshError::Sftp(SftpError::Timeout))) => {
                    Err(SshError::Timeout { operation: name })
                }
                Ok(result) => result,
            }
        };
        tokio::pin!(operation);
        let result = tokio::select! {
            biased;
            result = &mut operation => result,
            error = wait_for_end(&mut ended) => {
                // The decoder can deliver the final reply between the operation
                // poll above and observing ordinary EOF. Give the reply one
                // poll even if the watch receiver used the last Tokio budget.
                if matches!(error, SshError::ChannelClosed { .. })
                    && let Some(result) = tokio::task::unconstrained(operation.as_mut()).now_or_never()
                {
                    result
                } else {
                    Err(error)
                }
            }
        };
        let termination = ended.borrow().clone().or_else(|| {
            self.peer_closed
                .load(Ordering::Acquire)
                .then(channel_closed)
        });
        let result = match (termination, result) {
            (Some(error @ SshError::ChannelClosed { .. }), Err(operation_error))
                if matches!(
                    operation_error,
                    SshError::Timeout { .. }
                        | SshError::Sftp(SftpError::IO(_) | SftpError::UnexpectedBehavior(_))
                ) =>
            {
                Err(error)
            }
            (Some(SshError::ChannelClosed { .. }) | None, result) => result,
            (Some(error), _) => Err(error),
        };
        if matches!(result, Err(SshError::Timeout { .. })) {
            self.close.send_replace(Some(SharedSftpEviction::Timeout));
        }
        cancel.0 = None;
        result
    }
}

impl SshTransport {
    /// Read UTF-8 text through this transport's shared SFTP channel.
    pub async fn sftp_read_text_file(
        &self,
        path: &str,
        start_line: Option<u32>,
        max_lines: Option<u32>,
        max_bytes: usize,
    ) -> Result<RemoteTextFile, SshError> {
        self.shared_sftp
            .run(self, async |fs| {
                fs.read_text_file(path, start_line, max_lines, max_bytes)
                    .await
            })
            .await
    }

    /// Create or replace a remote file through the shared SFTP channel.
    pub async fn sftp_write_text_file(
        &self,
        path: &str,
        content: &str,
        create_parent_dirs: bool,
    ) -> Result<RemoteWriteResult, SshError> {
        self.shared_sftp
            .run(self, async |fs| {
                fs.write_text_file(path, content, create_parent_dirs).await
            })
            .await
    }

    /// Enumerate a remote directory through the shared SFTP channel.
    pub async fn sftp_list_dir(
        &self,
        path: &str,
        max_entries: usize,
    ) -> Result<RemoteDirListing, SshError> {
        self.shared_sftp
            .run(self, async |fs| fs.list_dir(path, max_entries).await)
            .await
    }

    /// Read remote path metadata through the shared SFTP channel.
    pub async fn sftp_stat(&self, path: &str) -> Result<RemoteFileStat, SshError> {
        self.shared_sftp
            .run(self, async |fs| fs.stat(path).await)
            .await
    }
}

#[derive(Debug)]
pub(super) struct SharedSftp {
    transport_id: TransportId,
    timeline: Arc<TransportTimeline>,
    operations: Mutex<()>,
    cache: SyncMutex<SharedSftpCache>,
    idle_timeout: Duration,
    operation_timeout: Duration,
    changed: watch::Sender<()>,
}

#[derive(Debug, Default)]
struct SharedSftpCache {
    busy: bool,
    next_instance_id: u64,
    session: Option<CachedSftp>,
}

impl SharedSftpCache {
    fn take_instance(&mut self, instance_id: u64) -> Option<CachedSftp> {
        self.session
            .as_ref()
            .filter(|session| session.instance_id == instance_id)?;
        self.session.take()
    }
}

#[derive(Debug)]
struct CachedSftp {
    instance_id: u64,
    fs: Arc<RemoteFs>,
    last_used: Instant,
}

impl SharedSftp {
    pub(super) fn new(
        transport_id: TransportId,
        timeline: Arc<TransportTimeline>,
        idle_timeout: Duration,
        operation_timeout: Duration,
    ) -> Self {
        Self {
            transport_id,
            timeline,
            operations: Mutex::new(()),
            cache: SyncMutex::default(),
            idle_timeout,
            operation_timeout,
            changed: watch::channel(()).0,
        }
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    pub(super) fn idle_deadline(&self) -> Option<Instant> {
        let cache = self.cache.lock().unwrap();
        if cache.busy {
            return None;
        }
        cache
            .session
            .as_ref()?
            .last_used
            .checked_add(self.idle_timeout)
    }

    pub(super) fn evict_if_idle(&self) -> bool {
        self.evict_idle(SharedSftpEviction::PermitYield)
    }

    pub(super) fn evict_for_transport_idle(&self) {
        self.evict_idle(SharedSftpEviction::ChannelClosed);
    }

    pub(super) fn evict_expired(&self) {
        self.evict_idle(SharedSftpEviction::Idle60s);
    }

    fn evict_idle(&self, reason: SharedSftpEviction) -> bool {
        let session = {
            let mut cache = self.cache.lock().unwrap();
            if cache.busy {
                return false;
            }
            let Some(session) = cache.session.as_ref() else {
                return false;
            };
            if matches!(reason, SharedSftpEviction::Idle60s)
                && session.last_used.elapsed() < self.idle_timeout
            {
                return false;
            }
            cache.session.take()
        };
        let Some(session) = session else {
            return false;
        };
        self.evict(session, reason);
        true
    }

    fn evict_instance(&self, instance_id: u64, reason: SharedSftpEviction) {
        let session = self.cache.lock().unwrap().take_instance(instance_id);
        if let Some(session) = session {
            self.evict(session, reason);
        }
    }

    fn channel_ended(
        &self,
        instance_id: u64,
        termination: &watch::Sender<Option<SshError>>,
        error: SshError,
        local_eviction: Option<SharedSftpEviction>,
    ) {
        let reason = local_eviction.unwrap_or_else(|| eviction_reason(&error));
        let session = {
            let mut cache = self.cache.lock().unwrap();
            // Cache admission and removal must observe termination together.
            termination.send_replace(Some(error));
            cache.take_instance(instance_id)
        };
        if let Some(session) = session {
            self.evict(session, reason);
        }
    }

    fn evict(&self, session: CachedSftp, reason: SharedSftpEviction) {
        tracing::debug!(transport_id = ?self.transport_id, instance_id = session.instance_id, ?reason, "evicting shared SFTP channel");
        self.timeline
            .shared_sftp(session.instance_id, SharedSftpEvent::Evicted(reason));
        if !session.fs.peer_closed.load(Ordering::Acquire) {
            session.fs.close.send_replace(Some(reason));
        }
    }

    async fn run<T>(
        &self,
        transport: &SshTransport,
        action: impl AsyncFnOnce(&RemoteFs) -> Result<T, SshError>,
    ) -> Result<T, SshError> {
        let _intent = transport.begin_shared_sftp_intent()?;
        let lock = tokio::select! {
            biased;
            reason = transport.wait_closed() => return Err(SshError::TransportClosed(reason)),
            lock = self.operations.lock() => lock,
        };
        self.cache.lock().unwrap().busy = true;
        let mut operation = SharedSftpOperation {
            shared: self,
            lock: Some(lock),
            instance_id: None,
        };
        if let Some(reason) = transport.closed_reason() {
            return Err(SshError::TransportClosed(reason));
        }
        let (instance_id, cached) = {
            let mut cache = self.cache.lock().unwrap();
            if cache
                .session
                .as_ref()
                .is_some_and(|session| session.fs.peer_closed.load(Ordering::Acquire))
                && let Some(session) = cache.session.take()
            {
                self.evict(session, SharedSftpEviction::ChannelClosed);
            }
            if let Some(session) = &cache.session {
                (session.instance_id, Some(Arc::clone(&session.fs)))
            } else {
                cache.next_instance_id += 1;
                (cache.next_instance_id, None)
            }
        };
        let fs = if let Some(fs) = cached {
            tracing::debug!(transport_id = ?self.transport_id, instance_id, "reusing shared SFTP channel");
            self.timeline
                .shared_sftp(instance_id, SharedSftpEvent::Reused);
            fs
        } else {
            let fs = Arc::new(transport.open_shared_sftp(instance_id).await?);
            let mut cache = self.cache.lock().unwrap();
            if let Some(error) = fs.ended.borrow().clone() {
                return Err(error);
            }
            if fs.peer_closed.load(Ordering::Acquire) {
                return Err(channel_closed());
            }
            cache.session = Some(CachedSftp {
                instance_id,
                fs: Arc::clone(&fs),
                last_used: Instant::now(),
            });
            self.timeline
                .shared_sftp(instance_id, SharedSftpEvent::Created);
            fs
        };

        operation.instance_id = Some(instance_id);
        let result = action(&fs).await;
        let healthy_result = result.as_ref().err().is_none_or(is_business_error);
        let healthy_client = fs
            .client
            .try_lock()
            .is_ok_and(|client| !client.cleanup_failed);
        if fs.peer_closed.load(Ordering::Acquire) {
            self.evict_instance(instance_id, SharedSftpEviction::ChannelClosed);
        } else if healthy_result && healthy_client {
            if let Some(session) = self.cache.lock().unwrap().session.as_mut() {
                session.last_used = Instant::now();
            }
        } else {
            let reason = result
                .as_ref()
                .err()
                .map_or(SharedSftpEviction::IoError, eviction_reason);
            self.evict_instance(instance_id, reason);
        }
        operation.instance_id = None;
        result
    }
}

struct SharedSftpOperation<'a> {
    shared: &'a SharedSftp,
    lock: Option<MutexGuard<'a, ()>>,
    instance_id: Option<u64>,
}

impl Drop for SharedSftpOperation<'_> {
    fn drop(&mut self) {
        if let Some(instance_id) = self.instance_id {
            self.shared
                .evict_instance(instance_id, SharedSftpEviction::ChannelClosed);
        }
        self.shared.cache.lock().unwrap().busy = false;
        drop(self.lock.take());
        self.shared.changed.send_replace(());
    }
}

fn eviction_reason(error: &SshError) -> SharedSftpEviction {
    match error {
        SshError::ChannelClosed { .. } | SshError::TransportClosed(_) => {
            SharedSftpEviction::ChannelClosed
        }
        SshError::Timeout { .. } => SharedSftpEviction::Timeout,
        _ => SharedSftpEviction::IoError,
    }
}

struct CancelOnDrop<'a>(Option<&'a watch::Sender<Option<SharedSftpEviction>>>);

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(close) = self.0 {
            // A canceled OPEN or OPENDIR may already have allocated a remote
            // handle. Closing the channel also releases handles we never saw.
            close.send_replace(Some(SharedSftpEviction::ChannelClosed));
        }
    }
}

async fn wait_for_end(ended: &mut watch::Receiver<Option<SshError>>) -> SshError {
    ended
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|error| error.clone())
        .unwrap_or_else(channel_closed)
}

fn channel_closed() -> SshError {
    SshError::ChannelClosed {
        operation: CHANNEL_OPERATION,
    }
}

struct SftpClient {
    raw: RawSftpSession,
    limits: Limits,
    cleanup_failed: bool,
}

impl SftpClient {
    async fn new(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) -> Result<Self, SshError> {
        // SftpSession::read_dir collects all names before returning. The raw
        // client lets us stop sending READDIR requests as soon as the bound
        // is reached while using the same SFTP decoder and request engine.
        let mut raw = RawSftpSession::new(stream);
        let version = raw.init().await?;
        if version.version != protocol::VERSION {
            return Err(SftpError::UnexpectedBehavior(format!(
                "SFTP server returned unsupported protocol version {}",
                version.version
            ))
            .into());
        }
        let limits = if version
            .extensions
            .get(russh_sftp::extensions::LIMITS)
            .is_some_and(|version| version == "1")
        {
            Limits::from(raw.limits().await?)
        } else {
            Limits::default()
        };
        raw.set_limits(limits);
        Ok(Self {
            raw,
            limits,
            cleanup_failed: false,
        })
    }

    async fn finish_handle<T>(
        &mut self,
        handle: SftpHandle,
        result: Result<T, SshError>,
    ) -> Result<T, SshError> {
        let closed = self.raw.close(handle).await;
        // A failed CLOSE invalidates the cache even when the caller receives
        // the earlier operation error.
        self.cleanup_failed |= closed.is_err();
        let value = result?;
        closed?;
        Ok(value)
    }

    async fn read_text(
        &self,
        handle: &SftpHandle,
        start_line: u32,
        max_lines: Option<u32>,
        max_bytes: usize,
    ) -> Result<RemoteTextFile, SshError> {
        let max_chunk = self.chunk_size(self.limits.read_len, DATA_PACKET_OVERHEAD)?;
        let mut text = Vec::new();
        let mut offset = 0;
        let mut line = 1_u64;
        let mut unfinished_line = false;
        let first = u64::from(start_line);
        let end = max_lines.map_or(u64::MAX, |count| first + u64::from(count));

        let (total_lines, byte_cut) = 'read: loop {
            let read_len = if line >= end {
                1
            } else if line >= first {
                // One byte of lookahead distinguishes clipping from EOF.
                max_chunk.min((max_bytes - text.len()).saturating_add(1))
            } else {
                max_chunk
            };
            let data = match self.raw.read(handle, offset, read_len as u32).await {
                Ok(data) if !data.data.is_empty() && data.data.len() <= read_len => data.data,
                Ok(_) => {
                    return Err(
                        SftpError::UnexpectedBehavior("Invalid SFTP read length".into()).into(),
                    );
                }
                Err(error) if has_status(&error, StatusCode::Eof) => {
                    break (Some(line - u64::from(!unfinished_line)), false);
                }
                Err(error) => return Err(error.into()),
            };
            offset += data.len() as u64;
            for part in data.split_inclusive(|byte| *byte == b'\n') {
                if line >= end {
                    break 'read (None, false);
                }
                if line >= first {
                    let available = max_bytes - text.len();
                    if part.len() > available {
                        text.extend_from_slice(&part[..available]);
                        break 'read (None, true);
                    }
                    text.extend_from_slice(part);
                }
                unfinished_line = !part.ends_with(b"\n");
                line += u64::from(!unfinished_line);
            }
        };
        let text = match String::from_utf8(text) {
            Ok(text) => text,
            Err(error) if byte_cut && error.utf8_error().error_len().is_none() => {
                // The byte limit can bisect an otherwise valid code point.
                let valid_len = error.utf8_error().valid_up_to();
                let mut text = error.into_bytes();
                text.truncate(valid_len);
                String::from_utf8(text).map_err(|error| error.utf8_error())?
            }
            Err(error) => return Err(error.utf8_error().into()),
        };
        Ok(RemoteTextFile {
            text,
            start_line,
            total_lines,
            truncated: total_lines.is_none(),
        })
    }

    async fn write_bytes(&self, handle: &SftpHandle, content: &[u8]) -> Result<(), SshError> {
        if content.is_empty() {
            return Ok(());
        }
        let chunk_size = self.chunk_size(
            self.limits.write_len,
            WRITE_PACKET_OVERHEAD + handle.as_bytes().len(),
        )?;
        let mut offset = 0;
        for chunk in content.chunks(chunk_size) {
            self.raw.write(handle, offset, chunk.to_vec()).await?;
            offset += chunk.len() as u64;
        }
        Ok(())
    }

    fn chunk_size(
        &self,
        data_limit: Option<u64>,
        packet_overhead: usize,
    ) -> Result<usize, SftpError> {
        let packet_limit = self
            .limits
            .packet_len
            .unwrap_or(u64::MAX)
            .saturating_sub(packet_overhead as u64);
        let size = (FILE_CHUNK as u64)
            .min(data_limit.unwrap_or(u64::MAX))
            .min(packet_limit);
        if size == 0 {
            return Err(SftpError::Limited(
                "packet has no room for file data".into(),
            ));
        }
        Ok(size as usize)
    }

    async fn create_parent_dirs(&self, path: &str) -> Result<(), SshError> {
        let mut missing = Vec::new();
        let mut current = path;
        while let Some((parent, _)) = current.rsplit_once('/') {
            if parent.is_empty() {
                break;
            }
            match self.raw.stat(parent).await {
                Ok(attrs) if attrs.attrs.is_dir() => break,
                Ok(_) => return Err(SshError::InvalidInput("remote parent is not a directory")),
                Err(error) if has_status(&error, StatusCode::NoSuchFile) => missing.push(parent),
                Err(error) => return Err(error.into()),
            }
            current = parent;
        }

        for parent in missing.into_iter().rev() {
            if let Err(error) = self.raw.mkdir(parent, FileAttributes::empty()).await {
                if !is_business_sftp_error(&error) {
                    return Err(error.into());
                }
                // A concurrent creator can win between STAT and MKDIR.
                match self.raw.stat(parent).await {
                    Ok(attrs) if attrs.attrs.is_dir() => {}
                    Err(error) if !is_business_sftp_error(&error) => {
                        return Err(error.into());
                    }
                    _ => return Err(error.into()),
                }
            }
        }
        Ok(())
    }

    async fn list_entries(
        &self,
        handle: &SftpHandle,
        max_entries: usize,
    ) -> Result<RemoteDirListing, SshError> {
        let mut entries = Vec::new();
        loop {
            let batch = match self.raw.readdir(handle).await {
                Ok(batch) => batch,
                Err(error) if has_status(&error, StatusCode::Eof) => {
                    return Ok(RemoteDirListing {
                        entries,
                        truncated: false,
                    });
                }
                Err(error) => return Err(error.into()),
            };
            for file in batch.files {
                if file.filename == "." || file.filename == ".." {
                    continue;
                }
                if entries.len() == max_entries {
                    return Ok(RemoteDirListing {
                        entries,
                        truncated: true,
                    });
                }
                entries.push(RemoteDirEntry {
                    name: file.filename.to_string(),
                    kind: file_kind(&file.attrs),
                    size: file.attrs.size,
                    modified_at: modified_at(&file.attrs),
                });
            }
        }
    }
}

fn validate_path(path: &str) -> Result<(), SshError> {
    if path.is_empty() || path.contains('\0') {
        return Err(SshError::InvalidInput(
            "expected a nonempty remote path without NUL",
        ));
    }
    Ok(())
}

fn has_status(error: &SftpError, code: StatusCode) -> bool {
    matches!(error, SftpError::Status(status) if status.status_code == code)
}

fn is_business_error(error: &SshError) -> bool {
    match error {
        SshError::InvalidInput(_) | SshError::InvalidText(_) => true,
        SshError::Sftp(error) => is_business_sftp_error(error),
        _ => false,
    }
}

fn is_business_sftp_error(error: &SftpError) -> bool {
    matches!(
        error,
        SftpError::Status(status)
            if matches!(
                status.status_code,
                StatusCode::Eof
                    | StatusCode::NoSuchFile
                    | StatusCode::PermissionDenied
                    | StatusCode::Failure
                    | StatusCode::OpUnsupported
            )
    )
}

fn file_kind(attrs: &FileAttributes) -> RemoteFileKind {
    match attrs.file_type() {
        FileType::File => RemoteFileKind::File,
        FileType::Dir => RemoteFileKind::Dir,
        FileType::Symlink => RemoteFileKind::Symlink,
        FileType::Other => RemoteFileKind::Other,
    }
}

fn modified_at(attrs: &FileAttributes) -> Option<SystemTime> {
    attrs
        .mtime
        .map(|secs| UNIX_EPOCH + Duration::from_secs(secs.into()))
}

pub(super) async fn serve_sftp(
    channel: Channel<client::Msg>,
    reply: oneshot::Sender<Result<RemoteFs, SshError>>,
    deadline: Instant,
    disconnected: watch::Receiver<Option<String>>,
    shared: Option<(Arc<SharedSftp>, u64)>,
    timeline: Arc<TransportTimeline>,
) {
    let kind = if shared.is_some() {
        ChannelKind::SharedSftp
    } else {
        ChannelKind::Sftp
    };
    let operation_timeout = shared
        .as_ref()
        .map_or(OPERATION_TIMEOUT, |(shared, _)| shared.operation_timeout);
    let shared = shared.map(|(shared, instance_id)| (Arc::downgrade(&shared), instance_id));
    let (reader, writer) = channel.split();
    run_sftp(
        reader,
        &writer,
        reply,
        deadline,
        disconnected,
        operation_timeout,
        shared,
    )
    .await;
    close_channel(&writer, true, &timeline, kind).await;
}

async fn run_sftp(
    mut reader: ChannelReadHalf,
    writer: &ChannelWriteHalf<client::Msg>,
    mut reply: oneshot::Sender<Result<RemoteFs, SshError>>,
    deadline: Instant,
    mut disconnected: watch::Receiver<Option<String>>,
    operation_timeout: Duration,
    shared: Option<(Weak<SharedSftp>, u64)>,
) {
    let opening = tokio::select! {
        biased;
        reason = wait_for_disconnect(&mut disconnected) => Err(SshError::TransportClosed(reason)),
        () = reply.closed() => return,
        result = timeout_at(deadline, request_subsystem(&mut reader, writer)) => {
            result.unwrap_or(Err(SshError::Timeout { operation: OPEN_OPERATION }))
        }
    };
    if let Err(error) = opening {
        let _ = reply.send(Err(resolve_transport_error(error, &mut disconnected).await));
        return;
    }

    let (packets, incoming) = mpsc::channel(INBOUND_PACKETS);
    let mut packets = Some(packets);
    let (drained, reader_drained) = oneshot::channel();
    let (_write_lifetime, writer_stopped) = oneshot::channel();
    let transport_lost = Arc::new(Notify::new());
    let peer_closed = Arc::new(AtomicBool::new(false));
    let stream = SftpStream {
        incoming,
        pending: Bytes::new(),
        drained: Some(drained),
        writer: writer.make_writer(),
        writer_stopped,
        transport_lost: Arc::clone(&transport_lost),
    };
    let pump = pump_packets(reader, &mut packets, &peer_closed, reader_drained);
    tokio::pin!(pump);
    let initialized = tokio::select! {
        biased;
        reason = wait_for_disconnect(&mut disconnected) => Err(SshError::TransportClosed(reason)),
        () = reply.closed() => return,
        result = timeout_at(deadline, SftpClient::new(stream)) => {
            result.unwrap_or(Err(SshError::Timeout { operation: OPEN_OPERATION }))
        }
        error = &mut pump => Err(error),
        () = while_peer_open(transport_lost.notified(), &peer_closed) => {
            Err(SshError::TransportClosed(TRANSPORT_CLOSED.into()))
        }
    };
    let client = match initialized {
        Ok(client) => client,
        Err(error) => {
            let error = if peer_closed.load(Ordering::Acquire)
                && !matches!(error, SshError::TransportClosed(_))
            {
                channel_closed()
            } else {
                error
            };
            let _ = reply.send(Err(resolve_transport_error(error, &mut disconnected).await));
            return;
        }
    };

    let (close, mut closing) = watch::channel(None);
    let (termination, ended) = watch::channel(None);
    if reply
        .send(Ok(RemoteFs {
            client: Mutex::new(client),
            close,
            ended,
            peer_closed: Arc::clone(&peer_closed),
            operation_timeout,
        }))
        .is_err()
    {
        return;
    }
    let local_close = async {
        closing
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|reason| *reason)
    };
    let (error, local_eviction) = tokio::select! {
        biased;
        reason = wait_for_disconnect(&mut disconnected) => (SshError::TransportClosed(reason), None),
        error = &mut pump => (error, None),
        reason = while_peer_open(local_close, &peer_closed) => {
            (channel_closed(), reason)
        }
        () = while_peer_open(transport_lost.notified(), &peer_closed) => {
            (SshError::TransportClosed(TRANSPORT_CLOSED.into()), None)
        }
    };
    let error = resolve_transport_error(error, &mut disconnected).await;
    if let Some((shared, instance_id)) = shared
        && let Some(shared) = shared.upgrade()
    {
        shared.channel_ended(instance_id, &termination, error, local_eviction);
    } else {
        termination.send_replace(Some(error));
    }
}

async fn request_subsystem(
    reader: &mut ChannelReadHalf,
    writer: &ChannelWriteHalf<client::Msg>,
) -> Result<(), SshError> {
    let send = async {
        writer
            .request_subsystem(true, SUBSYSTEM)
            .await
            .map_err(|source| SshError::ChannelIo {
                operation: OPEN_OPERATION,
                source: source.into(),
            })
    };
    let confirm = async {
        loop {
            match reader.wait().await {
                Some(ChannelMsg::Success) => return Ok(()),
                Some(ChannelMsg::Failure) => return Err(SshError::SubsystemUnavailable(SUBSYSTEM)),
                Some(ChannelMsg::Close | ChannelMsg::Eof) => {
                    return Err(SshError::ChannelClosed {
                        operation: OPEN_OPERATION,
                    });
                }
                None => return Err(SshError::TransportClosed(TRANSPORT_CLOSED.into())),
                Some(_) => {}
            }
        }
    };
    tokio::try_join!(send, confirm)?;
    Ok(())
}

async fn while_peer_open<T>(event: impl Future<Output = T>, peer_closed: &AtomicBool) -> T {
    let result = event.await;
    if peer_closed.load(Ordering::Acquire) {
        // The inbound decoder owns completion while it drains the final data.
        pending().await
    } else {
        result
    }
}

async fn pump_packets(
    mut reader: ChannelReadHalf,
    packets: &mut Option<mpsc::Sender<Bytes>>,
    peer_closed: &AtomicBool,
    reader_drained: oneshot::Receiver<()>,
) -> SshError {
    let sender = packets.as_ref().expect("SFTP packet pump starts once");
    loop {
        let message = tokio::select! {
            biased;
            () = sender.closed() => return channel_closed(),
            message = reader.wait() => message,
        };
        match message {
            Some(ChannelMsg::Data { data }) if !data.is_empty() => match sender.try_send(data) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => return SshError::SftpBacklog,
                Err(mpsc::error::TrySendError::Closed(_)) => return channel_closed(),
            },
            Some(ChannelMsg::Eof | ChannelMsg::Close) => break,
            Some(_) => {}
            None => return SshError::TransportClosed(TRANSPORT_CLOSED.into()),
        }
    }
    // Stop delivering inbound data and release the SSH inbox. The SFTP
    // decoder sees EOF only after consuming the last queued byte.
    peer_closed.store(true, Ordering::Release);
    drop(reader);
    drop(packets.take());
    let _ = timeout(INBOUND_DRAIN_TIMEOUT, reader_drained).await;
    channel_closed()
}

struct SftpStream<W> {
    incoming: mpsc::Receiver<Bytes>,
    pending: Bytes,
    drained: Option<oneshot::Sender<()>>,
    writer: W,
    writer_stopped: oneshot::Receiver<()>,
    transport_lost: Arc<Notify>,
}

impl<W: Unpin> AsyncRead for SftpStream<W> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.pending.is_empty() {
            match ready!(self.incoming.poll_recv(cx)) {
                Some(data) => self.pending = data,
                None => {
                    if let Some(drained) = self.drained.take() {
                        let _ = drained.send(());
                    }
                    return Poll::Ready(Ok(()));
                }
            }
        }
        let len = self.pending.len().min(buf.remaining());
        buf.put_slice(&self.pending[..len]);
        self.pending.advance(len);
        Poll::Ready(Ok(()))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for SftpStream<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        // The SFTP write task may be awaiting SSH window space when its
        // channel worker stops. Wake that write even if the peer stays silent.
        if self.writer_stopped.is_terminated()
            || Pin::new(&mut self.writer_stopped).poll(cx).is_ready()
        {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        match Pin::new(&mut self.writer).poll_write(cx, data) {
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe => {
                // Wait for the channel worker to publish the transport's reason.
                self.transport_lost.notify_one();
                Poll::Pending
            }
            result => result,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // serve_sftp owns EOF and Close on the SSH channel.
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;

    use tokio::io::AsyncReadExt as _;

    use super::*;

    #[tokio::test]
    async fn operation_repolls_final_reply_delivered_between_select_branches() {
        let (stream, _peer) = tokio::io::duplex(64);
        let (termination, ended) = watch::channel(None);
        let (close, _closing) = watch::channel(None);
        let fs = RemoteFs {
            client: Mutex::new(SftpClient {
                raw: RawSftpSession::new(stream),
                limits: Limits::default(),
                cleanup_failed: false,
            }),
            close,
            ended,
            peer_closed: Arc::new(AtomicBool::new(false)),
            operation_timeout: OPERATION_TIMEOUT,
        };

        for complete_reply in [true, false] {
            termination.send_replace(None);
            let (reply, mut response) = oneshot::channel();
            let mut reply = Some(reply);
            let mut first_poll = true;
            let result = fs
                .run(CHANNEL_OPERATION, async |_| {
                    poll_fn(|cx| {
                        let result = Pin::new(&mut response).poll(cx);
                        if std::mem::take(&mut first_poll) {
                            assert!(result.is_pending());
                            if complete_reply {
                                reply.take().unwrap().send(42).unwrap();
                            }
                            termination.send_replace(Some(channel_closed()));
                        }
                        result.map(|result| result.map_err(|_| channel_closed()))
                    })
                    .await
                })
                .await;
            if complete_reply {
                assert_eq!(result.unwrap(), 42);
            } else {
                assert!(matches!(result, Err(SshError::ChannelClosed { .. })));
            }
        }
    }

    #[tokio::test]
    async fn inbound_drain_signals_only_after_pending_and_queued_bytes_are_read() {
        let (packets, incoming) = mpsc::channel(2);
        let (drained, mut reader_drained) = oneshot::channel();
        let (_writer_lifetime, writer_stopped) = oneshot::channel();
        let mut stream = SftpStream {
            incoming,
            pending: Bytes::new(),
            drained: Some(drained),
            writer: tokio::io::sink(),
            writer_stopped,
            transport_lost: Arc::new(Notify::new()),
        };
        packets.try_send(Bytes::from_static(b"abc")).unwrap();
        packets.try_send(Bytes::from_static(b"de")).unwrap();
        drop(packets);

        let mut bytes = [0; 5];
        stream.read_exact(&mut bytes[..2]).await.unwrap();
        assert!(stream.read(&mut []).await.unwrap() == 0);
        assert!(matches!(
            reader_drained.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        stream.read_exact(&mut bytes[2..]).await.unwrap();
        assert_eq!(&bytes, b"abcde");
        assert!(matches!(
            reader_drained.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(stream.read(&mut bytes).await.unwrap(), 0);
        assert_eq!(reader_drained.try_recv(), Ok(()));
    }
}

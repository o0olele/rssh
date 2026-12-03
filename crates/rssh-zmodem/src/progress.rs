use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use async_channel::Sender;
use chrono::{DateTime, Utc};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TransferId(pub u64);

impl TransferId {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for TransferId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransferStatus {
    Pending,
    AwaitingFileSelection,
    AwaitingConflictDecision,
    InProgress,
    Completed,
    Cancelled,
    Failed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConflictAction {
    Overwrite,
    Resume,
    Rename,
    Skip,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConflictDecision {
    pub action: ConflictAction,
    pub apply_to_all: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConflictInfo {
    pub file_name: String,
    pub local_path: PathBuf,
    pub local_size: u64,
    pub local_modified: Option<DateTime<Utc>>,
    pub remote_size: Option<u64>,
    pub remote_modified: Option<DateTime<Utc>>,
    pub direction: TransferDirection,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransferProgress {
    pub id: TransferId,
    pub direction: TransferDirection,
    pub file_name: String,
    /// One-based once a file is announced. Zero denotes the pending batch.
    pub file_index: usize,
    pub total_files: Option<usize>,
    pub bytes_transferred: u64,
    pub file_total_bytes: Option<u64>,
    pub throughput_bps: f64,
    pub eta_secs: Option<u64>,
    pub status: TransferStatus,
    pub saved_paths: Vec<PathBuf>,
}

const PROGRESS_INTERVAL: Duration = Duration::from_millis(80);

pub(crate) struct Progress {
    tx: Sender<TransferProgress>,
    current: TransferProgress,
    sampled_at: Instant,
    sampled_bytes: u64,
}

impl Progress {
    pub(crate) fn new(
        id: TransferId,
        direction: TransferDirection,
        total_files: Option<usize>,
        tx: Sender<TransferProgress>,
    ) -> Self {
        let progress = Self {
            tx,
            current: TransferProgress {
                id,
                direction,
                file_name: String::new(),
                file_index: 0,
                total_files,
                bytes_transferred: 0,
                file_total_bytes: None,
                throughput_bps: 0.0,
                eta_secs: None,
                status: TransferStatus::Pending,
                saved_paths: Vec::new(),
            },
            sampled_at: Instant::now(),
            sampled_bytes: 0,
        };
        progress.emit();
        progress
    }

    pub(crate) fn file(&mut self, name: String, total: Option<u64>) {
        self.current.file_index += 1;
        self.current.file_name = name;
        self.current.file_total_bytes = total;
        self.current.bytes_transferred = 0;
        self.current.throughput_bps = 0.0;
        self.current.eta_secs = None;
    }

    pub(crate) fn set_total_files(&mut self, total: usize) {
        self.current.total_files = Some(total);
    }

    pub(crate) fn start_at(&mut self, offset: u64) {
        self.set_offset(offset);
        self.status(TransferStatus::InProgress);
    }

    pub(crate) fn set_offset(&mut self, offset: u64) {
        self.current.bytes_transferred = offset;
        self.sampled_bytes = offset;
        self.sampled_at = Instant::now();
    }

    pub(crate) fn position(&self) -> u64 {
        self.current.bytes_transferred
    }

    pub(crate) fn update_position(&mut self, position: u64) {
        self.current.bytes_transferred = position;
        let elapsed = self.sampled_at.elapsed();
        if elapsed >= PROGRESS_INTERVAL {
            let bytes = position.saturating_sub(self.sampled_bytes);
            let sample = bytes as f64 / elapsed.as_secs_f64();
            let old = self.current.throughput_bps;
            self.current.throughput_bps = if old > 0.0 {
                0.75 * old + 0.25 * sample
            } else {
                sample
            };
            self.current.eta_secs = self.current.file_total_bytes.and_then(|total| {
                let rate = self.current.throughput_bps;
                (rate > 0.0).then(|| (total.saturating_sub(position) as f64 / rate).ceil() as u64)
            });
            self.sampled_at = Instant::now();
            self.sampled_bytes = position;
            self.emit();
        }
    }

    pub(crate) fn status(&mut self, status: TransferStatus) {
        self.current.status = status;
        self.emit();
    }

    pub(crate) fn saved(&mut self, path: PathBuf) {
        self.current
            .file_total_bytes
            .get_or_insert(self.current.bytes_transferred);
        self.current.saved_paths.push(path);
        self.emit();
    }

    pub(crate) fn into_saved_paths(self) -> Vec<PathBuf> {
        self.current.saved_paths
    }

    fn emit(&self) {
        // A slow HUD should never apply backpressure to SSH or file I/O.
        let _ = self.tx.try_send(self.current.clone());
    }
}

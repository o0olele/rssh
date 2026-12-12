//! Local SSH and agent diagnostics with an explicit allowlist of persisted fields.

mod schema;

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use chrono::{DateTime, Utc};
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

pub use schema::*;

use crate::{ConfigError, diagnostic_log_directory};

pub const LOG_FILENAME: &str = "rssh-transport-diag.log";
const LOCK_FILENAME: &str = "rssh-transport-diag.lock";
const QUEUE_CAPACITY: usize = 256;
const FILE_LIMIT_BYTES: u64 = 2 * 1024 * 1024;
const HISTORY_FILES: usize = 4;
const LOCK_BACKOFF_MS: [u64; 6] = [5, 10, 20, 40, 80, 160];
static WRITER: OnceLock<Result<DiagnosticWriter, DiagnosticError>> = OnceLock::new();

#[derive(Debug, Serialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum DiagnosticEvent {
    TransportDisconnect(TransportSnapshot),
    Agent(AgentDiagnosticEvent),
    ExecFinished {
        transport_id: u64,
        transport_elapsed_ms: u64,
        channel_id: u32,
        #[serde(flatten)]
        summary: ExecSummary,
    },
}

#[derive(Debug, Serialize)]
pub struct AgentDiagnosticEvent {
    pub transport_id: u64,
    pub transport_elapsed_ms: Option<u64>,
    pub pane_generation: u64,
    pub agent_run_id: u64,
    pub source: AgentDiagnosticSource,
    pub status: AgentDiagnosticStatus,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentDiagnosticSource {
    Pane,
    AgentSession,
    Bridge,
    Mcp,
    NativeAcp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentDiagnosticStatus {
    Starting,
    Idle,
    WaitingModel,
    WaitingApproval,
    RunningTool,
    ToolFinished,
    Cancelling,
    TransportClosed,
    Closed,
}

#[derive(Clone, Copy, Debug, Error)]
pub enum DiagnosticError {
    #[error("the local diagnostic log directory is unavailable")]
    NoDirectory,
    #[error("could not start the local diagnostic writer ({0:?})")]
    Start(io::ErrorKind),
    #[error("could not open the local diagnostic log ({0:?})")]
    Open(io::ErrorKind),
    #[error("could not write the local diagnostic log ({0:?})")]
    Write(io::ErrorKind),
}

pub fn log_path() -> Result<PathBuf, ConfigError> {
    Ok(diagnostic_log_directory()?.join(LOG_FILENAME))
}

/// Start the log writer without waiting for path resolution, file setup, or a lock.
/// `report_error` runs on the writer thread and should return promptly.
pub fn initialize(
    report_error: impl Fn(DiagnosticError) + Send + 'static,
) -> Result<(), DiagnosticError> {
    WRITER
        .get_or_init(|| {
            DiagnosticWriter::start(
                || log_path().map_err(|_| DiagnosticError::NoDirectory),
                report_error,
            )
            .map(|(writer, _worker)| writer)
        })
        .as_ref()
        .map(|_| ())
        .map_err(|error| *error)
}

/// Queue a whitelisted diagnostic event. Returns false if the queue is full or unavailable.
pub fn record(event: DiagnosticEvent) -> bool {
    WRITER
        .get()
        .is_some_and(|writer| writer.as_ref().is_ok_and(|writer| writer.try_record(event)))
}

/// Identify this process in both the UI and the persisted diagnostic records.
pub fn instance_id() -> Uuid {
    static INSTANCE_ID: OnceLock<Uuid> = OnceLock::new();
    *INSTANCE_ID.get_or_init(Uuid::new_v4)
}

struct DiagnosticWriter {
    sender: SyncSender<PendingRecord>,
    dropped: Arc<AtomicU64>,
}

impl DiagnosticWriter {
    fn start(
        resolve_path: impl FnOnce() -> Result<PathBuf, DiagnosticError> + Send + 'static,
        report_error: impl Fn(DiagnosticError) + Send + 'static,
    ) -> Result<(Self, JoinHandle<()>), DiagnosticError> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let worker = {
            let dropped = Arc::clone(&dropped);
            thread::Builder::new()
                .name("rssh-diagnostics".into())
                .spawn(move || match resolve_path() {
                    Ok(path) => write_records(path, receiver, &dropped, report_error),
                    Err(error) => report_error(error),
                })
                .map_err(|error| DiagnosticError::Start(error.kind()))?
        };
        Ok((Self { sender, dropped }, worker))
    }

    fn try_record(&self, event: DiagnosticEvent) -> bool {
        if self
            .sender
            .try_send(PendingRecord {
                timestamp_utc: Utc::now(),
                event,
            })
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }
}

struct PendingRecord {
    timestamp_utc: DateTime<Utc>,
    event: DiagnosticEvent,
}

#[derive(Serialize)]
struct LogRecord<'a> {
    timestamp_utc: DateTime<Utc>,
    // Transport IDs and run IDs are local to an application instance.
    instance_id: Uuid,
    dropped_records: u64,
    #[serde(flatten)]
    event: &'a DiagnosticEvent,
}

fn write_records(
    path: PathBuf,
    receiver: Receiver<PendingRecord>,
    dropped: &AtomicU64,
    report_error: impl Fn(DiagnosticError),
) {
    let log = match RotatingLog::open(path, FILE_LIMIT_BYTES, HISTORY_FILES) {
        Ok(log) => log,
        Err(error) => {
            report_error(DiagnosticError::Open(error.kind()));
            tracing::warn!(kind = ?error.kind(), "Could not open the local diagnostic log");
            return;
        }
    };
    let instance_id = instance_id();
    // Even if startup cannot acquire the lock or open the active file, a later
    // record can retry with the same lock handle.
    let mut last_error = log
        .with_lock(|| log.open_active().map(drop))
        .err()
        .map(|error| {
            report_error(DiagnosticError::Open(error.kind()));
            tracing::warn!(kind = ?error.kind(), "Could not open the local diagnostic log");
            error.kind()
        });
    for pending in receiver {
        let dropped_records = dropped.swap(0, Ordering::Relaxed);
        let record = LogRecord {
            timestamp_utc: pending.timestamp_utc,
            instance_id,
            dropped_records,
            event: &pending.event,
        };
        let result = serde_json::to_vec(&record)
            .map_err(io::Error::other)
            .and_then(|mut bytes| {
                bytes.push(b'\n');
                log.append(&bytes)
            });
        match result {
            Ok(()) => last_error = None,
            Err(error) => {
                dropped.fetch_add(dropped_records + 1, Ordering::Relaxed);
                if last_error != Some(error.kind()) {
                    report_error(DiagnosticError::Write(error.kind()));
                    tracing::warn!(kind = ?error.kind(), "Could not write the local diagnostic log");
                    last_error = Some(error.kind());
                }
            }
        }
    }
}

struct RotatingLog {
    path: PathBuf,
    lock: File,
    max_bytes: u64,
    histories: usize,
}

impl RotatingLog {
    fn open(path: PathBuf, max_bytes: u64, histories: usize) -> io::Result<Self> {
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory)?;
        }
        // The lock file remains in place while the active log is renamed. Every
        // instance opens the active log inside the lock, including on Windows.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_file_name(LOCK_FILENAME))?;
        Ok(Self {
            path,
            lock,
            max_bytes,
            histories,
        })
    }

    fn with_lock(&self, operation: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let mut backoff = LOCK_BACKOFF_MS.into_iter();
        loop {
            match self.lock.try_lock() {
                Ok(()) => {
                    let result = operation();
                    return result.and(self.lock.unlock());
                }
                Err(TryLockError::WouldBlock) => {
                    let delay = backoff.next().ok_or(io::ErrorKind::TimedOut)?;
                    thread::sleep(Duration::from_millis(delay));
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    }

    fn open_active(&self) -> io::Result<File> {
        OpenOptions::new()
            // On Windows an append-only handle cannot truncate a failed write.
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)
    }

    fn append(&self, record: &[u8]) -> io::Result<()> {
        let length = record.len() as u64;
        if length > self.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "diagnostic record too large",
            ));
        }
        self.with_lock(|| {
            let mut active = self.open_active()?;
            if active.metadata()?.len().saturating_add(length) > self.max_bytes {
                drop(active);
                // A failed rename can be retried by the next record. Keep the
                // active file within its byte limit even when rotation fails.
                self.rotate()?;
                active = self.open_active()?;
            }
            append_record(&mut active, |active| {
                active.write_all(record)?;
                active.flush()
            })
        })
    }

    fn rotate(&self) -> io::Result<()> {
        let history = |index| self.path.with_file_name(format!("{LOG_FILENAME}.{index}"));
        ignore_missing(fs::remove_file(history(self.histories)))?;
        for index in (1..self.histories).rev() {
            ignore_missing(fs::rename(history(index), history(index + 1)))?;
        }
        fs::rename(&self.path, history(1))
    }
}

fn append_record(
    active: &mut File,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let pre_len = active.seek(SeekFrom::End(0))?;
    if let Err(error) = write(active) {
        if let Err(rollback) = active.set_len(pre_len) {
            tracing::warn!(kind = ?rollback.kind(), "Could not roll back a diagnostic record");
        }
        return Err(error);
    }
    Ok(())
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("rssh-diag-test-{}", Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn log_path(&self) -> PathBuf {
            self.0.join(LOG_FILENAME)
        }

        fn start_writer(
            &self,
            report_error: impl Fn(DiagnosticError) + Send + 'static,
        ) -> (DiagnosticWriter, JoinHandle<()>) {
            let path = self.log_path();
            DiagnosticWriter::start(move || Ok(path), report_error).unwrap()
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn agent_event() -> DiagnosticEvent {
        DiagnosticEvent::Agent(AgentDiagnosticEvent {
            transport_id: 1,
            transport_elapsed_ms: Some(24),
            pane_generation: 2,
            agent_run_id: 3,
            source: AgentDiagnosticSource::Bridge,
            status: AgentDiagnosticStatus::TransportClosed,
        })
    }

    #[test]
    fn record_without_explicit_initialization_leaves_disk_writer_unset() {
        assert!(!record(agent_event()));
        assert!(WRITER.get().is_none());
    }

    #[test]
    fn file_limit_and_history_count_are_enforced_across_instances() {
        let directory = TestDirectory::new();
        let first = RotatingLog::open(directory.log_path(), 4, HISTORY_FILES).unwrap();
        let second = RotatingLog::open(directory.log_path(), 4, HISTORY_FILES).unwrap();
        for index in 0..12 {
            let log = if index % 2 == 0 { &first } else { &second };
            log.append(format!("{index:x}\n").as_bytes()).unwrap();
        }

        assert_eq!(fs::read_to_string(directory.log_path()).unwrap(), "a\nb\n");
        for index in 1..=HISTORY_FILES {
            let path = directory.0.join(format!("{LOG_FILENAME}.{index}"));
            let first = 10 - 2 * index;
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                format!("{first:x}\n{:x}\n", first + 1)
            );
        }
        assert!(!directory.0.join(format!("{LOG_FILENAME}.5")).exists());
    }

    #[test]
    fn failed_rotation_preserves_limit_and_can_recover() {
        let directory = TestDirectory::new();
        let log = RotatingLog::open(directory.log_path(), 4, HISTORY_FILES).unwrap();
        log.append(b"abc\n").unwrap();
        let blocked = directory.0.join(format!("{LOG_FILENAME}.{HISTORY_FILES}"));
        fs::create_dir(&blocked).unwrap();
        assert!(log.append(b"def\n").is_err());
        assert_eq!(fs::read(log.path.as_path()).unwrap(), b"abc\n");

        fs::remove_dir(blocked).unwrap();
        log.append(b"ghi\n").unwrap();
        assert_eq!(fs::read(log.path.as_path()).unwrap(), b"ghi\n");
        assert_eq!(
            fs::read(directory.0.join(format!("{LOG_FILENAME}.1"))).unwrap(),
            b"abc\n"
        );
    }

    #[test]
    fn short_write_rolls_back_partial_json_before_the_next_record() {
        let directory = TestDirectory::new();
        let log = RotatingLog::open(directory.log_path(), 4096, HISTORY_FILES).unwrap();
        log.append(b"{\"dropped_records\":0}\n").unwrap();

        let result = log.with_lock(|| {
            let mut active = log.open_active()?;
            append_record(&mut active, |active| {
                active.write_all(b"{\"dropped_records\":")?;
                Err(io::ErrorKind::WriteZero.into())
            })
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WriteZero);

        log.append(b"{\"dropped_records\":3}\n").unwrap();
        let contents = fs::read_to_string(directory.log_path()).unwrap();
        let counts: Vec<_> = contents
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["dropped_records"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert_eq!(counts, [0, 3]);
    }

    #[test]
    fn concurrent_instances_serialize_appends_and_rotation() {
        let directory = TestDirectory::new();
        let barrier = std::sync::Barrier::new(2);
        thread::scope(|scope| {
            for instance in 0..2 {
                let log = RotatingLog::open(directory.log_path(), 64, HISTORY_FILES).unwrap();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    for index in 0..10 {
                        log.append(format!("{instance}-{index:02}\n").as_bytes())
                            .unwrap();
                    }
                });
            }
        });
        let active = fs::read_to_string(directory.log_path()).unwrap();
        let history = fs::read_to_string(directory.0.join(format!("{LOG_FILENAME}.1"))).unwrap();
        let mut lines: Vec<_> = active.lines().chain(history.lines()).collect();
        lines.sort_unstable();
        let expected: Vec<_> = (0..2)
            .flat_map(|instance| (0..10).map(move |index| format!("{instance}-{index:02}")))
            .collect();
        assert_eq!(lines, expected);
    }

    #[test]
    fn full_queue_drops_immediately_and_reports_count_with_next_write() {
        let directory = TestDirectory::new();
        let path = directory.log_path();
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let writer = DiagnosticWriter {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        for _ in 0..QUEUE_CAPACITY {
            assert!(writer.try_record(agent_event()));
        }
        assert!(!writer.try_record(agent_event()));
        assert!(!writer.try_record(agent_event()));
        assert_eq!(writer.dropped.load(Ordering::Relaxed), 2);

        let dropped = Arc::clone(&writer.dropped);
        drop(writer);
        write_records(path.clone(), receiver, &dropped, |_| {});
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        let contents = fs::read_to_string(path).unwrap();
        assert_eq!(contents.lines().count(), QUEUE_CAPACITY);
        assert!(
            contents
                .lines()
                .next()
                .unwrap()
                .contains("\"dropped_records\":2")
        );
        assert!(
            contents
                .lines()
                .skip(1)
                .all(|line| line.contains("\"dropped_records\":0"))
        );
    }

    #[test]
    fn writer_emits_only_whitelisted_agent_fields() {
        let directory = TestDirectory::new();
        let (writer, worker) = directory.start_writer(|error| panic!("{error}"));
        assert!(writer.try_record(agent_event()));
        drop(writer);
        worker.join().unwrap();

        let line = fs::read_to_string(directory.log_path()).unwrap();
        let actual: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(actual.as_object().unwrap().len(), 10);
        assert!(actual["timestamp_utc"].as_str().unwrap().ends_with('Z'));
        assert_eq!(actual["instance_id"], instance_id().to_string());
        assert_eq!(actual["event_type"], "agent");
        assert_eq!(actual["dropped_records"], 0);
        assert_eq!(actual["transport_id"], 1);
        assert_eq!(actual["transport_elapsed_ms"], 24);
        assert_eq!(actual["pane_generation"], 2);
        assert_eq!(actual["agent_run_id"], 3);
        assert_eq!(actual["source"], "bridge");
        assert_eq!(actual["status"], "transport_closed");
    }

    #[test]
    fn writer_emits_only_whitelisted_exec_fields() {
        let directory = TestDirectory::new();
        let (writer, worker) = directory.start_writer(|error| panic!("{error}"));
        assert!(writer.try_record(DiagnosticEvent::ExecFinished {
            transport_id: 1,
            transport_elapsed_ms: 24,
            channel_id: 3,
            summary: ExecSummary {
                exit_status: Some(105),
                exit_signal: None,
                termination: ExecOutcome::Exited,
                stdout_bytes: 63,
                stderr_bytes: 0,
                stdout_truncated: false,
                stderr_truncated: false,
            },
        }));
        drop(writer);
        worker.join().unwrap();

        let line = fs::read_to_string(directory.log_path()).unwrap();
        let actual: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(actual.as_object().unwrap().len(), 14);
        assert_eq!(actual["event_type"], "exec_finished");
        assert_eq!(actual["transport_id"], 1);
        assert_eq!(actual["transport_elapsed_ms"], 24);
        assert_eq!(actual["channel_id"], 3);
        assert_eq!(actual["exit_status"], 105);
        assert!(actual["exit_signal"].is_null());
        assert_eq!(actual["termination"], "exited");
        assert_eq!(actual["stdout_bytes"], 63);
        assert_eq!(actual["stderr_bytes"], 0);
        assert_eq!(actual["stdout_truncated"], false);
        assert_eq!(actual["stderr_truncated"], false);
    }

    #[test]
    fn exec_signal_names_cannot_persist_peer_text() {
        for (input, expected) in [("TERM", "TERM"), ("private text@host", "OTHER")] {
            let signal = ExecSignalName::from_ssh_name(input);
            assert_eq!(serde_json::to_value(signal).unwrap(), expected);
        }
    }

    #[test]
    fn writer_discards_peer_text_and_unknown_algorithm_names() {
        let directory = TestDirectory::new();
        let (writer, worker) = directory.start_writer(|error| panic!("{error}"));
        let raw_banner =
            b"SSH-2.0-OpenSSH_9.9 user@private-host: command, prompt, stderr, credential";
        let summary = DisconnectSummary {
            classification: DisconnectClass::TcpEof,
            source: DisconnectSource::Join,
            error: Some(DisconnectError::UnexpectedEof),
            remote_reason_code: None,
            connected_duration_ms: 100,
            since_last_tcp_rx_ms: Some(10),
            since_last_tcp_tx_ms: Some(20),
            saw_tcp_eof: true,
            tcp_eof_delta_ms: Some(0),
        };
        let snapshot = TransportSnapshot::new(
            42,
            summary,
            Some(PeerIdentification::from_ssh_banner(raw_banner)),
            Some(NegotiatedAlgorithms {
                kex: AlgorithmName::from_ssh_name("untrusted-kex@private-host"),
                host_key: AlgorithmName::from_ssh_name("ssh-ed25519"),
                cipher: None,
                client_mac: None,
                server_mac: None,
                client_compression: AlgorithmName::from_ssh_name("none"),
                server_compression: AlgorithmName::from_ssh_name("zlib@openssh.com"),
                strict_kex: true,
            }),
            TcpSnapshot::default(),
            KeepaliveConfig {
                ssh_interval_secs: 30,
                ssh_max_misses: 3,
                tcp: TcpKeepalive::Enabled,
            },
            ChannelCounts::default(),
            vec![
                TimelineEntry {
                    at_ms: 10,
                    event: TimelineEvent::Channel {
                        kind: Some(ChannelKind::Exec),
                        channel_id: None,
                        event: ChannelEvent::OpenRejected {
                            reason_code: 4,
                            reason: OpenFailureClass::ResourceShortage,
                        },
                    },
                },
                TimelineEntry {
                    at_ms: 20,
                    event: TimelineEvent::SharedSftp {
                        instance_id: 1,
                        event: SharedSftpEvent::Evicted(SharedSftpEviction::Idle60s),
                    },
                },
            ],
        );
        assert!(writer.try_record(DiagnosticEvent::TransportDisconnect(snapshot)));
        drop(writer);
        worker.join().unwrap();

        let line = fs::read_to_string(directory.log_path()).unwrap();
        let actual: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(actual["event_type"], "transport_disconnect");
        assert_eq!(actual["transport_id"], 42);
        assert_eq!(actual["peer"]["protocol"], "2.0");
        assert_eq!(actual["peer"]["software"], "open_ssh");
        assert_eq!(actual["classification"], "tcp_eof");
        assert_eq!(actual["algorithms"]["host_key"], "ssh-ed25519");
        assert!(actual["algorithms"]["kex"].is_null());
        assert_eq!(actual["timeline"][0]["reason_code"], 4);
        assert_eq!(actual["timeline"][1]["reason"], "idle_60s");
        for private in [
            "OpenSSH_9.9",
            "private-host",
            "command",
            "prompt",
            "stderr",
            "credential",
        ] {
            assert!(!line.contains(private));
        }
    }

    #[test]
    fn worker_reports_local_setup_failure_to_startup() {
        let directory = TestDirectory::new();
        fs::create_dir(directory.log_path()).unwrap();
        let (report, errors) = mpsc::channel();
        let (writer, worker) = directory.start_writer(move |error| report.send(error).unwrap());
        assert!(matches!(
            errors.recv_timeout(Duration::from_secs(3)),
            Ok(DiagnosticError::Open(_))
        ));
        fs::remove_dir(directory.log_path()).unwrap();
        assert!(writer.try_record(agent_event()));
        drop(writer);
        worker.join().unwrap();
        assert_eq!(
            fs::read_to_string(directory.log_path())
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn contended_startup_lock_reports_a_bounded_failure_from_the_worker() {
        let directory = TestDirectory::new();
        let holder = RotatingLog::open(directory.log_path(), 4096, HISTORY_FILES).unwrap();
        holder.lock.lock().unwrap();
        let (report, errors) = mpsc::channel();
        let (resolve_path, resolving) = mpsc::channel();
        let (started, startup) = mpsc::channel();
        let path = directory.log_path();
        let starter = thread::spawn(move || {
            let writer = DiagnosticWriter::start(
                move || {
                    resolving.recv().map_err(|_| DiagnosticError::NoDirectory)?;
                    Ok(path)
                },
                move |error| report.send(error).unwrap(),
            );
            let _ = started.send(writer);
        });
        let (writer, worker) = startup
            .recv_timeout(Duration::from_secs(3))
            .expect("startup should return before the worker resolves the path")
            .unwrap();
        resolve_path.send(()).unwrap();
        starter.join().unwrap();

        assert!(matches!(
            errors.recv_timeout(Duration::from_secs(3)),
            Ok(DiagnosticError::Open(io::ErrorKind::TimedOut))
        ));
        holder.lock.unlock().unwrap();
        assert!(writer.try_record(agent_event()));
        drop(writer);
        worker.join().unwrap();
        assert_eq!(
            fs::read_to_string(directory.log_path())
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn worker_reports_write_failure_and_carries_the_drop_count_forward() {
        let directory = TestDirectory::new();
        File::create(directory.log_path())
            .unwrap()
            .set_len(FILE_LIMIT_BYTES)
            .unwrap();
        let blocked = directory.0.join(format!("{LOG_FILENAME}.{HISTORY_FILES}"));
        fs::create_dir(&blocked).unwrap();
        let (report, errors) = mpsc::channel();
        let (writer, worker) = directory.start_writer(move |error| report.send(error).unwrap());

        assert!(writer.try_record(agent_event()));
        assert!(matches!(
            errors.recv_timeout(Duration::from_secs(3)),
            Ok(DiagnosticError::Write(_))
        ));
        fs::remove_dir(blocked).unwrap();
        assert!(writer.try_record(agent_event()));
        drop(writer);
        worker.join().unwrap();

        let active = fs::read_to_string(directory.log_path()).unwrap();
        let actual: serde_json::Value = serde_json::from_str(&active).unwrap();
        assert_eq!(actual["dropped_records"], 1);
    }
}

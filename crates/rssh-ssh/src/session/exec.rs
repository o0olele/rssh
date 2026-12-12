use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rssh_config::diagnostics::{
    ChannelEvent, ChannelKind, ExecOutcome, ExecSignalName, ExecSummary,
};
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Sig, client};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout};

use super::SshError;
use super::diagnostics::TransportTimeline;
use super::transport::{
    TRANSPORT_CLOSED, close_channel, resolve_transport_error, send_channel_eof, wait_for_disconnect,
};

const DEFAULT_OUTPUT_LIMIT: usize = 256 * 1024;
const CANCEL_GRACE: Duration = Duration::from_millis(250);

/// Deadline and independent byte limits for one non-PTY command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecOptions {
    /// Includes channel opening and exec request confirmation.
    pub timeout: Duration,
    pub stdout_max_bytes: usize,
    pub stderr_max_bytes: usize,
    /// Limit for the combined UTF-8 output view. Zero disables its buffer.
    pub terminal_max_bytes: usize,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            stdout_max_bytes: DEFAULT_OUTPUT_LIMIT,
            stderr_max_bytes: DEFAULT_OUTPUT_LIMIT,
            terminal_max_bytes: DEFAULT_OUTPUT_LIMIT,
        }
    }
}

/// The most recent stdout and stderr bytes, each with its own truncation flag.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Bounded UTF-8 stdout and stderr in SSH packet order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecTerminalOutput {
    pub text: String,
    /// Raw byte position to pass to [`ExecChannel::terminal_output_since`].
    pub next_offset: u64,
    /// Some requested bytes fell outside the retained output or text limit.
    pub truncated: bool,
}

/// The server's SSH exit-signal notification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecExitSignal {
    pub signal_name: String,
    pub core_dumped: bool,
    pub error_message: String,
    pub lang_tag: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecTermination {
    Exited,
    Killed,
    TimedOut,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecResult {
    pub output: ExecOutput,
    pub exit_status: Option<u32>,
    pub exit_signal: Option<ExecExitSignal>,
    pub termination: ExecTermination,
}

/// A running or completed command. Dropping the handle cancels a running command.
#[derive(Debug)]
pub struct ExecChannel {
    capture: Arc<Mutex<ExecCapture>>,
    cancel: watch::Sender<bool>,
    completion: watch::Receiver<Option<Result<ExecCompletion, SshError>>>,
}

impl ExecChannel {
    /// Snapshot the two output streams during or after execution.
    pub fn output(&self) -> ExecOutput {
        self.capture.lock().unwrap().output()
    }

    /// Snapshot all retained output in the order received from the server.
    pub fn terminal_output(&self) -> ExecTerminalOutput {
        self.terminal_output_since(0)
    }

    /// Read combined output incrementally from a previous `next_offset`.
    ///
    /// Offsets count raw SSH stdout and stderr bytes. An unfinished final UTF-8
    /// sequence is deferred while the command runs. Invalid UTF-8 is replaced,
    /// and truncation retains complete characters within the configured limit.
    pub fn terminal_output_since(&self, offset: u64) -> ExecTerminalOutput {
        let (mut bytes, offset_lost, raw_end, limit, finished) = {
            let capture = self.capture.lock().unwrap();
            let terminal = &capture.terminal;
            let first = terminal.total - terminal.bytes.len() as u64;
            let start = offset.clamp(first, terminal.total);
            (
                terminal
                    .bytes
                    .range((start - first) as usize..)
                    .copied()
                    .collect::<Vec<_>>(),
                offset < first,
                terminal.total,
                terminal.limit,
                capture.finished,
            )
        };
        let leading = if offset_lost {
            bytes
                .iter()
                .take_while(|&&byte| is_utf8_continuation(byte))
                .count()
        } else {
            0
        };
        let end = if finished {
            bytes.len()
        } else {
            leading + complete_utf8_len(&bytes[leading..])
        };
        let next_offset = raw_end - (bytes.len() - end) as u64;
        bytes.truncate(end);
        let mut text = String::from_utf8_lossy(&bytes[leading..]).into_owned();
        let rendered_overflow = text.len().saturating_sub(limit);
        if rendered_overflow != 0 {
            text.drain(..text.ceil_char_boundary(rendered_overflow));
        }
        ExecTerminalOutput {
            text,
            next_offset,
            truncated: offset_lost || rendered_overflow != 0,
        }
    }

    /// Wait for teardown and return final output and any exit code or signal.
    /// A timeout or local kill retains partial output in the returned result.
    pub async fn wait_for_exit(&self) -> Result<ExecResult, SshError> {
        let mut completion = self.completion.clone();
        let completion = completion
            .wait_for(Option::is_some)
            .await
            .map_err(|_| SshError::TransportClosed(TRANSPORT_CLOSED.into()))?
            .as_ref()
            .unwrap()
            .clone()?;
        Ok(ExecResult {
            output: self.output(),
            exit_status: completion.exit_status,
            exit_signal: completion.exit_signal,
            termination: completion.termination,
        })
    }

    /// Ask the server to kill the command, close its channel, and retain the
    /// output and any exit notification received during the bounded teardown.
    pub async fn kill(&self) -> Result<ExecResult, SshError> {
        self.cancel.send_replace(true);
        self.wait_for_exit().await
    }
}

#[derive(Debug)]
struct ExecCapture {
    stdout: OutputTail,
    stderr: OutputTail,
    terminal: OutputTail,
    finished: bool,
}

impl ExecCapture {
    fn new(options: ExecOptions) -> Self {
        Self {
            stdout: OutputTail::new(options.stdout_max_bytes),
            stderr: OutputTail::new(options.stderr_max_bytes),
            terminal: OutputTail::new(options.terminal_max_bytes),
            finished: false,
        }
    }

    fn output(&self) -> ExecOutput {
        ExecOutput {
            stdout: self.stdout.bytes.iter().copied().collect(),
            stderr: self.stderr.bytes.iter().copied().collect(),
            stdout_truncated: self.stdout.truncated(),
            stderr_truncated: self.stderr.truncated(),
        }
    }

    fn summary(&self, peer: &PeerExit, termination: ExecOutcome) -> ExecSummary {
        ExecSummary {
            exit_status: peer.exit_status,
            exit_signal: peer
                .exit_signal
                .as_ref()
                .map(|signal| ExecSignalName::from_ssh_name(&signal.signal_name)),
            termination,
            stdout_bytes: self.stdout.total,
            stderr_bytes: self.stderr.total,
            stdout_truncated: self.stdout.truncated(),
            stderr_truncated: self.stderr.truncated(),
        }
    }
}

#[derive(Debug)]
struct OutputTail {
    bytes: VecDeque<u8>,
    total: u64,
    limit: usize,
}

impl OutputTail {
    fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            total: 0,
            limit,
        }
    }

    fn push(&mut self, data: &[u8]) {
        self.total = self.total.saturating_add(data.len() as u64);
        let data = &data[data.len().saturating_sub(self.limit)..];
        let discard = self.bytes.len().saturating_sub(self.limit - data.len());
        self.bytes.drain(..discard);
        self.bytes.extend(data);
    }

    fn truncated(&self) -> bool {
        self.bytes.len() as u64 != self.total
    }
}

fn is_utf8_continuation(byte: u8) -> bool {
    byte & 0b1100_0000 == 0b1000_0000
}

fn complete_utf8_len(bytes: &[u8]) -> usize {
    // An incomplete UTF-8 sequence can occupy only the final three bytes.
    let tail_start = bytes.len().saturating_sub(3);
    let tail = &bytes[tail_start..];
    if let Some(index) = tail.iter().rposition(|&byte| !is_utf8_continuation(byte))
        && std::str::from_utf8(&tail[index..]).is_err_and(|error| error.error_len().is_none())
    {
        return tail_start + index;
    }
    bytes.len()
}

#[derive(Clone, Debug)]
struct ExecCompletion {
    exit_status: Option<u32>,
    exit_signal: Option<ExecExitSignal>,
    termination: ExecTermination,
}

#[derive(Default)]
struct PeerExit {
    exit_status: Option<u32>,
    exit_signal: Option<ExecExitSignal>,
    eof: bool,
}

impl PeerExit {
    fn record(&mut self, message: ChannelMsg, capture: &Mutex<ExecCapture>) {
        match message {
            ChannelMsg::Data { data } => {
                let mut capture = capture.lock().unwrap();
                capture.stdout.push(&data);
                capture.terminal.push(&data);
            }
            ChannelMsg::ExtendedData { data, ext: 1 } => {
                let mut capture = capture.lock().unwrap();
                capture.stderr.push(&data);
                capture.terminal.push(&data);
            }
            ChannelMsg::Eof => self.eof = true,
            ChannelMsg::ExitStatus { exit_status } => self.exit_status = Some(exit_status),
            ChannelMsg::ExitSignal {
                signal_name,
                core_dumped,
                error_message,
                lang_tag,
            } => {
                self.exit_signal = Some(ExecExitSignal {
                    signal_name: ssh_signal_name(signal_name),
                    core_dumped,
                    error_message,
                    lang_tag,
                });
            }
            _ => {}
        }
    }

    fn complete(&self) -> bool {
        self.eof && (self.exit_status.is_some() || self.exit_signal.is_some())
    }
}

fn ssh_signal_name(signal: Sig) -> String {
    match signal {
        Sig::ABRT => "ABRT",
        Sig::ALRM => "ALRM",
        Sig::FPE => "FPE",
        Sig::HUP => "HUP",
        Sig::ILL => "ILL",
        Sig::INT => "INT",
        Sig::KILL => "KILL",
        Sig::PIPE => "PIPE",
        Sig::QUIT => "QUIT",
        Sig::SEGV => "SEGV",
        Sig::TERM => "TERM",
        Sig::USR1 => "USR1",
        Sig::Custom(name) => return name,
    }
    .to_owned()
}

pub(super) async fn serve_exec(
    channel: Channel<client::Msg>,
    command: Vec<u8>,
    options: ExecOptions,
    deadline: Instant,
    mut ready: oneshot::Sender<Result<ExecChannel, SshError>>,
    mut disconnected: watch::Receiver<Option<String>>,
    timeline: Arc<TransportTimeline>,
) {
    let (mut reader, writer) = channel.split();
    let capture = Arc::new(Mutex::new(ExecCapture::new(options)));
    let mut peer = PeerExit::default();
    let mut request_sent = false;
    let start = tokio::select! {
        biased;
        reason = wait_for_disconnect(&mut disconnected) => Some(Err(SshError::TransportClosed(reason))),
        () = ready.closed() => None,
        () = sleep_until(deadline) => Some(Err(SshError::Timeout { operation: "exec request" })),
        result = start_exec(command, &mut reader, &writer, &capture, &mut peer, &mut request_sent) => Some(result),
    };
    if !matches!(start, Some(Ok(()))) {
        let cancel_pending_exec =
            request_sent && matches!(start, None | Some(Err(SshError::Timeout { .. })));
        let error = if let Some(Err(error)) = start {
            Some(resolve_transport_error(error, &mut disconnected).await)
        } else {
            None
        };
        let outcome = match &error {
            Some(SshError::ExecRejected) => {
                timeline.channel(
                    Some(ChannelKind::Exec),
                    Some(writer.id()),
                    ChannelEvent::ExecRequestRejected,
                );
                ExecOutcome::RequestRejected
            }
            Some(SshError::Timeout { .. }) => ExecOutcome::RequestTimedOut,
            Some(SshError::ChannelClosed { .. }) => ExecOutcome::RequestClosed,
            Some(SshError::TransportClosed(_)) => ExecOutcome::TransportClosed,
            Some(_) => ExecOutcome::RequestFailed,
            None => ExecOutcome::RequestCanceled,
        };
        let summary = capture.lock().unwrap().summary(&peer, outcome);
        timeline.exec_finished(writer.id(), summary);
        if let Some(error) = error {
            let _ = ready.send(Err(error));
        }
        drop(reader);
        if cancel_pending_exec {
            let _ = timeout(CANCEL_GRACE, writer.signal(Sig::KILL)).await;
        }
        close_channel(&writer, cancel_pending_exec, &timeline, ChannelKind::Exec).await;
        return;
    }

    timeline.channel(
        Some(ChannelKind::Exec),
        Some(writer.id()),
        ChannelEvent::ExecRequestAccepted,
    );
    let (cancel, mut canceled) = watch::channel(false);
    let (completed, completion) = watch::channel(None);
    let _ = ready.send(Ok(ExecChannel {
        capture: capture.clone(),
        cancel,
        completion,
    }));

    let mut eof_sent = false;
    let mut termination = tokio::select! {
        biased;
        reason = wait_for_disconnect(&mut disconnected) => Err(SshError::TransportClosed(reason)),
        _ = canceled.wait_for(|canceled| *canceled) => Ok(ExecTermination::Killed),
        () = sleep_until(deadline) => Ok(ExecTermination::TimedOut),
        result = run_exec(
            receive_output(&mut reader, &capture, &mut peer),
            writer.eof(),
            &mut eof_sent,
            |event| timeline.channel(Some(ChannelKind::Exec), Some(writer.id()), event),
        ) => {
            result.map(|()| ExecTermination::Exited)
        }
    };

    if matches!(
        termination,
        Ok(ExecTermination::Killed | ExecTermination::TimedOut)
    ) {
        let canceled = tokio::select! {
            biased;
            reason = wait_for_disconnect(&mut disconnected) => Err(SshError::TransportClosed(reason)),
            result = cancel_exec(&mut reader, &writer, &capture, &mut peer, &mut eof_sent, &timeline) => result,
        };
        if let Err(error) = canceled {
            termination = Err(error);
        }
    }

    if let Err(error) = termination {
        termination = Err(resolve_transport_error(error, &mut disconnected).await);
    }

    // Dropping the inbox before sending close unblocks russh even if the remote
    // keeps producing data after the cancellation grace period.
    drop(reader);
    close_channel(&writer, !eof_sent, &timeline, ChannelKind::Exec).await;
    let outcome = match &termination {
        Ok(ExecTermination::Exited) => ExecOutcome::Exited,
        Ok(ExecTermination::Killed) => ExecOutcome::Killed,
        Ok(ExecTermination::TimedOut) => ExecOutcome::TimedOut,
        Err(_) => ExecOutcome::TransportClosed,
    };
    let summary = {
        let mut capture = capture.lock().unwrap();
        capture.finished = true;
        capture.summary(&peer, outcome)
    };
    timeline.exec_finished(writer.id(), summary);
    completed.send_replace(Some(termination.map(|termination| ExecCompletion {
        exit_status: peer.exit_status,
        exit_signal: peer.exit_signal,
        termination,
    })));
}

async fn start_exec(
    command: Vec<u8>,
    reader: &mut ChannelReadHalf,
    writer: &ChannelWriteHalf<client::Msg>,
    capture: &Mutex<ExecCapture>,
    peer: &mut PeerExit,
    sent: &mut bool,
) -> Result<(), SshError> {
    let request = writer.exec(true, command);
    tokio::pin!(request);
    loop {
        tokio::select! {
            result = &mut request, if !*sent => {
                result.map_err(|source| SshError::ChannelIo {
                    operation: "exec request",
                    source: Arc::new(source),
                })?;
                *sent = true;
            }
            message = reader.wait() => match message {
                Some(ChannelMsg::Success) => return Ok(()),
                Some(ChannelMsg::Failure) => return Err(SshError::ExecRejected),
                Some(ChannelMsg::Close) => return Err(SshError::ChannelClosed {
                    operation: "exec request",
                }),
                Some(message) => peer.record(message, capture),
                None => return Err(SshError::TransportClosed(TRANSPORT_CLOSED.into())),
            }
        }
    }
}

async fn run_exec<E>(
    receive: impl Future<Output = Result<(), SshError>>,
    eof: impl Future<Output = Result<(), E>>,
    eof_sent: &mut bool,
    record: impl FnOnce(ChannelEvent),
) -> Result<(), SshError> {
    tokio::pin!(receive);
    // Keep the queue reservation alive while reading output. The caller
    // bounds both futures with the command's deadline.
    tokio::select! {
        result = eof => {
            if result.is_err() {
                record(ChannelEvent::LocalEofFailed);
                return Err(SshError::TransportClosed(TRANSPORT_CLOSED.into()));
            }
            *eof_sent = true;
            record(ChannelEvent::LocalEofQueued);
            receive.await
        }
        result = &mut receive => result,
    }
}

async fn receive_output(
    reader: &mut ChannelReadHalf,
    capture: &Mutex<ExecCapture>,
    peer: &mut PeerExit,
) -> Result<(), SshError> {
    while !peer.complete() {
        match reader.wait().await {
            Some(ChannelMsg::Close) => break,
            Some(message) => peer.record(message, capture),
            None => return Err(SshError::TransportClosed(TRANSPORT_CLOSED.into())),
        }
    }
    Ok(())
}

async fn cancel_exec(
    reader: &mut ChannelReadHalf,
    writer: &ChannelWriteHalf<client::Msg>,
    capture: &Mutex<ExecCapture>,
    peer: &mut PeerExit,
    eof_sent: &mut bool,
    timeline: &TransportTimeline,
) -> Result<(), SshError> {
    let graceful = async {
        let receive = receive_output(reader, capture, peer);
        tokio::pin!(receive);
        tokio::select! {
            () = async {
                let _ = writer.signal(Sig::KILL).await;
                if !*eof_sent {
                    *eof_sent = matches!(send_channel_eof(writer, timeline, ChannelKind::Exec).await, ChannelEvent::LocalEofQueued);
                }
            } => receive.await,
            result = &mut receive => result,
        }
    };
    timeout(CANCEL_GRACE, graceful).await.unwrap_or(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_diagnostics_count_the_full_streams_before_truncation() {
        let mut capture = ExecCapture::new(ExecOptions {
            stdout_max_bytes: 3,
            stderr_max_bytes: 0,
            ..ExecOptions::default()
        });
        capture.stdout.push(b"abc");
        capture.stdout.push(b"def");
        capture.stderr.push(b"private error");
        let summary = capture.summary(&PeerExit::default(), ExecOutcome::TimedOut);
        assert_eq!(summary.stdout_bytes, 6);
        assert_eq!(summary.stderr_bytes, 13);
        assert!(summary.stdout_truncated && summary.stderr_truncated);
    }

    #[tokio::test]
    async fn initial_stdin_eof_survives_send_queue_backpressure_while_reading_output() {
        let (send, mut queue) = tokio::sync::mpsc::channel(1);
        send.try_send("pending SSH message").unwrap();
        let (output, stdout) = oneshot::channel();
        let (output_read, read) = oneshot::channel();
        let (exit, exited) = oneshot::channel();
        let mut eof_sent = false;
        let mut events = Vec::new();
        let receive = async {
            assert_eq!(stdout.await.unwrap(), b"stdout");
            output_read.send(()).unwrap();
            exited.await.unwrap();
            Ok(())
        };
        let peer = async {
            output.send(b"stdout").unwrap();
            read.await.unwrap();
            // Hold the queue full beyond the 500 ms shutdown EOF budget.
            tokio::time::sleep(Duration::from_millis(650)).await;
            assert_eq!(queue.recv().await, Some("pending SSH message"));
            assert_eq!(queue.recv().await, Some("stdin EOF"));
            exit.send(()).unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                run_exec(receive, send.send("stdin EOF"), &mut eof_sent, |event| {
                    events.push(event)
                }),
                peer,
            )
        })
        .await
        .expect("exec should send stdin EOF before its deadline");
        result.unwrap();
        assert!(eof_sent);
        assert_eq!(events, [ChannelEvent::LocalEofQueued]);
    }

    fn terminal_with_limit(terminal_max_bytes: usize) -> ExecChannel {
        ExecChannel {
            capture: Arc::new(Mutex::new(ExecCapture::new(ExecOptions {
                terminal_max_bytes,
                ..ExecOptions::default()
            }))),
            cancel: watch::channel(false).0,
            completion: watch::channel(None).1,
        }
    }

    #[test]
    fn terminal_output_defers_partial_utf8_and_keeps_character_boundaries() {
        let channel = terminal_with_limit(6);
        let rainbow = "🌈".as_bytes();
        {
            let mut capture = channel.capture.lock().unwrap();
            capture.terminal.push(b"a");
            capture.terminal.push(&rainbow[..2]);
        }
        let first = channel.terminal_output();
        assert_eq!(first.text, "a");
        assert_eq!(first.next_offset, 1);
        assert!(!first.truncated);

        {
            let mut capture = channel.capture.lock().unwrap();
            capture.terminal.push(&rainbow[2..]);
            capture.terminal.push(b"b");
        }
        let next = channel.terminal_output_since(first.next_offset);
        assert_eq!(next.text, "🌈b");
        assert_eq!(next.next_offset, 6);
        assert!(!next.truncated);

        channel
            .capture
            .lock()
            .unwrap()
            .terminal
            .push("中".as_bytes());
        let tail = channel.terminal_output();
        assert_eq!(tail.text, "b中");
        assert_eq!(tail.next_offset, 9);
        assert!(tail.truncated);
    }

    #[test]
    fn terminal_output_bounds_invalid_utf8_and_flushes_incomplete_final_bytes() {
        let channel = terminal_with_limit(4);
        channel.capture.lock().unwrap().terminal.push(b"a\xffb\xf0");
        let running = channel.terminal_output();
        assert_eq!(running.text, "�b");
        assert_eq!(running.next_offset, 3);
        assert!(running.truncated);

        channel.capture.lock().unwrap().finished = true;
        let finished = channel.terminal_output_since(running.next_offset);
        assert_eq!(finished.text, "�");
        assert_eq!(finished.next_offset, 4);
        assert!(!finished.truncated);
    }
}

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::{fmt, io};

use rssh_config::diagnostics::{
    AlgorithmName, ChannelCounts, ChannelEvent, ChannelKind, DiagnosticEvent, ExecSummary,
    KeepaliveConfig, NegotiatedAlgorithms, OpenFailureClass, PeerIdentification, SharedSftpEvent,
    TRANSPORT_TIMELINE_CAPACITY, TimelineEntry, TimelineEvent, TransportSnapshot,
};
use russh::{ChannelId, ChannelOpenFailure};

use super::TransportId;
use super::observed_tcp::TcpObservation;

pub use rssh_config::diagnostics::{
    DisconnectClass, DisconnectError, DisconnectSource, DisconnectSummary,
};

/// Retain this handle to retrieve the final summary after a pane disconnects.
#[derive(Clone, Debug)]
pub struct TransportDiagnostics(Arc<TransportTimeline>);

impl TransportDiagnostics {
    pub(super) fn new(timeline: Arc<TransportTimeline>) -> Self {
        Self(timeline)
    }

    pub fn id(&self) -> TransportId {
        self.0.id
    }

    /// Monotonic milliseconds since TCP connected, on the transport timeline's clock.
    pub fn elapsed_ms(&self) -> u64 {
        self.0.state.lock().unwrap().elapsed_ms()
    }

    pub fn disconnect_summary(&self) -> Option<DisconnectSummary> {
        self.0.summary.get().copied()
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> Option<&TransportSnapshot> {
        self.0.test_snapshot.get()
    }
}

pub(super) struct TransportTimeline {
    id: TransportId,
    disconnect_reason: OnceLock<String>,
    summary: OnceLock<DisconnectSummary>,
    state: Mutex<TimelineState>,
    #[cfg(test)]
    test_snapshot: OnceLock<TransportSnapshot>,
}

impl fmt::Debug for TransportTimeline {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TransportTimeline")
            .field("id", &self.id)
            .field("summary", &self.summary.get())
            .finish_non_exhaustive()
    }
}

struct TimelineState {
    tcp: Option<(Arc<TcpObservation>, KeepaliveConfig)>,
    peer: Option<PeerIdentification>,
    algorithms: Option<NegotiatedAlgorithms>,
    counts: ChannelCounts,
    events: VecDeque<TimelineEntry>,
    handler_disconnect: Option<HandlerDisconnect>,
}

#[derive(Clone, Copy)]
enum HandlerDisconnect {
    Remote(u32),
    Error(DisconnectError),
}

impl TransportTimeline {
    pub(super) fn new(id: TransportId) -> Self {
        Self {
            id,
            disconnect_reason: OnceLock::new(),
            summary: OnceLock::new(),
            state: Mutex::new(TimelineState {
                tcp: None,
                peer: None,
                algorithms: None,
                counts: ChannelCounts::default(),
                events: VecDeque::with_capacity(TRANSPORT_TIMELINE_CAPACITY),
                handler_disconnect: None,
            }),
            #[cfg(test)]
            test_snapshot: OnceLock::new(),
        }
    }

    pub(super) fn tcp_connected(
        &self,
        observation: Arc<TcpObservation>,
        keepalive: KeepaliveConfig,
    ) {
        self.state.lock().unwrap().tcp = Some((observation, keepalive));
    }

    pub(super) fn host_key(&self, algorithm: Option<AlgorithmName>, certificate: bool) {
        self.state.lock().unwrap().push(TimelineEvent::HostKey {
            algorithm,
            certificate,
        });
    }

    pub(super) fn kex_done(&self, peer: PeerIdentification, algorithms: NegotiatedAlgorithms) {
        let mut state = self.state.lock().unwrap();
        let rekey = state.algorithms.is_some();
        state.peer = Some(peer);
        state.algorithms = Some(algorithms);
        state.push(TimelineEvent::KexDone {
            peer,
            algorithms,
            rekey,
        });
    }

    pub(super) fn channel(
        &self,
        kind: Option<ChannelKind>,
        id: Option<ChannelId>,
        event: ChannelEvent,
    ) {
        let mut state = self.state.lock().unwrap();
        let channel_id = id.map(u32::from);
        let kind = match channel_id {
            Some(channel_id) if event == ChannelEvent::OpenConfirmed => {
                // The handler observes the wire confirmation and the actor knows its kind.
                // Either can reach this method first.
                if state.enrich_confirmation(channel_id, kind) {
                    return;
                }
                kind
            }
            Some(channel_id) if kind.is_none() => state.events.iter().rev().find_map(|entry| {
                if let TimelineEvent::Channel {
                    channel_id: Some(previous_id),
                    kind,
                    ..
                } = entry.event
                    && previous_id == channel_id
                {
                    kind
                } else {
                    None
                }
            }),
            _ => kind,
        };
        state.push(TimelineEvent::Channel {
            kind,
            channel_id,
            event,
        });
    }

    pub(super) fn exec_finished(&self, id: ChannelId, summary: ExecSummary) {
        let channel_id = u32::from(id);
        let transport_elapsed_ms = self.state.lock().unwrap().push(TimelineEvent::Channel {
            kind: Some(ChannelKind::Exec),
            channel_id: Some(channel_id),
            event: ChannelEvent::ExecFinished(summary),
        });
        // A long-lived transport can outlive the bounded disconnect timeline.
        rssh_config::diagnostics::record(DiagnosticEvent::ExecFinished {
            transport_id: self.id.get(),
            transport_elapsed_ms,
            channel_id,
            summary,
        });
    }

    pub(super) fn channel_rejected(&self, id: ChannelId, failure: &ChannelOpenFailure) {
        let reason = match failure {
            ChannelOpenFailure::AdministrativelyProhibited => {
                OpenFailureClass::AdministrativelyProhibited
            }
            ChannelOpenFailure::ConnectFailed => OpenFailureClass::ConnectFailed,
            ChannelOpenFailure::UnknownChannelType => OpenFailureClass::UnknownChannelType,
            ChannelOpenFailure::ResourceShortage => OpenFailureClass::ResourceShortage,
            ChannelOpenFailure::Other { .. } => OpenFailureClass::Other,
        };
        self.channel(
            None,
            Some(id),
            ChannelEvent::OpenRejected {
                reason_code: failure.code(),
                reason,
            },
        );
    }

    pub(super) fn shared_sftp(&self, instance_id: u64, event: SharedSftpEvent) {
        self.state
            .lock()
            .unwrap()
            .push(TimelineEvent::SharedSftp { instance_id, event });
    }

    pub(super) fn counts(&self, counts: ChannelCounts) {
        let mut state = self.state.lock().unwrap();
        if state.counts != counts {
            state.counts = counts;
            state.push(TimelineEvent::Counts { counts });
        }
    }

    pub(super) fn disconnect_reason(&self) -> Option<&str> {
        self.disconnect_reason.get().map(String::as_str)
    }

    pub(super) fn remote_disconnect(&self, code: u32, display_reason: String) {
        self.handler_disconnected(HandlerDisconnect::Remote(code), display_reason);
    }

    pub(super) fn handler_error(&self, error: &anyhow::Error, display_reason: String) {
        self.handler_disconnected(
            HandlerDisconnect::Error(error_category(error)),
            display_reason,
        );
    }

    fn handler_disconnected(&self, reason: HandlerDisconnect, display_reason: String) {
        self.state.lock().unwrap().handler_disconnect = Some(reason);
        let _ = self.disconnect_reason.set(display_reason);
    }

    pub(super) fn finish(&self, error: Option<&anyhow::Error>, local_idle: bool) {
        let source = if local_idle {
            DisconnectSource::LocalIdle
        } else {
            DisconnectSource::Join
        };
        self.publish(error, source);
    }

    pub(super) fn finish_setup(&self, error: Option<&anyhow::Error>) {
        self.publish(error, DisconnectSource::Setup);
    }

    fn publish(&self, error: Option<&anyhow::Error>, fallback: DisconnectSource) {
        let state = self.state.lock().unwrap();
        if self.summary.get().is_some() {
            return;
        }
        let Some((tcp, keepalive)) = &state.tcp else {
            return;
        };
        let duration = tcp.elapsed_ms();
        let tcp = tcp.snapshot();
        let (source, mut error, remote_reason_code) = match state.handler_disconnect {
            Some(HandlerDisconnect::Remote(code)) => (DisconnectSource::Handler, None, Some(code)),
            Some(HandlerDisconnect::Error(error)) => (DisconnectSource::Handler, Some(error), None),
            None => (fallback, error.map(error_category), None),
        };
        let classification = if remote_reason_code.is_some() {
            DisconnectClass::ReceivedDisconnect
        } else if error == Some(DisconnectError::KeepaliveTimeout) {
            DisconnectClass::KeepaliveTimeout
        } else if tcp.first_eof_ms.is_some() || error == Some(DisconnectError::UnexpectedEof) {
            DisconnectClass::TcpEof
        } else if tcp.last_rx_error.is_some()
            || tcp.last_tx_error.is_some()
            || error == Some(DisconnectError::Io)
        {
            DisconnectClass::TcpError
        } else if fallback == DisconnectSource::LocalIdle {
            error = error.filter(|error| *error != DisconnectError::Disconnected);
            DisconnectClass::LocalIdle
        } else if source == DisconnectSource::Handler {
            DisconnectClass::SshError
        } else {
            DisconnectClass::JoinFallback
        };
        let summary = DisconnectSummary {
            classification,
            source,
            error,
            remote_reason_code,
            connected_duration_ms: duration,
            since_last_tcp_rx_ms: tcp.last_rx_ms.map(|at| duration.saturating_sub(at)),
            since_last_tcp_tx_ms: tcp.last_tx_ms.map(|at| duration.saturating_sub(at)),
            saw_tcp_eof: tcp.first_eof_ms.is_some(),
            tcp_eof_delta_ms: tcp.first_eof_ms.map(|at| duration.saturating_sub(at)),
        };
        let snapshot = TransportSnapshot::new(
            self.id.get(),
            summary,
            state.peer,
            state.algorithms,
            tcp,
            *keepalive,
            state.counts,
            state.events.iter().copied().collect(),
        );
        #[cfg(test)]
        let _ = self.test_snapshot.set(snapshot);
        let _ = self.summary.set(summary);
        drop(state);
        #[cfg(not(test))]
        rssh_config::diagnostics::record(
            rssh_config::diagnostics::DiagnosticEvent::TransportDisconnect(snapshot),
        );
    }
}

impl TimelineState {
    fn elapsed_ms(&self) -> u64 {
        self.tcp.as_ref().map_or(0, |(tcp, _)| tcp.elapsed_ms())
    }

    fn enrich_confirmation(&mut self, id: u32, kind: Option<ChannelKind>) -> bool {
        for entry in self.events.iter_mut().rev() {
            if let TimelineEvent::Channel {
                channel_id: Some(previous_id),
                kind: previous_kind,
                event,
            } = &mut entry.event
                && *previous_id == id
            {
                if previous_kind.is_none() {
                    *previous_kind = kind;
                }
                if *event == ChannelEvent::OpenConfirmed {
                    return true;
                }
            }
        }
        false
    }

    fn push(&mut self, event: TimelineEvent) -> u64 {
        if self.events.len() == TRANSPORT_TIMELINE_CAPACITY {
            self.events.pop_front();
        }
        let at_ms = self.elapsed_ms();
        self.events.push_back(TimelineEntry { at_ms, event });
        at_ms
    }
}

fn error_category(error: &anyhow::Error) -> DisconnectError {
    use DisconnectError::*;
    let ssh = error.downcast_ref::<russh::Error>();
    match ssh {
        Some(russh::Error::KeepaliveTimeout) => KeepaliveTimeout,
        Some(russh::Error::InactivityTimeout) => InactivityTimeout,
        Some(russh::Error::ConnectionTimeout | russh::Error::Elapsed(_)) => ConnectionTimeout,
        Some(russh::Error::Disconnect | russh::Error::HUP) => Disconnected,
        Some(russh::Error::Join(_)) => Join,
        Some(russh::Error::SendError) => Send,
        Some(russh::Error::IO(io_error)) => io_category(io_error),
        Some(_) => Protocol,
        None => error.downcast_ref::<io::Error>().map_or(Other, io_category),
    }
}

fn io_category(error: &io::Error) -> DisconnectError {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        DisconnectError::UnexpectedEof
    } else {
        DisconnectError::Io
    }
}

#[cfg(test)]
mod tests {
    use rssh_config::diagnostics::TcpKeepalive;

    use super::*;

    fn timeline() -> Arc<TransportTimeline> {
        let timeline = Arc::new(TransportTimeline::new(TransportId::next()));
        timeline.tcp_connected(
            Arc::new(TcpObservation::new()),
            KeepaliveConfig {
                ssh_interval_secs: 0,
                ssh_max_misses: 3,
                tcp: TcpKeepalive::Disabled,
            },
        );
        timeline
    }

    #[test]
    fn elapsed_ms_shares_the_timeline_clock_and_survives_disconnect() {
        let timeline = timeline();
        let diagnostics = TransportDiagnostics::new(timeline.clone());
        std::thread::sleep(std::time::Duration::from_millis(2));
        let before = diagnostics.elapsed_ms();
        assert!(before > 0);
        timeline.shared_sftp(1, SharedSftpEvent::Reused);
        let after = diagnostics.elapsed_ms();
        timeline.finish(None, false);

        let snapshot = diagnostics.snapshot().unwrap();
        assert!((before..=after).contains(&snapshot.timeline()[0].at_ms));
        assert!(snapshot.summary.connected_duration_ms >= after);
        assert!(diagnostics.elapsed_ms() >= snapshot.summary.connected_duration_ms);
    }

    #[test]
    fn disconnect_prefers_handler_result_and_publishes_one_bounded_timeline() {
        let timeline = timeline();
        let diagnostics = TransportDiagnostics::new(timeline.clone());
        for instance_id in 0..200 {
            timeline.shared_sftp(instance_id, SharedSftpEvent::Reused);
        }
        timeline.remote_disconnect(11, "private peer text".into());
        let fallback = anyhow::Error::new(russh::Error::KeepaliveTimeout);
        timeline.finish(Some(&fallback), false);
        let published = diagnostics.snapshot().unwrap();
        assert_eq!(
            published.summary.classification,
            DisconnectClass::ReceivedDisconnect
        );
        assert_eq!(published.summary.source, DisconnectSource::Handler);
        assert_eq!(published.summary.remote_reason_code, Some(11));
        assert_eq!(published.timeline().len(), TRANSPORT_TIMELINE_CAPACITY);
        assert!(matches!(
            published.timeline()[0].event,
            TimelineEvent::SharedSftp {
                instance_id: 72,
                ..
            }
        ));
        assert!(!format!("{diagnostics:?}").contains("private peer text"));

        timeline.finish(Some(&fallback), true);
        assert!(std::ptr::eq(published, diagnostics.snapshot().unwrap()));
    }

    #[test]
    fn join_classifies_typed_keepalive_and_io_errors_without_handler_callback() {
        for (error, classification) in [
            (
                anyhow::Error::new(russh::Error::KeepaliveTimeout),
                DisconnectClass::KeepaliveTimeout,
            ),
            (
                anyhow::Error::new(russh::Error::IO(io::ErrorKind::ConnectionReset.into())),
                DisconnectClass::TcpError,
            ),
            (
                anyhow::anyhow!("unknown error"),
                DisconnectClass::JoinFallback,
            ),
        ] {
            let timeline = timeline();
            let diagnostics = TransportDiagnostics::new(timeline.clone());
            timeline.finish(Some(&error), false);
            let summary = diagnostics.disconnect_summary().unwrap();
            assert_eq!(summary.source, DisconnectSource::Join);
            assert_eq!(summary.classification, classification);
            assert!(!summary.saw_tcp_eof);
        }
    }
}

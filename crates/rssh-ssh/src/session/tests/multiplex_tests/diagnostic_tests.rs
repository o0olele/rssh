use rssh_config::diagnostics::{
    ChannelEvent, ChannelKind, ExecOutcome, ExecSummary, OpenFailureClass, SshProtocolVersion,
    TimelineEvent,
};
use russh::Disconnect;

use super::*;

fn assert_observed_connection(snapshot: &rssh_config::diagnostics::TransportSnapshot) {
    assert!(snapshot.tcp.connected_at_utc_ms > 0);
    assert!(snapshot.tcp.rx_bytes > 0);
    assert!(snapshot.tcp.tx_bytes > 0);
    assert!(snapshot.tcp.rx_operations > 0);
    assert!(snapshot.tcp.tx_operations > 0);
    assert!(snapshot.summary.since_last_tcp_rx_ms.is_some());
    assert!(snapshot.summary.since_last_tcp_tx_ms.is_some());
    assert_eq!(snapshot.peer.unwrap().protocol, SshProtocolVersion::V2);
    let algorithms = snapshot.algorithms.unwrap();
    assert!(algorithms.kex.is_some());
    assert!(algorithms.host_key.is_some());
    assert!(algorithms.cipher.is_some());
    assert!(snapshot.timeline().iter().any(|entry| matches!(
        entry.event,
        TimelineEvent::HostKey {
            algorithm: Some(_),
            certificate: false
        }
    )));
    assert!(snapshot.timeline().iter().any(|entry| matches!(
        entry.event,
        TimelineEvent::Channel {
            kind: Some(ChannelKind::Pty),
            channel_id: Some(_),
            event: ChannelEvent::OpenConfirmed,
        }
    )));
}

#[tokio::test]
async fn exec_diagnostics_distinguish_gateway_exit_from_request_rejection_without_peer_text() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::Accept).await;
    let (shell, transport, _, socket) = server.connect().await;
    let diagnostics = transport.diagnostics();
    let result = timeout(
        TEST_TIMEOUT,
        transport.exec_command("echo private-command", ExecOptions::default()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.exit_status, Some(105));
    assert_eq!(result.output.stdout.len(), 63);
    assert!(result.output.stderr.is_empty());
    let rejected = transport.open_exec("reject", ExecOptions::default()).await;
    assert!(matches!(rejected, Err(SshError::ExecRejected)));
    socket.shutdown(Shutdown::Write).unwrap();
    expect_disconnected(&shell).await;

    let snapshot = diagnostics.snapshot().unwrap();
    let events: Vec<_> = snapshot
        .timeline()
        .iter()
        .filter_map(|entry| match entry.event {
            TimelineEvent::Channel {
                kind: Some(ChannelKind::Exec),
                event,
                ..
            } => Some(event),
            _ => None,
        })
        .collect();
    assert!(events.contains(&ChannelEvent::ExecRequestAccepted));
    assert!(events.contains(&ChannelEvent::ExecFinished(ExecSummary {
        exit_status: Some(105),
        exit_signal: None,
        termination: ExecOutcome::Exited,
        stdout_bytes: 63,
        stderr_bytes: 0,
        stdout_truncated: false,
        stderr_truncated: false,
    })));
    assert!(events.contains(&ChannelEvent::ExecRequestRejected));
    assert!(events.iter().any(|event| matches!(
        event,
        ChannelEvent::ExecFinished(ExecSummary {
            termination: ExecOutcome::RequestRejected,
            exit_status: None,
            ..
        })
    )));
    let log = serde_json::to_string(snapshot).unwrap();
    assert!(!log.contains("private-command"));
    assert!(!log.contains("exec request failed"));
    assert!(!log.contains("username/server/account"));
}

#[tokio::test]
async fn explicit_ssh_disconnect_records_typed_protocol_reason() {
    let (send_handle, handles) = async_channel::unbounded();
    let server = Loopback::start_with_sftp(
        TestAuth::Direct,
        AdditionalChannels::Accept,
        Some(remote_tools::SftpBehavior::EnabledWithControl(send_handle)),
    )
    .await;
    let (shell, transport, _, _socket) = server.connect().await;
    let fs = transport.open_sftp().await.unwrap();
    let handle = timeout(TEST_TIMEOUT, handles.recv())
        .await
        .unwrap()
        .unwrap();
    let private_text = "operator-only text and credentials";
    handle
        .disconnect(Disconnect::ByApplication, private_text.into(), "en".into())
        .await
        .unwrap();
    expect_disconnected(&shell).await;

    let diagnostics = transport.diagnostics();
    let snapshot = diagnostics.snapshot().unwrap();
    assert_eq!(diagnostics.id(), transport.id());
    assert_eq!(snapshot.transport_id, transport.id().get());
    assert_eq!(
        snapshot.summary.classification,
        DisconnectClass::ReceivedDisconnect
    );
    assert_eq!(snapshot.summary.source, DisconnectSource::Handler);
    assert_eq!(snapshot.summary.remote_reason_code, Some(11));
    assert!(!snapshot.summary.saw_tcp_eof);
    assert_eq!(snapshot.summary.tcp_eof_delta_ms, None);
    assert_eq!(snapshot.channels.active_pty, 1);
    assert_eq!(snapshot.channels.active_sftp, 1);
    assert!(!snapshot.summary.to_string().contains(private_text));
    assert_observed_connection(snapshot);
    drop(fs);
}

#[tokio::test]
async fn bare_tcp_fin_records_eof_without_a_protocol_disconnect_reason() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::LimitToOne).await;
    let (shell, transport, _, socket) = server.connect().await;
    let denied = transport
        .open_exec("rejected locally by the server", ExecOptions::default())
        .await;
    assert!(matches!(
        denied,
        Err(SshError::OpenRejected(
            ChannelOpenFailure::AdministrativelyProhibited
        ))
    ));
    socket.shutdown(Shutdown::Write).unwrap();
    expect_disconnected(&shell).await;

    let diagnostics = transport.diagnostics();
    let snapshot = diagnostics.snapshot().unwrap();
    assert_eq!(snapshot.summary.classification, DisconnectClass::TcpEof);
    assert_eq!(snapshot.summary.remote_reason_code, None);
    assert!(snapshot.summary.saw_tcp_eof);
    assert!(snapshot.summary.tcp_eof_delta_ms.is_some());
    assert!(snapshot.tcp.first_eof_ms.is_some());
    assert_eq!(snapshot.channels.active_pty, 1);
    assert!(snapshot.timeline().iter().any(|entry| matches!(
        entry.event,
        TimelineEvent::Channel {
            channel_id: Some(_),
            event: ChannelEvent::OpenRejected {
                reason_code: 1,
                reason: OpenFailureClass::AdministrativelyProhibited,
            },
            ..
        }
    )));
    assert_observed_connection(snapshot);
}

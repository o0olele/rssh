use std::future::{Future, poll_fn};

use rssh_config::diagnostics::{
    DisconnectClass, SharedSftpEvent, SharedSftpEviction, TimelineEvent, TransportSnapshot,
};
use russh::Disconnect;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::{Status, StatusCode};

use super::remote_tools::{FinalSftpFrame, NOTES, SftpBehavior};
use super::remote_tools_tests::{
    close_shell, closed_with_eof, exec_requested, loopback, sftp_requested,
};
use super::*;

fn background_limit(max_background_channels: usize) -> TransportOptions {
    TransportOptions {
        max_background_channels,
        ..TransportOptions::default()
    }
}

async fn open_shared_sftp(server: &Loopback, transport: &SshTransport) -> ChannelId {
    let stat = timeout(TEST_TIMEOUT, transport.sftp_stat("/existing"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stat.kind, RemoteFileKind::Dir);
    sftp_requested(server).await
}

async fn stalled_sftp_request(server: &Loopback) -> oneshot::Sender<()> {
    let ServerEvent::SftpRequestWaiting(release) = server.next().await else {
        panic!("expected a held SFTP request");
    };
    release
}

async fn stall_shared_sftp(
    server: &Loopback,
    transport: &SshTransport,
) -> (
    tokio::task::JoinHandle<Result<RemoteFileStat, SshError>>,
    oneshot::Sender<()>,
) {
    let transport = transport.clone();
    let stat = tokio::spawn(async move { transport.sftp_stat("/stall").await });
    (stat, stalled_sftp_request(server).await)
}

async fn complete_stalled_sftp(
    stat: tokio::task::JoinHandle<Result<RemoteFileStat, SshError>>,
    release: oneshot::Sender<()>,
) {
    release.send(()).unwrap();
    let result = timeout(TEST_TIMEOUT, stat).await.unwrap().unwrap();
    assert!(matches!(
        result,
        Err(SshError::Sftp(SftpError::Status(Status {
            status_code: StatusCode::NoSuchFile,
            ..
        })))
    ));
}

async fn poll_pending<F: Future + ?Sized>(mut future: Pin<&mut F>) {
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

async fn controlled_loopback() -> (Loopback, Receiver<server::Handle>) {
    let (send_handle, handles) = async_channel::unbounded();
    let server = loopback(SftpBehavior::EnabledWithControl(send_handle)).await;
    (server, handles)
}

async fn disconnect_snapshot(diagnostics: &TransportDiagnostics) -> &TransportSnapshot {
    timeout(TEST_TIMEOUT, async {
        loop {
            if let Some(snapshot) = diagnostics.snapshot() {
                break snapshot;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn shared_sftp_reuses_one_channel_for_read_write_list_and_stat() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let channel = open_shared_sftp(&server, &transport).await;
    let path = "/existing/shared.txt";

    for content in ["first\n你好", "second", "third"] {
        let written = transport
            .sftp_write_text_file(path, content, false)
            .await
            .unwrap();
        assert_eq!(written.bytes_written, content.len());
        let read = transport
            .sftp_read_text_file(path, None, None, 64)
            .await
            .unwrap();
        assert_eq!(read.text, content);
        let listing = transport.sftp_list_dir("/existing", 10).await.unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].name, "shared.txt");
        let stat = transport.sftp_stat(path).await.unwrap();
        assert_eq!(stat.kind, RemoteFileKind::File);
        assert_eq!(stat.size, Some(content.len() as u64));
    }
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));

    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, channel).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn shared_sftp_business_errors_keep_the_cached_channel() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let channel = open_shared_sftp(&server, &transport).await;
    let missing = transport.sftp_stat("/missing").await;
    assert!(matches!(
        missing,
        Err(SshError::Sftp(SftpError::Status(Status {
            status_code: StatusCode::NoSuchFile,
            ..
        })))
    ));
    let invalid_text = transport
        .sftp_read_text_file("/invalid.txt", None, None, 64)
        .await;
    assert!(matches!(invalid_text, Err(SshError::InvalidText(_))));
    let invalid_path = transport.sftp_stat("").await;
    assert!(matches!(invalid_path, Err(SshError::InvalidInput(_))));

    let read = transport
        .sftp_read_text_file("/notes.txt", None, None, 64)
        .await
        .unwrap();
    assert_eq!(read.text, NOTES);
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));

    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, channel).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn shared_sftp_failed_handle_close_evicts_even_after_a_business_error() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(background_limit(1)).await;
    let mut channel = open_shared_sftp(&server, &transport).await;

    for path in ["/close-denied.txt", "/read-and-close-denied.txt"] {
        let failed = transport.sftp_read_text_file(path, None, None, 64).await;
        assert!(matches!(
            failed,
            Err(SshError::Sftp(SftpError::Status(Status {
                status_code: StatusCode::PermissionDenied | StatusCode::NoSuchFile,
                ..
            })))
        ));

        let next = timeout(TEST_TIMEOUT, transport.sftp_stat("/existing"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.kind, RemoteFileKind::Dir);
        closed_with_eof(&server, channel).await;
        let rebuilt = sftp_requested(&server).await;
        assert_ne!(rebuilt, channel);
        assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));
        channel = rebuilt;
    }

    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, channel).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn shared_sftp_operation_timeout_evicts_the_channel() {
    let server = loopback(SftpBehavior::Enabled).await;
    let options = TransportOptions {
        sftp_operation_timeout: Duration::from_secs(1),
        ..background_limit(1)
    };
    let (shell, transport, shell_id, _socket) = server.connect_with_options(options).await;
    let channel = open_shared_sftp(&server, &transport).await;
    let (expired, release) = tokio::join!(
        timeout(TEST_TIMEOUT, transport.sftp_stat("/stall")),
        stalled_sftp_request(&server),
    );
    assert!(matches!(expired.unwrap(), Err(SshError::Timeout { .. })));
    closed_with_eof(&server, channel).await;
    drop(release);

    let rebuilt = open_shared_sftp(&server, &transport).await;
    assert_ne!(rebuilt, channel);
    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, rebuilt).await;
    server.graceful_disconnect().await;
    let diagnostics = transport.diagnostics();
    assert!(
        disconnect_snapshot(&diagnostics)
            .await
            .timeline()
            .iter()
            .any(|entry| matches!(
                entry.event,
                TimelineEvent::SharedSftp {
                    event: SharedSftpEvent::Evicted(SharedSftpEviction::Timeout),
                    ..
                }
            ))
    );
}

#[tokio::test]
async fn canceling_an_active_shared_sftp_operation_evicts_the_channel() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(background_limit(1)).await;
    let channel = open_shared_sftp(&server, &transport).await;
    let stat = tokio::spawn({
        let transport = transport.clone();
        async move { transport.sftp_stat("/stall").await }
    });
    let release = stalled_sftp_request(&server).await;
    stat.abort();
    assert!(stat.await.unwrap_err().is_cancelled());
    let next = timeout(TEST_TIMEOUT, transport.sftp_stat("/existing"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.kind, RemoteFileKind::Dir);
    closed_with_eof(&server, channel).await;
    drop(release);
    let rebuilt = sftp_requested(&server).await;
    assert_ne!(rebuilt, channel);

    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, rebuilt).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn remote_sftp_channel_close_ends_the_operation_and_allows_rebuild() {
    let (server, handles) = controlled_loopback().await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let channel = open_shared_sftp(&server, &transport).await;
    let remote = timeout(TEST_TIMEOUT, handles.recv())
        .await
        .unwrap()
        .unwrap();
    let stat = tokio::spawn({
        let transport = transport.clone();
        async move { transport.sftp_stat("/stall").await }
    });
    let release = stalled_sftp_request(&server).await;
    remote.close(channel).await.unwrap();

    let error = timeout(TEST_TIMEOUT, stat).await.unwrap().unwrap();
    assert!(
        matches!(error, Err(SshError::ChannelClosed { .. })),
        "{error:?}"
    );
    drop(release);
    let rebuilt = open_shared_sftp(&server, &transport).await;
    assert_ne!(rebuilt, channel);

    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, rebuilt).await;
    server.graceful_disconnect().await;
}

async fn final_sftp_frame(frame: FinalSftpFrame) {
    let server = loopback(SftpBehavior::FinalFrame(frame)).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(background_limit(1)).await;
    let channel = open_shared_sftp(&server, &transport).await;
    let result = timeout(TEST_TIMEOUT, transport.sftp_stat("/final"))
        .await
        .unwrap();
    if matches!(frame, FinalSftpFrame::Truncated) {
        assert!(
            matches!(result, Err(SshError::ChannelClosed { .. })),
            "{result:?}"
        );
    } else {
        assert_eq!(result.unwrap().kind, RemoteFileKind::Dir);
    }
    closed_with_eof(&server, channel).await;

    let rebuilt = open_shared_sftp(&server, &transport).await;
    assert_ne!(rebuilt, channel);
    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, rebuilt).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn sftp_complete_final_frame_is_delivered_before_peer_eof() {
    final_sftp_frame(FinalSftpFrame::Complete).await;
}

#[tokio::test]
async fn sftp_fragmented_final_frame_is_delivered_before_peer_eof() {
    final_sftp_frame(FinalSftpFrame::Fragmented).await;
}

#[tokio::test]
async fn sftp_truncated_final_frame_reports_channel_closed_and_rebuilds() {
    final_sftp_frame(FinalSftpFrame::Truncated).await;
}

#[tokio::test]
async fn background_limit_queues_tools_and_leaves_clone_pty_responsive() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(background_limit(2)).await;
    let exec = transport
        .open_exec("hang", ExecOptions::default())
        .await
        .unwrap();
    let exec_id = exec_requested(&server, "hang").await;
    let fs = transport.open_sftp().await.unwrap();
    let fs_id = sftp_requested(&server).await;

    let mut canceled = Box::pin(transport.open_sftp());
    poll_pending(canceled.as_mut()).await;
    drop(canceled);
    let mut expiring = Box::pin(transport.open_exec(
        "hold-confirmation",
        ExecOptions {
            timeout: Duration::from_millis(300),
            ..ExecOptions::default()
        },
    ));
    poll_pending(expiring.as_mut()).await;
    let mut queued = Box::pin(transport.exec_command("limits", ExecOptions::default()));
    poll_pending(queued.as_mut()).await;

    let (clone, clone_id) = server.clone_connected(&transport).await;
    echo(
        &clone,
        "PTY still responsive at the tool channel limit",
        "96x36",
    )
    .await;
    let expired = timeout(TEST_TIMEOUT, expiring).await.unwrap();
    assert!(
        matches!(expired, Err(SshError::Timeout { .. })),
        "{expired:?}"
    );
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));

    drop(fs);
    let result = timeout(TEST_TIMEOUT, queued).await.unwrap().unwrap();
    assert_eq!(result.exit_status, Some(42));
    closed_with_eof(&server, fs_id).await;
    let queued_id = exec_requested(&server, "limits").await;
    server.channel_closed(queued_id).await;
    drop(exec);
    closed_with_eof(&server, exec_id).await;
    close_shell(&server, &clone, clone_id).await;
    close_shell(&server, &shell, shell_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn late_confirmation_holds_the_background_slot_until_close() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::DeferAfter(1)).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(background_limit(1)).await;
    let canceled = tokio::spawn({
        let transport = transport.clone();
        async move { transport.open_exec("hang", ExecOptions::default()).await }
    });
    let (late_id, confirm) = server.open_requested().await;
    canceled.abort();
    assert!(canceled.await.unwrap_err().is_cancelled());

    let next = tokio::spawn({
        let transport = transport.clone();
        async move {
            transport
                .exec_command("limits", ExecOptions::default())
                .await
        }
    });
    assert!(
        timeout(Duration::from_millis(150), server.events.recv())
            .await
            .is_err()
    );
    confirm.unwrap().send(()).unwrap();
    server.channel_closed(late_id).await;
    let (next_id, confirm) = server.open_requested().await;
    confirm.unwrap().send(()).unwrap();
    let event = server.next().await;
    assert!(
        matches!(event, ServerEvent::ExecRequested(id, cmd) if id == next_id && cmd.as_slice() == b"limits")
    );
    assert_eq!(
        timeout(TEST_TIMEOUT, next)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .exit_status,
        Some(42)
    );
    server.channel_closed(next_id).await;
    close_shell(&server, &shell, shell_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn idle_shared_sftp_releases_the_only_background_slot_for_exec() {
    let server = loopback(SftpBehavior::Enabled).await;
    let options = TransportOptions {
        sftp_idle_timeout: TEST_TIMEOUT * 2,
        ..background_limit(1)
    };
    let (shell, transport, shell_id, _socket) = server.connect_with_options(options).await;
    let channel = open_shared_sftp(&server, &transport).await;

    let result = timeout(
        TEST_TIMEOUT,
        transport.exec_command("limits", ExecOptions::default()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.exit_status, Some(42));
    closed_with_eof(&server, channel).await;
    let exec_id = exec_requested(&server, "limits").await;
    server.channel_closed(exec_id).await;
    let rebuilt = open_shared_sftp(&server, &transport).await;
    assert_ne!(rebuilt, channel);

    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, rebuilt).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn queued_exec_acquires_the_slot_after_active_shared_sftp_becomes_idle() {
    let server = loopback(SftpBehavior::Enabled).await;
    let options = TransportOptions {
        sftp_idle_timeout: TEST_TIMEOUT * 2,
        ..background_limit(1)
    };
    let (shell, transport, shell_id, _socket) = server.connect_with_options(options).await;
    let channel = open_shared_sftp(&server, &transport).await;
    let (stat, release) = stall_shared_sftp(&server, &transport).await;
    let mut exec = Box::pin(transport.exec_command("limits", ExecOptions::default()));
    poll_pending(exec.as_mut()).await;
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));

    complete_stalled_sftp(stat, release).await;
    let result = timeout(TEST_TIMEOUT, exec).await.unwrap().unwrap();
    assert_eq!(result.exit_status, Some(42));
    closed_with_eof(&server, channel).await;
    let exec_id = exec_requested(&server, "limits").await;
    server.channel_closed(exec_id).await;
    close_shell(&server, &shell, shell_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn idle_shared_sftp_releases_the_only_background_slot_for_independent_sftp() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(background_limit(1)).await;
    let cached = open_shared_sftp(&server, &transport).await;
    let independent = timeout(TEST_TIMEOUT, transport.open_sftp())
        .await
        .unwrap()
        .unwrap();
    closed_with_eof(&server, cached).await;
    let channel = sftp_requested(&server).await;
    assert_ne!(cached, channel);
    drop(independent);
    closed_with_eof(&server, channel).await;
    close_shell(&server, &shell, shell_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn shared_sftp_idle_timeout_reclaims_channel_while_pty_stays_open() {
    let server = loopback(SftpBehavior::Enabled).await;
    let options = TransportOptions {
        sftp_idle_timeout: Duration::from_millis(250),
        ..TransportOptions::default()
    };
    let (shell, transport, shell_id, _socket) = server.connect_with_options(options).await;
    let diagnostics = transport.diagnostics();
    let channel = open_shared_sftp(&server, &transport).await;
    closed_with_eof(&server, channel).await;
    assert!(diagnostics.disconnect_summary().is_none());
    echo(&shell, "PTY remains after SFTP expiry", "80x24").await;
    let rebuilt = open_shared_sftp(&server, &transport).await;
    assert_ne!(rebuilt, channel);

    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, rebuilt).await;
    server.graceful_disconnect().await;
    let snapshot = disconnect_snapshot(&diagnostics).await;
    assert_eq!(snapshot.summary.classification, DisconnectClass::LocalIdle);
    assert!(!snapshot.summary.saw_tcp_eof);
    assert!(snapshot.timeline().iter().any(|entry| matches!(
        entry.event,
        TimelineEvent::SharedSftp {
            event: SharedSftpEvent::Evicted(SharedSftpEviction::Idle60s),
            ..
        }
    )));
}

#[tokio::test]
async fn last_pty_close_reclaims_idle_shared_sftp_and_disconnects_transport() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let channel = open_shared_sftp(&server, &transport).await;
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));

    close_shell(&server, &shell, shell_id).await;
    closed_with_eof(&server, channel).await;
    server.graceful_disconnect().await;
    wait_channel_count(&transport, 0).await;
}

#[tokio::test]
async fn last_pty_close_waits_for_the_active_shared_sftp_operation() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let channel = open_shared_sftp(&server, &transport).await;
    let (stat, release) = stall_shared_sftp(&server, &transport).await;

    close_shell(&server, &shell, shell_id).await;
    wait_channel_count(&transport, 0).await;
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));
    complete_stalled_sftp(stat, release).await;
    closed_with_eof(&server, channel).await;
    server.graceful_disconnect().await;
}

async fn last_pty_with_queued_shared_sftp(cancel_queued: bool) {
    let server = loopback(SftpBehavior::Enabled).await;
    let options = TransportOptions {
        max_background_channels: 1,
        sftp_idle_timeout: TEST_TIMEOUT * 2,
        ..TransportOptions::default()
    };
    let (shell, transport, shell_id, _socket) = server.connect_with_options(options).await;
    let channel = open_shared_sftp(&server, &transport).await;
    let (stat, release) = stall_shared_sftp(&server, &transport).await;
    let mut queued = Box::pin(transport.sftp_stat("/existing"));
    poll_pending(queued.as_mut()).await;

    close_shell(&server, &shell, shell_id).await;
    wait_channel_count(&transport, 0).await;
    complete_stalled_sftp(stat, release).await;
    // The queued future has registered its intent. Leave it unpolled after
    // the first operation releases the lock so the actor can check for idle.
    assert!(
        timeout(Duration::from_millis(100), transport.wait_closed())
            .await
            .is_err()
    );
    if cancel_queued {
        drop(queued);
    } else {
        let result = timeout(TEST_TIMEOUT, queued).await.unwrap().unwrap();
        assert_eq!(result.kind, RemoteFileKind::Dir);
    }
    closed_with_eof(&server, channel).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn last_pty_close_waits_for_the_queued_shared_sftp_operation() {
    last_pty_with_queued_shared_sftp(false).await;
}

#[tokio::test]
async fn canceling_the_queued_shared_sftp_operation_reclaims_the_last_transport() {
    last_pty_with_queued_shared_sftp(true).await;
}

#[tokio::test]
async fn admitted_background_request_survives_the_last_pty_and_active_channel() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(background_limit(1)).await;
    let running = transport
        .open_exec("hang", ExecOptions::default())
        .await
        .unwrap();
    let running_id = exec_requested(&server, "hang").await;
    let mut queued = Box::pin(transport.exec_command("limits", ExecOptions::default()));
    poll_pending(queued.as_mut()).await;

    close_shell(&server, &shell, shell_id).await;
    drop(running);
    closed_with_eof(&server, running_id).await;
    let result = timeout(TEST_TIMEOUT, queued).await.unwrap().unwrap();
    assert_eq!(result.exit_status, Some(42));
    let queued_id = exec_requested(&server, "limits").await;
    server.channel_closed(queued_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn server_disconnect_preserves_one_reason_for_shell_and_tool_callers() {
    let (server, handles) = controlled_loopback().await;
    let (shell, transport, _, _socket) = server.connect_with_options(background_limit(2)).await;
    let stat = tokio::spawn({
        let transport = transport.clone();
        async move { transport.sftp_stat("/stall").await }
    });
    sftp_requested(&server).await;
    let remote = timeout(TEST_TIMEOUT, handles.recv())
        .await
        .unwrap()
        .unwrap();
    let release = stalled_sftp_request(&server).await;
    let exec = transport
        .open_exec("hang", ExecOptions::default())
        .await
        .unwrap();
    exec_requested(&server, "hang").await;
    let mut queued_exec = Box::pin(transport.open_exec("limits", ExecOptions::default()));
    let mut queued_sftp = Box::pin(transport.open_sftp());
    poll_pending(queued_exec.as_mut()).await;
    poll_pending(queued_sftp.as_mut()).await;

    let message = "Loopback server is restarting for maintenance";
    remote
        .disconnect(Disconnect::ByApplication, message.into(), "en".into())
        .await
        .unwrap();
    expect_phase(&shell, ConnectionPhase::Disconnected).await;
    let SshEvent::Disconnected(reason) = next_event(&shell).await else {
        panic!("expected shell disconnect reason");
    };
    assert!(
        reason.contains("ByApplication") && reason.contains(message),
        "{reason}"
    );

    let closed =
        |error| assert!(matches!(error, SshError::TransportClosed(actual) if actual == reason));
    closed(
        timeout(TEST_TIMEOUT, exec.wait_for_exit())
            .await
            .unwrap()
            .unwrap_err(),
    );
    closed(
        timeout(TEST_TIMEOUT, stat)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err(),
    );
    closed(
        timeout(TEST_TIMEOUT, queued_exec)
            .await
            .unwrap()
            .unwrap_err(),
    );
    closed(
        timeout(TEST_TIMEOUT, queued_sftp)
            .await
            .unwrap()
            .unwrap_err(),
    );
    closed(
        transport
            .open_exec("limits", ExecOptions::default())
            .await
            .unwrap_err(),
    );
    closed(transport.sftp_stat("/existing").await.unwrap_err());
    drop(release);
    wait_channel_count(&transport, 0).await;
}

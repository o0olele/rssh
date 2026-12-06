use std::time::UNIX_EPOCH;

use crate::{ExecOptions, ExecTermination, RemoteFileKind, SshError};

use super::remote_tools::{MODIFIED_AT, NOTES, SftpBehavior};
use super::*;

pub(super) async fn loopback(sftp: SftpBehavior) -> Loopback {
    Loopback::start_with_sftp(TestAuth::Direct, AdditionalChannels::Accept, Some(sftp)).await
}

async fn tool_channel(server: &Loopback) -> ChannelId {
    let (channel, confirm) = server.open_requested().await;
    assert!(confirm.is_none());
    channel
}

pub(super) async fn exec_requested(server: &Loopback, command: &'static str) -> ChannelId {
    let channel = tool_channel(server).await;
    let event = server.next().await;
    assert!(
        matches!(event, ServerEvent::ExecRequested(id, ref actual)
            if id == channel && actual == command.as_bytes()),
        "{event:?}"
    );
    channel
}

pub(super) async fn sftp_requested(server: &Loopback) -> ChannelId {
    let channel = tool_channel(server).await;
    let event = server.next().await;
    assert!(
        matches!(event, ServerEvent::SubsystemRequested(id, ref name)
            if id == channel && name == "sftp"),
        "{event:?}"
    );
    channel
}

pub(super) async fn closed_with_eof(server: &Loopback, channel: ChannelId) {
    let event = server.next().await;
    assert!(
        matches!(event, ServerEvent::ChannelClosed { channel: id, received_eof: true }
            if id == channel),
        "{event:?}"
    );
}

pub(super) async fn close_shell(server: &Loopback, shell: &SshSessionHandle, channel: ChannelId) {
    send(shell, SshCommand::Disconnect).await;
    expect_disconnected(shell).await;
    server.channel_closed(channel).await;
}

#[tokio::test]
async fn exec_and_sftp_reuse_the_pty_connection_and_keep_its_pane_count() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) = server.connect().await;

    let running = timeout(
        TEST_TIMEOUT,
        transport.open_exec("hang", ExecOptions::default()),
    )
    .await
    .unwrap()
    .unwrap();
    let running_id = exec_requested(&server, "hang").await;
    let fs = timeout(TEST_TIMEOUT, transport.open_sftp())
        .await
        .unwrap()
        .unwrap();
    let fs_id = sftp_requested(&server).await;
    assert_ne!(fs_id, running_id);
    assert_ne!(fs_id, shell_id);
    assert_ne!(running_id, shell_id);
    assert_eq!(transport.active_channels(), 1);

    let first_limits = ExecOptions {
        stdout_max_bytes: 4,
        stderr_max_bytes: 3,
        terminal_max_bytes: 6,
        ..ExecOptions::default()
    };
    let command = timeout(TEST_TIMEOUT, transport.open_exec("limits", first_limits))
        .await
        .unwrap()
        .unwrap();
    let command_id = exec_requested(&server, "limits").await;
    let result = timeout(TEST_TIMEOUT, command.wait_for_exit())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.exit_status, Some(42));
    assert_eq!(result.termination, ExecTermination::Exited);
    assert!(result.exit_signal.is_none());
    assert_eq!(result.output.stdout, b"cdef");
    assert_eq!(result.output.stderr, b"xyz");
    assert!(result.output.stdout_truncated);
    assert!(!result.output.stderr_truncated);
    let terminal = command.terminal_output();
    assert_eq!(terminal.text, "xydefz");
    assert_eq!(terminal.next_offset, 9);
    assert!(terminal.truncated);
    server.channel_closed(command_id).await;

    let reverse_limits = ExecOptions {
        stdout_max_bytes: 6,
        stderr_max_bytes: 2,
        ..ExecOptions::default()
    };
    let result = timeout(
        TEST_TIMEOUT,
        transport.exec_command("limits", reverse_limits),
    )
    .await
    .unwrap()
    .unwrap();
    let command_id = exec_requested(&server, "limits").await;
    assert_eq!(result.exit_status, Some(42));
    assert_eq!(result.output.stdout, b"abcdef");
    assert_eq!(result.output.stderr, b"yz");
    assert!(!result.output.stdout_truncated);
    assert!(result.output.stderr_truncated);
    server.channel_closed(command_id).await;

    let utf8_limits = ExecOptions {
        terminal_max_bytes: 5,
        ..ExecOptions::default()
    };
    let command = timeout(TEST_TIMEOUT, transport.open_exec("utf8", utf8_limits))
        .await
        .unwrap()
        .unwrap();
    let command_id = exec_requested(&server, "utf8").await;
    let result = timeout(TEST_TIMEOUT, command.wait_for_exit())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.output.stdout, "你好".as_bytes());
    let terminal = command.terminal_output();
    assert_eq!(terminal.text, "好!");
    assert_eq!(terminal.next_offset, 7);
    assert!(terminal.truncated);
    server.channel_closed(command_id).await;

    let read = fs
        .read_text_file("/notes.txt", None, None, 64)
        .await
        .unwrap();
    assert_eq!(read.text, NOTES);
    assert_eq!(read.total_lines, Some(4));
    assert!(!read.truncated);
    let range = fs
        .read_text_file("/notes.txt", Some(2), Some(2), 64)
        .await
        .unwrap();
    assert_eq!(range.start_line, 2);
    assert_eq!(range.text.lines().collect::<Vec<_>>(), ["你好", "third"]);
    let bounded = fs
        .read_text_file("/notes.txt", None, None, 10)
        .await
        .unwrap();
    assert!(bounded.truncated);
    assert!(bounded.text.len() <= 10 && NOTES.starts_with(&bounded.text));
    assert!(
        fs.read_text_file("/invalid.txt", None, None, 64)
            .await
            .is_err()
    );

    let new_path = "/nested/new/hello.txt";
    let content = "远端\nhello";
    assert!(fs.write_text_file(new_path, content, false).await.is_err());
    let written = fs.write_text_file(new_path, content, true).await.unwrap();
    assert_eq!(written.bytes_written, content.len());
    let read = fs.read_text_file(new_path, None, None, 64).await.unwrap();
    assert_eq!(read.text, content);
    assert_eq!(
        fs.write_text_file(new_path, "a", false)
            .await
            .unwrap()
            .bytes_written,
        1
    );
    let stat = fs.stat(new_path).await.unwrap();
    assert_eq!(stat.path, new_path);
    assert_eq!(stat.kind, RemoteFileKind::File);
    assert_eq!(stat.size, Some(1));
    let mtime = UNIX_EPOCH + Duration::from_secs(u64::from(MODIFIED_AT));
    assert_eq!(stat.modified_at, Some(mtime));
    assert_eq!(
        fs.stat("/link").await.unwrap().kind,
        RemoteFileKind::Symlink
    );

    let limited_dir = fs.list_dir("/", 2).await.unwrap();
    assert!(limited_dir.truncated);
    assert_eq!(limited_dir.entries.len(), 2);
    let dir = fs.list_dir("/", 6).await.unwrap();
    assert!(!dir.truncated);
    assert_eq!(dir.entries.len(), 6);
    for (name, kind) in [
        ("existing", RemoteFileKind::Dir),
        ("link", RemoteFileKind::Symlink),
        ("notes.txt", RemoteFileKind::File),
        ("pipe", RemoteFileKind::Other),
    ] {
        let entry = dir.entries.iter().find(|entry| entry.name == name).unwrap();
        assert_eq!(entry.kind, kind);
        assert_eq!(entry.modified_at, Some(mtime));
        if name == "notes.txt" {
            assert_eq!(entry.size, Some(NOTES.len() as u64));
        }
    }

    echo(&shell, "PTY shares the authenticated connection", "80x24").await;
    assert_eq!(transport.active_channels(), 1);
    drop(running);
    closed_with_eof(&server, running_id).await;
    close_shell(&server, &shell, shell_id).await;
    wait_channel_count(&transport, 0).await;
    assert_eq!(
        fs.stat("/existing").await.unwrap().kind,
        RemoteFileKind::Dir
    );
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));
    drop(fs);
    server.channel_closed(fs_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn exec_kill_keeps_output_and_captures_the_remote_exit_signal() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let running = timeout(
        TEST_TIMEOUT,
        transport.open_exec("hang", ExecOptions::default()),
    )
    .await
    .unwrap()
    .unwrap();
    let running_id = exec_requested(&server, "hang").await;
    let before_kill = timeout(TEST_TIMEOUT, async {
        loop {
            let output = running.terminal_output();
            if output.text == "startedwarning" {
                break output;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("missing live exec output");
    close_shell(&server, &shell, shell_id).await;
    wait_channel_count(&transport, 0).await;

    let killed = timeout(TEST_TIMEOUT, running.kill())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(killed.termination, ExecTermination::Killed);
    assert_eq!(killed.output.stdout, b"started");
    assert_eq!(killed.output.stderr, b"warningterminated");
    let signal = killed.exit_signal.unwrap();
    assert_eq!(signal.signal_name, "KILL");
    assert_eq!(signal.error_message, "killed by request");
    let after_kill = running.terminal_output_since(before_kill.next_offset);
    assert_eq!(after_kill.text, "terminated");
    assert!(!after_kill.truncated);
    assert_eq!(
        running.wait_for_exit().await.unwrap().termination,
        ExecTermination::Killed
    );
    closed_with_eof(&server, running_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn exec_timeout_and_server_refusals_leave_pty_and_other_execs_available() {
    let server = loopback(SftpBehavior::Reject).await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let rejected = timeout(TEST_TIMEOUT, transport.open_sftp()).await.unwrap();
    let sftp_id = sftp_requested(&server).await;
    assert!(matches!(
        rejected,
        Err(SshError::SubsystemUnavailable("sftp"))
    ));
    server.channel_closed(sftp_id).await;

    let rejected = timeout(
        TEST_TIMEOUT,
        transport.open_exec("reject", ExecOptions::default()),
    )
    .await
    .unwrap();
    let rejected_id = exec_requested(&server, "reject").await;
    assert!(matches!(rejected, Err(SshError::ExecRejected)));
    server.channel_closed(rejected_id).await;

    let options = ExecOptions {
        timeout: Duration::from_secs(1),
        ..ExecOptions::default()
    };
    let rejected = timeout(
        TEST_TIMEOUT,
        transport.open_exec("hold-confirmation", options),
    )
    .await
    .unwrap();
    let held_id = exec_requested(&server, "hold-confirmation").await;
    assert!(matches!(rejected, Err(SshError::Timeout { .. })));
    server.channel_closed(held_id).await;

    let expired = timeout(TEST_TIMEOUT, transport.exec_command("hang", options))
        .await
        .unwrap()
        .unwrap();
    let expired_id = exec_requested(&server, "hang").await;
    assert_eq!(expired.termination, ExecTermination::TimedOut);
    assert_eq!(expired.output.stdout, b"started");
    closed_with_eof(&server, expired_id).await;

    let signaled = timeout(
        TEST_TIMEOUT,
        transport.exec_command("signal", ExecOptions::default()),
    )
    .await
    .unwrap()
    .unwrap();
    let signaled_id = exec_requested(&server, "signal").await;
    assert!(signaled.exit_status.is_none());
    let signal = signaled.exit_signal.unwrap();
    assert_eq!(signal.signal_name, "TERM");
    assert!(signal.core_dumped);
    assert_eq!(signal.error_message, "terminated");
    assert_eq!(signal.lang_tag, "en");
    server.channel_closed(signaled_id).await;

    let closed = timeout(
        TEST_TIMEOUT,
        transport.exec_command("server-close", ExecOptions::default()),
    )
    .await
    .unwrap()
    .unwrap();
    exec_requested(&server, "server-close").await;
    assert!(closed.exit_status.is_none());
    assert!(closed.exit_signal.is_none());
    assert_eq!(closed.output.stdout, b"partial");

    echo(
        &shell,
        "still responsive after remote operation failures",
        "80x24",
    )
    .await;
    assert_eq!(transport.active_channels(), 1);
    close_shell(&server, &shell, shell_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn exec_output_and_failed_sftp_ingress_do_not_back_up_the_pty() {
    let server = loopback(SftpBehavior::FloodDuringHandshake).await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let exec = timeout(
        TEST_TIMEOUT,
        transport.open_exec(
            "flood",
            ExecOptions {
                stdout_max_bytes: 47,
                ..ExecOptions::default()
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let exec_id = exec_requested(&server, "flood").await;
    let sftp = tokio::spawn({
        let transport = transport.clone();
        async move { transport.open_sftp().await }
    });
    let sftp_id = sftp_requested(&server).await;

    echo(&shell, "responsive during both floods", "80x24").await;
    assert!(timeout(TEST_TIMEOUT, sftp).await.unwrap().unwrap().is_err());
    server.channel_closed(sftp_id).await;
    let output = exec.output();
    assert_eq!(output.stdout, [b'x'; 47]);
    assert!(output.stdout_truncated);
    assert_eq!(output.stderr, b"done producing");
    assert_eq!(transport.active_channels(), 1);

    timeout(TEST_TIMEOUT, exec.kill()).await.unwrap().unwrap();
    closed_with_eof(&server, exec_id).await;
    echo(&shell, "responsive after other channel closures", "80x24").await;
    close_shell(&server, &shell, shell_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn transport_loss_ends_in_flight_sftp_and_exec() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, _, socket) = server.connect().await;
    let exec = timeout(
        TEST_TIMEOUT,
        transport.open_exec("hang", ExecOptions::default()),
    )
    .await
    .unwrap()
    .unwrap();
    exec_requested(&server, "hang").await;
    let fs = timeout(TEST_TIMEOUT, transport.open_sftp())
        .await
        .unwrap()
        .unwrap();
    sftp_requested(&server).await;
    let stat = tokio::spawn(async move { fs.stat("/stall").await });
    let ServerEvent::SftpRequestWaiting(release) = server.next().await else {
        panic!("expected a held SFTP request");
    };
    echo(&shell, "responsive while SFTP operation waits", "80x24").await;

    socket.shutdown(Shutdown::Both).unwrap();
    let event = server.next().await;
    assert!(matches!(event, ServerEvent::Finished(Err(_))), "{event:?}");
    expect_disconnected(&shell).await;
    let result = timeout(TEST_TIMEOUT, exec.wait_for_exit()).await.unwrap();
    assert!(
        matches!(result, Err(SshError::TransportClosed(_))),
        "{result:?}"
    );
    let result = timeout(TEST_TIMEOUT, stat).await.unwrap().unwrap();
    assert!(
        matches!(
            result,
            Err(SshError::TransportClosed(_) | SshError::ChannelClosed { .. })
        ),
        "{result:?}"
    );
    drop(release);
    wait_channel_count(&transport, 0).await;
}

#[tokio::test]
async fn canceling_a_stalled_sftp_operation_closes_only_that_channel() {
    let server = loopback(SftpBehavior::Enabled).await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let fs = timeout(TEST_TIMEOUT, transport.open_sftp())
        .await
        .unwrap()
        .unwrap();
    let fs_id = sftp_requested(&server).await;
    let fs = Arc::new(fs);
    let stat = tokio::spawn({
        let fs = fs.clone();
        async move { fs.stat("/stall").await }
    });
    let ServerEvent::SftpRequestWaiting(release) = server.next().await else {
        panic!("expected a held SFTP request");
    };
    stat.abort();
    assert!(stat.await.unwrap_err().is_cancelled());
    closed_with_eof(&server, fs_id).await;
    drop(release);
    assert!(matches!(
        fs.stat("/").await,
        Err(SshError::ChannelClosed { .. })
    ));

    echo(&shell, "responsive after a canceled SFTP request", "80x24").await;
    assert_eq!(transport.active_channels(), 1);
    close_shell(&server, &shell, shell_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn canceled_background_opens_explicitly_close_late_confirmation() {
    let server = Loopback::start_with_sftp(
        TestAuth::Direct,
        AdditionalChannels::DeferAfter(1),
        Some(SftpBehavior::Enabled),
    )
    .await;
    let (shell, transport, shell_id, _socket) = server.connect().await;
    let exec = tokio::spawn({
        let transport = transport.clone();
        async move { transport.open_exec("hang", ExecOptions::default()).await }
    });
    let (exec_id, confirmation) = server.open_requested().await;
    exec.abort();
    let _ = exec.await;

    let clone = open_clone(&transport).await;
    let (clone_id, clone_confirmation) = server.open_requested().await;
    clone_confirmation.unwrap().send(()).unwrap();
    assert_eq!(
        expect_connected_transport(&clone).await.id(),
        transport.id()
    );
    server.shell_started(clone_id, CLONE_TERM, CLONE_SIZE).await;
    wait_channel_count(&transport, 2).await;
    echo(
        &clone,
        "cloned shell while the first response is withheld",
        "96x36",
    )
    .await;
    close_shell(&server, &clone, clone_id).await;
    wait_channel_count(&transport, 1).await;

    confirmation.unwrap().send(()).unwrap();
    server.channel_closed(exec_id).await;
    echo(&shell, "responsive after a canceled exec open", "80x24").await;

    let sftp = tokio::spawn({
        let transport = transport.clone();
        async move { transport.open_sftp().await }
    });
    let (sftp_id, confirmation) = server.open_requested().await;
    sftp.abort();
    let _ = sftp.await;
    close_shell(&server, &shell, shell_id).await;
    wait_channel_count(&transport, 0).await;
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));

    confirmation.unwrap().send(()).unwrap();
    server.channel_closed(sftp_id).await;
    server.graceful_disconnect().await;
}

use super::*;
use crate::session::transport::MAX_PENDING_PTY_OPENS;
use crate::{ExecOptions, SshError};

fn one_background_channel() -> TransportOptions {
    TransportOptions {
        max_background_channels: 1,
        ..TransportOptions::default()
    }
}

async fn confirm_and_close_clone(server: &Loopback, transport: &SshTransport) {
    let clone = open_clone(transport).await;
    let (channel, confirm) = server.open_requested().await;
    confirm.unwrap().send(()).unwrap();
    assert_eq!(
        expect_connected_transport(&clone).await.id(),
        transport.id()
    );
    server.shell_started(channel, CLONE_TERM, CLONE_SIZE).await;
    send(&clone, SshCommand::Disconnect).await;
    expect_disconnected(&clone).await;
    server.channel_closed(channel).await;
}

#[tokio::test]
async fn pending_and_detached_background_opens_leave_clone_pty_responsive() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::DeferAfter(1)).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(one_background_channel()).await;
    let canceled = tokio::spawn({
        let transport = transport.clone();
        async move { transport.open_exec("hang", ExecOptions::default()).await }
    });
    let (late_id, confirm) = server.open_requested().await;
    confirm_and_close_clone(&server, &transport).await;
    canceled.abort();
    assert!(canceled.await.unwrap_err().is_cancelled());

    let queued = timeout(TEST_TIMEOUT, transport.open_sftp()).await.unwrap();
    assert!(matches!(queued, Err(SshError::OpenCleanupSaturated)));
    let immediate = timeout(
        Duration::from_millis(500),
        transport.open_exec("limits", ExecOptions::default()),
    )
    .await
    .unwrap();
    assert!(matches!(immediate, Err(SshError::OpenCleanupSaturated)));

    confirm_and_close_clone(&server, &transport).await;
    confirm.unwrap().send(()).unwrap();
    server.channel_closed(late_id).await;
    let next = tokio::spawn({
        let transport = transport.clone();
        async move {
            loop {
                match transport
                    .exec_command("limits", ExecOptions::default())
                    .await
                {
                    Err(SshError::OpenCleanupSaturated) => tokio::task::yield_now().await,
                    result => break result,
                }
            }
        }
    });
    let (next_id, confirm) = server.open_requested().await;
    confirm.unwrap().send(()).unwrap();
    assert!(matches!(server.next().await, ServerEvent::ExecRequested(id, _) if id == next_id));
    let result = timeout(TEST_TIMEOUT, next).await.unwrap().unwrap().unwrap();
    assert_eq!(result.exit_status, Some(42));
    server.channel_closed(next_id).await;

    send(&shell, SshCommand::Disconnect).await;
    expect_disconnected(&shell).await;
    server.channel_closed(shell_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn pending_and_detached_pty_opens_leave_background_open_responsive() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::DeferAfter(1)).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(one_background_channel()).await;
    let mut clones = Vec::new();
    for _ in 0..MAX_PENDING_PTY_OPENS {
        let clone = open_clone(&transport).await;
        let (channel, confirm) = server.open_requested().await;
        clones.push((clone, channel, confirm.unwrap()));
    }
    confirm_and_run_exec(&server, &transport).await;

    let confirmations: Vec<_> = clones
        .into_iter()
        .map(|(clone, channel, confirm)| {
            drop(clone);
            (channel, confirm)
        })
        .collect();
    let (cols, rows) = CLONE_SIZE;
    let excess = transport.open_shell_channel(&Handle::current(), cols, rows, CLONE_TERM.into());
    let event = next_event(&excess).await;
    assert!(
        matches!(event, SshEvent::Error(ref message) if message == &SshError::OpenCleanupSaturated.to_string()),
        "{event:?}"
    );
    expect_disconnected(&excess).await;
    confirm_and_run_exec(&server, &transport).await;

    for (channel, confirm) in confirmations {
        confirm.send(()).unwrap();
        server.channel_closed(channel).await;
    }
    send(&shell, SshCommand::Disconnect).await;
    expect_disconnected(&shell).await;
    server.channel_closed(shell_id).await;
    server.graceful_disconnect().await;
}

async fn confirm_and_run_exec(server: &Loopback, transport: &SshTransport) {
    let exec = tokio::spawn({
        let transport = transport.clone();
        async move {
            transport
                .exec_command("limits", ExecOptions::default())
                .await
        }
    });
    let (exec_id, confirm_exec) = server.open_requested().await;
    confirm_exec.unwrap().send(()).unwrap();
    assert!(matches!(server.next().await, ServerEvent::ExecRequested(id, _) if id == exec_id));
    let result = timeout(TEST_TIMEOUT, exec).await.unwrap().unwrap().unwrap();
    assert_eq!(result.exit_status, Some(42));
    server.channel_closed(exec_id).await;
}

#[tokio::test]
async fn last_pty_can_disconnect_with_unconfirmed_open_after_grace() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::DeferAfter(1)).await;
    let (shell, transport, shell_id, _socket) =
        server.connect_with_options(one_background_channel()).await;
    let timed_out = tokio::spawn({
        let transport = transport.clone();
        async move {
            transport
                .open_exec(
                    "hang",
                    ExecOptions {
                        timeout: Duration::from_secs(1),
                        ..ExecOptions::default()
                    },
                )
                .await
        }
    });
    let (_, _withheld_confirmation) = server.open_requested().await;
    assert!(matches!(
        timed_out.await.unwrap(),
        Err(SshError::Timeout { .. })
    ));

    send(&shell, SshCommand::Disconnect).await;
    expect_disconnected(&shell).await;
    server.channel_closed(shell_id).await;
    server.graceful_disconnect().await;
}

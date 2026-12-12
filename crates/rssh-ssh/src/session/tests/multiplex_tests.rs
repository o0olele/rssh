use async_channel::TryRecvError;
use tokio::time::{sleep, timeout};

use super::super::transport::TransportOptions;
use super::*;

mod diagnostic_tests;
mod late_open_tests;
mod remote_tools_tests;
mod transport_stability_tests;

const CLONE_TERM: &str = "vt100";
const CLONE_SIZE: (u32, u32) = (96, 36);

struct Loopback {
    server: TestServer,
    events: Receiver<ServerEvent>,
    auth: TestAuth,
}

impl Loopback {
    async fn start(auth: TestAuth, additional_channels: AdditionalChannels) -> Self {
        Self::start_with_sftp(auth, additional_channels, None).await
    }

    async fn start_with_sftp(
        auth: TestAuth,
        additional_channels: AdditionalChannels,
        sftp: Option<remote_tools::SftpBehavior>,
    ) -> Self {
        let (events, receiver) = async_channel::unbounded();
        let probe = MultiplexProbe {
            events,
            additional_channels,
            sftp,
        };
        let server =
            TestServer::start_with_probe(auth, TestServer::config(auth), Some(probe)).await;
        Self {
            server,
            events: receiver,
            auth,
        }
    }

    async fn next(&self) -> ServerEvent {
        timeout(TEST_TIMEOUT, self.events.recv())
            .await
            .expect("timed out waiting for loopback server event")
            .expect("loopback server event stream closed")
    }

    async fn connect(
        &self,
    ) -> (
        SshSessionHandle,
        SshTransport,
        ChannelId,
        std::net::TcpStream,
    ) {
        self.connect_with_options(TransportOptions::default()).await
    }

    async fn connect_with_options(
        &self,
        options: TransportOptions,
    ) -> (
        SshSessionHandle,
        SshTransport,
        ChannelId,
        std::net::TcpStream,
    ) {
        let mut config = SshConnectConfig::new(
            LOOPBACK,
            self.server.port,
            "tester",
            ResolvedAuth::Password("test password".into()),
        );
        config.known_hosts_path = Some(self.server.known_hosts_path.clone());
        let session = spawn_ssh_session_with_options(&Handle::current(), config, options);
        let ServerEvent::Accepted(stream) = self.next().await else {
            panic!("expected a loopback TCP accept");
        };
        accept_host_key_once(&session).await;
        let transport = match self.auth {
            TestAuth::PasswordAndOtp => {
                complete_keyboard_auth(&session, ("Account:", true), "tester").await
            }
            _ => {
                expect_phase(&session, ConnectionPhase::OpeningPty).await;
                expect_connected_transport(&session).await
            }
        };
        assert!(matches!(self.next().await, ServerEvent::Authenticated));
        let (channel, pending) = self.open_requested().await;
        assert!(pending.is_none());
        self.shell_started(channel, "xterm-256color", (80, 24))
            .await;
        wait_channel_count(&transport, 1).await;
        (session, transport, channel, stream)
    }

    async fn open_requested(&self) -> (ChannelId, Option<oneshot::Sender<()>>) {
        match self.next().await {
            ServerEvent::OpenRequested { channel, confirm } => (channel, confirm),
            event => panic!("expected channel open request, got {event:?}"),
        }
    }

    async fn shell_started(&self, channel: ChannelId, term: &str, dimensions: (u32, u32)) {
        let pty = self.next().await;
        assert!(
            matches!(pty, ServerEvent::PtyRequested(id, ref actual_term, cols, rows)
                if id == channel && actual_term == term && (cols, rows) == dimensions),
            "{pty:?}"
        );
        let shell = self.next().await;
        assert!(
            matches!(shell, ServerEvent::ShellRequested(id) if id == channel),
            "{shell:?}"
        );
    }

    async fn clone_connected(&self, transport: &SshTransport) -> (SshSessionHandle, ChannelId) {
        let clone = open_clone(transport).await;
        let (channel, pending) = self.open_requested().await;
        assert!(pending.is_none());
        let clone_transport = expect_connected_transport(&clone).await;
        assert_eq!(transport.id(), clone_transport.id());
        self.shell_started(channel, CLONE_TERM, CLONE_SIZE).await;
        wait_channel_count(transport, 2).await;
        (clone, channel)
    }

    async fn window_changed(&self, channel: ChannelId, dimensions: (u32, u32)) {
        let event = self.next().await;
        assert!(
            matches!(event, ServerEvent::WindowChanged(id, cols, rows)
                if id == channel && (cols, rows) == dimensions),
            "{event:?}"
        );
    }

    async fn channel_closed(&self, channel: ChannelId) {
        let event = self.next().await;
        assert!(
            matches!(event, ServerEvent::ChannelClosed { channel: id, .. } if id == channel),
            "{event:?}"
        );
    }

    async fn graceful_disconnect(&self) {
        let event = self.next().await;
        assert!(
            matches!(event, ServerEvent::DisconnectReceived),
            "{event:?}"
        );
        let event = self.next().await;
        assert!(matches!(event, ServerEvent::Finished(Ok(()))), "{event:?}");
        assert!(matches!(self.events.try_recv(), Err(TryRecvError::Empty)));
    }
}

async fn open_clone(transport: &SshTransport) -> SshSessionHandle {
    let (cols, rows) = CLONE_SIZE;
    let clone = transport.open_shell_channel(&Handle::current(), cols, rows, CLONE_TERM.into());
    expect_phase(&clone, ConnectionPhase::OpeningPty).await;
    clone
}

async fn wait_channel_count(transport: &SshTransport, expected: usize) {
    timeout(TEST_TIMEOUT, async {
        while transport.active_channels() != expected {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected {expected} active channels, got {}",
            transport.active_channels()
        )
    });
}

async fn send(session: &SshSessionHandle, command: SshCommand) {
    timeout(TEST_TIMEOUT, session.commands.send(command))
        .await
        .expect("timed out sending SSH command")
        .expect("SSH command stream closed");
}

async fn resize(session: &SshSessionHandle, (cols, rows): (u32, u32)) {
    send(session, SshCommand::Resize { cols, rows }).await;
}

async fn echo(session: &SshSessionHandle, input: &'static str, dimensions: &str) {
    send(
        session,
        SshCommand::Write(Bytes::from_static(input.as_bytes())),
    )
    .await;
    let output = next_event(session).await;
    assert!(
        matches!(output, SshEvent::Data(ref data) if data == input),
        "{output:?}"
    );
    let output = next_event(session).await;
    assert!(
        matches!(output, SshEvent::Data(ref data) if data == dimensions),
        "{output:?}"
    );
}

async fn expect_disconnected(session: &SshSessionHandle) {
    expect_phase(session, ConnectionPhase::Disconnected).await;
    let event = next_event(session).await;
    assert!(matches!(event, SshEvent::Disconnected(_)), "{event:?}");
}

#[tokio::test]
async fn clone_reuses_one_tcp_connection_and_one_multistage_authentication() {
    let server = Loopback::start(TestAuth::PasswordAndOtp, AdditionalChannels::Accept).await;
    let (original, transport, original_id, _socket) = server.connect().await;
    let (clone, clone_id) = server.clone_connected(&transport).await;
    assert_ne!(original_id, clone_id);

    resize(&original, (132, 48)).await;
    server.window_changed(original_id, (132, 48)).await;
    resize(&clone, (120, 40)).await;
    server.window_changed(clone_id, (120, 40)).await;
    echo(&original, "primary shell", "132x48").await;
    echo(&clone, "cloned shell", "120x40").await;

    send(&original, SshCommand::Disconnect).await;
    expect_disconnected(&original).await;
    server.channel_closed(original_id).await;
    wait_channel_count(&transport, 1).await;
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));
    echo(&clone, "still connected", "120x40").await;

    send(&clone, SshCommand::Disconnect).await;
    expect_disconnected(&clone).await;
    server.channel_closed(clone_id).await;
    server.graceful_disconnect().await;
    wait_channel_count(&transport, 0).await;
}

#[tokio::test]
async fn paused_output_does_not_block_other_channels() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::Accept).await;
    let (original, transport, original_id, _socket) = server.connect().await;
    let (clone, clone_id) = server.clone_connected(&transport).await;

    send(
        &original,
        SshCommand::Write(Bytes::from_static(FLOOD_REQUEST)),
    )
    .await;
    timeout(TEST_TIMEOUT, async {
        while original.events.len() < EVENT_CAPACITY {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("paused channel did not fill its output queue");

    resize(&clone, (130, 60)).await;
    server.window_changed(clone_id, (130, 60)).await;
    echo(&clone, "responsive channel", "130x60").await;
    send(&clone, SshCommand::Disconnect).await;
    expect_disconnected(&clone).await;
    server.channel_closed(clone_id).await;
    wait_channel_count(&transport, 1).await;

    // Leave the original output queued through both close packets.
    send(&original, SshCommand::Disconnect).await;
    server.channel_closed(original_id).await;
    server.graceful_disconnect().await;
    wait_channel_count(&transport, 0).await;
}

#[tokio::test]
async fn overflowing_output_closes_only_the_slow_channel() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::Accept).await;
    let (original, transport, original_id, _socket) = server.connect().await;
    let (clone, clone_id) = server.clone_connected(&transport).await;

    send(
        &original,
        SshCommand::Write(Bytes::from_static(OVERFLOW_REQUEST)),
    )
    .await;
    server.channel_closed(original_id).await;
    wait_channel_count(&transport, 1).await;
    echo(&clone, "responsive after overflow", "96x36").await;

    let failure = timeout(TEST_TIMEOUT, async {
        loop {
            let event = original
                .events
                .recv()
                .await
                .expect("missing overflow error");
            if !matches!(event, SshEvent::Data(_)) {
                break event;
            }
        }
    })
    .await
    .expect("timed out waiting for the slow channel's error");
    assert!(
        matches!(failure, SshEvent::Error(ref error) if error.contains("output queue filled up")),
        "{failure:?}"
    );
    expect_disconnected(&original).await;

    send(&clone, SshCommand::Disconnect).await;
    expect_disconnected(&clone).await;
    server.channel_closed(clone_id).await;
    server.graceful_disconnect().await;
    wait_channel_count(&transport, 0).await;
}

#[tokio::test]
async fn canceled_open_closes_late_confirmation_before_transport_disconnects() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::DeferAfter(1)).await;
    let (original, transport, original_id, _socket) = server.connect().await;
    let pending_clone = open_clone(&transport).await;
    let (late_id, confirm) = server.open_requested().await;
    let confirm = confirm.expect("clone must wait for server confirmation");

    drop(pending_clone);
    send(&original, SshCommand::Disconnect).await;
    expect_disconnected(&original).await;
    server.channel_closed(original_id).await;
    wait_channel_count(&transport, 0).await;
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));

    confirm.send(()).unwrap();
    // A late channel must be explicitly closed before any PTY or shell request.
    server.channel_closed(late_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn pending_open_can_succeed_after_the_last_active_channel_closes() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::DeferAfter(1)).await;
    let (original, transport, original_id, _socket) = server.connect().await;
    let clone = open_clone(&transport).await;
    let (clone_id, confirm) = server.open_requested().await;
    let confirm = confirm.expect("clone must wait for server confirmation");

    send(&original, SshCommand::Disconnect).await;
    expect_disconnected(&original).await;
    server.channel_closed(original_id).await;
    wait_channel_count(&transport, 0).await;
    assert!(matches!(server.events.try_recv(), Err(TryRecvError::Empty)));

    confirm.send(()).unwrap();
    assert_eq!(
        expect_connected_transport(&clone).await.id(),
        transport.id()
    );
    server.shell_started(clone_id, CLONE_TERM, CLONE_SIZE).await;
    wait_channel_count(&transport, 1).await;
    echo(&clone, "new shell after original close", "96x36").await;
    send(&clone, SshCommand::Disconnect).await;
    expect_disconnected(&clone).await;
    server.channel_closed(clone_id).await;
    server.graceful_disconnect().await;
    wait_channel_count(&transport, 0).await;
}

#[tokio::test]
async fn max_sessions_rejection_preserves_the_original_channel() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::LimitToOne).await;
    let (original, transport, original_id, _socket) = server.connect().await;
    let clone = open_clone(&transport).await;
    let (rejected_id, pending) = server.open_requested().await;
    assert_ne!(original_id, rejected_id);
    assert!(pending.is_none());
    let event = next_event(&clone).await;
    assert!(
        matches!(
            event,
            SshEvent::ChannelOpenFailed(ChannelOpenFailure::AdministrativelyProhibited)
        ),
        "{event:?}"
    );
    expect_disconnected(&clone).await;
    wait_channel_count(&transport, 1).await;

    resize(&original, (100, 32)).await;
    server.window_changed(original_id, (100, 32)).await;
    echo(&original, "unaffected original", "100x32").await;
    send(&original, SshCommand::Disconnect).await;
    expect_disconnected(&original).await;
    server.channel_closed(original_id).await;
    server.graceful_disconnect().await;
}

#[tokio::test]
async fn transport_drop_broadcasts_disconnect_and_ends_pending_opens() {
    let server = Loopback::start(TestAuth::Direct, AdditionalChannels::DeferAfter(2)).await;
    let (original, transport, _, socket) = server.connect().await;
    let (clone, _) = server.clone_connected(&transport).await;
    let pending_clone = open_clone(&transport).await;
    let (_, confirm) = server.open_requested().await;
    let _confirm = confirm.expect("third channel must wait for server confirmation");
    let second_pending_clone = open_clone(&transport).await;
    let (_, second_confirm) = server.open_requested().await;
    let _second_confirm = second_confirm.expect("fourth channel must also wait independently");

    socket.shutdown(Shutdown::Both).unwrap();
    let event = server.next().await;
    assert!(matches!(event, ServerEvent::Finished(Err(_))), "{event:?}");
    expect_disconnected(&original).await;
    expect_disconnected(&clone).await;
    for opening in [&pending_clone, &second_pending_clone] {
        match next_event(opening).await {
            SshEvent::Error(_) => expect_disconnected(opening).await,
            SshEvent::Phase(ConnectionPhase::Disconnected) => {
                assert!(matches!(
                    next_event(opening).await,
                    SshEvent::Disconnected(_)
                ));
            }
            event => panic!("pending channel did not report transport loss: {event:?}"),
        }
        assert!(
            timeout(TEST_TIMEOUT, opening.events.recv())
                .await
                .expect("pending channel event stream remained open")
                .is_err()
        );
        assert!(opening.commands.is_closed());
    }
    wait_channel_count(&transport, 0).await;
}

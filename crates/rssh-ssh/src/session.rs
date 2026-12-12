use std::fmt;
use std::net::Shutdown;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use async_channel::{Receiver, Sender};
use bytes::Bytes;
use rssh_config::diagnostics::{
    AlgorithmName, ChannelEvent, IoErrorKind, KeepaliveConfig, NegotiatedAlgorithms,
    PeerIdentification, TcpKeepalive,
};
use russh::MethodKind;
use russh::client::{self, AuthResult, DisconnectReason, KeyboardInteractiveAuthResponse};
use russh::keys::{
    self, HashAlg, PrivateKeyWithHashAlg, PublicKeyBase64 as _, PublicKeyOrCertificate,
};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use super::known_hosts::{HostKeyInfo, HostKeyVerification, KnownHostsStore};
use diagnostics::TransportTimeline;
use observed_tcp::{ObservedTcpStream, TcpObservation};
use transport::{OpenChannel, Pty, TRANSPORT_CLOSED, TransportOptions, new_channel, run_transport};

mod diagnostics;
mod error;
mod exec;
mod observed_tcp;
mod sftp;
mod transport;

pub use diagnostics::{
    DisconnectClass, DisconnectError, DisconnectSource, DisconnectSummary, TransportDiagnostics,
};
pub use error::SshError;
pub use exec::{
    ExecChannel, ExecExitSignal, ExecOptions, ExecOutput, ExecResult, ExecTerminalOutput,
    ExecTermination,
};
pub use sftp::{
    RemoteDirEntry, RemoteDirListing, RemoteFileKind, RemoteFileStat, RemoteFs, RemoteTextFile,
    RemoteWriteResult,
};
pub use transport::{SshTransport, TransportId};

#[cfg(test)]
mod host_key_tests;

const COMMAND_CAPACITY: usize = 64;
const EVENT_CAPACITY: usize = 128;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectionPhase {
    ConnectingTcp,
    Handshaking,
    VerifyingHostKey,
    Authenticating,
    OpeningPty,
    Connected,
    Disconnected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostKeyDecision {
    AcceptOnce,
    AcceptAndTrust,
    ReplaceAndTrust,
    Reject,
}

#[derive(Debug)]
pub struct HostKeyChallenge {
    pub host: String,
    pub port: u16,
    pub info: HostKeyInfo,
    pub is_changed: bool,
    pub expected_algorithm: Option<String>,
    pub expected_fingerprint: Option<String>,
    /// Reply before authentication. Dropping this sender rejects the host key.
    pub responder: oneshot::Sender<HostKeyDecision>,
}

#[derive(Debug)]
pub struct KeyboardInteractivePrompt {
    pub prompt: String,
    pub echo: bool,
}

#[derive(Debug)]
pub struct KeyboardInteractiveChallenge {
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<KeyboardInteractivePrompt>,
    /// Reply with one answer per prompt, in order. Dropping this sender cancels authentication.
    pub responder: oneshot::Sender<Vec<String>>,
}

pub enum ResolvedAuth {
    Password(String),
    PrivateKey {
        key_path: PathBuf,
        passphrase: Option<String>,
    },
    KeyboardInteractive,
}

impl fmt::Debug for ResolvedAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Password(_) => formatter.write_str("Password(..)"),
            Self::PrivateKey { key_path, .. } => formatter
                .debug_struct("PrivateKey")
                .field("key_path", key_path)
                .finish_non_exhaustive(),
            Self::KeyboardInteractive => formatter.write_str("KeyboardInteractive"),
        }
    }
}

#[derive(Debug)]
pub struct SshConnectConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: ResolvedAuth,
    pub cols: u32,
    pub rows: u32,
    pub term: String,
    /// A value of zero disables SSH and TCP keepalives.
    pub keepalive_interval_secs: u64,
    pub known_hosts_path: Option<PathBuf>,
}

impl SshConnectConfig {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        auth: ResolvedAuth,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            username: username.into(),
            auth,
            cols: 80,
            rows: 24,
            term: "xterm-256color".into(),
            keepalive_interval_secs: 30,
            known_hosts_path: None,
        }
    }
}

#[derive(Debug)]
pub enum SshCommand {
    Write(Bytes),
    Resize { cols: u32, rows: u32 },
    Disconnect,
}

#[derive(Debug)]
pub enum SshEvent {
    Phase(ConnectionPhase),
    /// Sent immediately after `Phase(Connected)` for each open shell.
    TransportReady(SshTransport),
    HostKeyChallenge(HostKeyChallenge),
    KeyboardInteractiveChallenge(KeyboardInteractiveChallenge),
    Data(Bytes),
    ExitStatus(u32),
    Error(String),
    ChannelOpenFailed(russh::ChannelOpenFailure),
    Disconnected(String),
}

/// Commands and events for one shell channel, including connection setup.
#[derive(Debug)]
pub struct SshChannel {
    pub commands: Sender<SshCommand>,
    pub events: Receiver<SshEvent>,
}

pub type SshSessionHandle = SshChannel;

pub struct SshClient;

impl SshClient {
    pub fn spawn(rt: &Handle, config: SshConnectConfig) -> SshSessionHandle {
        spawn_ssh_session(rt, config)
    }
}

pub fn spawn_ssh_session(rt: &Handle, config: SshConnectConfig) -> SshSessionHandle {
    spawn_ssh_session_with_options(rt, config, TransportOptions::default())
}

fn spawn_ssh_session_with_options(
    rt: &Handle,
    config: SshConnectConfig,
    options: TransportOptions,
) -> SshSessionHandle {
    let (channel, mut io) = new_channel(rt);
    rt.spawn(async move {
        let pty = Pty {
            cols: config.cols,
            rows: config.rows,
            term: config.term.clone(),
        };
        let (verification_lifetime, verification_canceled) = oneshot::channel();
        let (connection_lifetime, connection_ended) = oneshot::channel();
        let transport_id = TransportId::next();
        let diagnostics = Arc::new(TransportTimeline::new(transport_id));
        let result = tokio::select! {
            biased;
            reason = io.commands.wait_for_cancel(&io.events) => {
                diagnostics.finish_setup(None);
                io.finish(Ok(reason.into()));
                return;
            }
            result = authenticate_transport(config, &io.events, verification_canceled, connection_lifetime, transport_id, diagnostics.clone()) => result,
        };
        drop(verification_lifetime);
        match result {
            Ok((client, guard)) => {
                run_transport(
                    client,
                    guard,
                    connection_ended,
                    OpenChannel { pty, io },
                    transport_id,
                    diagnostics,
                    options,
                )
                .await;
            }
            Err(error) => {
                diagnostics.finish_setup(Some(&error));
                io.finish(Err(error.into()));
            }
        }
    });
    channel
}

struct SessionHandler {
    host: String,
    port: u16,
    known_hosts: Arc<KnownHostsStore>,
    events: Option<Sender<SshEvent>>,
    verification_canceled: Option<oneshot::Receiver<()>>,
    diagnostics: Arc<TransportTimeline>,
    _connection_lifetime: oneshot::Sender<()>,
}

// russh owns the stream in a background task. Retain the socket so cancellation
// during setup and transport shutdown can also stop that background task.
struct TransportGuard(Option<std::net::TcpStream>);

impl Drop for TransportGuard {
    fn drop(&mut self) {
        if let Some(stream) = &self.0 {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl TransportGuard {
    async fn drain_after_disconnect(mut self) {
        if let Some(stream) = self.0.take()
            && let Ok(mut stream) = TcpStream::from_std(stream)
        {
            // russh has sent DISCONNECT and half-closed its write side. Drain
            // trailing peer packets so closing the socket cannot reset the peer
            // while it is still processing the disconnect.
            let mut sink = tokio::io::sink();
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, tokio::io::copy(&mut stream, &mut sink))
                .await;
        }
    }
}

impl client::Handler for SessionHandler {
    type Error = anyhow::Error;

    async fn disconnected(&mut self, reason: DisconnectReason<Self::Error>) -> Result<()> {
        match reason {
            DisconnectReason::ReceivedDisconnect(info) => {
                let mut reason = format!("SSH server disconnected ({:?})", info.reason_code);
                if !info.message.is_empty() {
                    reason.push_str(": ");
                    reason.push_str(&info.message);
                }
                self.diagnostics
                    .remote_disconnect(info.reason_code as u32, reason);
                Ok(())
            }
            DisconnectReason::Error(error) => {
                self.diagnostics
                    .handler_error(&error, format!("{TRANSPORT_CLOSED}: {error:#}"));
                Err(error)
            }
        }
    }

    async fn kex_done(
        &mut self,
        _shared_secret: Option<&[u8]>,
        names: &russh::Names,
        session: &mut client::Session,
    ) -> Result<()> {
        self.diagnostics.kex_done(
            PeerIdentification::from_ssh_banner(session.remote_sshid()),
            NegotiatedAlgorithms {
                kex: AlgorithmName::from_ssh_name(names.kex.as_ref()),
                host_key: AlgorithmName::from_ssh_name(names.key.as_str()),
                cipher: AlgorithmName::from_ssh_name(names.cipher.as_ref()),
                client_mac: AlgorithmName::from_ssh_name(names.client_mac.as_ref()),
                server_mac: AlgorithmName::from_ssh_name(names.server_mac.as_ref()),
                client_compression: compression_algorithm(&names.client_compression),
                server_compression: compression_algorithm(&names.server_compression),
                strict_kex: names.strict_kex(),
            },
        );
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: russh::ChannelId,
        _session: &mut client::Session,
    ) -> Result<()> {
        self.diagnostics
            .channel(None, Some(channel), ChannelEvent::RemoteEof);
        Ok(())
    }

    async fn channel_open_confirmation(
        &mut self,
        channel: russh::ChannelId,
        _max_packet_size: u32,
        _window_size: u32,
        _session: &mut client::Session,
    ) -> Result<()> {
        self.diagnostics
            .channel(None, Some(channel), ChannelEvent::OpenConfirmed);
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: russh::ChannelId,
        _session: &mut client::Session,
    ) -> Result<()> {
        self.diagnostics
            .channel(None, Some(channel), ChannelEvent::RemoteClose);
        Ok(())
    }

    async fn channel_open_failure(
        &mut self,
        channel: russh::ChannelId,
        reason: russh::ChannelOpenFailure,
        _description: &str,
        _language: &str,
        _session: &mut client::Session,
    ) -> Result<()> {
        self.diagnostics.channel_rejected(channel, &reason);
        Ok(())
    }

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        let (algorithm, certificate) = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => (key.algorithm(), false),
            PublicKeyOrCertificate::Certificate(certificate) => (certificate.algorithm(), true),
        };
        self.diagnostics.host_key(
            AlgorithmName::from_ssh_name(algorithm.as_str()),
            certificate,
        );
        let mut canceled = self
            .verification_canceled
            .take()
            .context("Unexpected second SSH host key verification")?;
        let events = self.events.take().context("Missing SSH host key prompt")?;
        tokio::select! {
            biased;
            _ = &mut canceled => bail!("SSH connection canceled"),
            result = self.verify_host_key(key, &events) => result,
        }
    }
}

fn compression_algorithm(compression: &russh::compression::Compression) -> Option<AlgorithmName> {
    let name = if matches!(compression, russh::compression::Compression::None) {
        "none"
    } else if compression.is_deferred() {
        "zlib@openssh.com"
    } else {
        "zlib"
    };
    AlgorithmName::from_ssh_name(name)
}

impl SessionHandler {
    async fn verify_host_key(
        &self,
        key: &PublicKeyOrCertificate,
        events: &Sender<SshEvent>,
    ) -> Result<bool> {
        emit_phase(events, ConnectionPhase::VerifyingHostKey).await?;
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            bail!("SSH host certificates are unsupported");
        };

        let verification = self
            .read_host_key_verification(
                key.algorithm().as_str().to_owned(),
                key.public_key_base64(),
            )
            .await?;

        let (info, expected_algorithm, expected_fingerprint, expected_state) = match verification {
            HostKeyVerification::Trusted => return Ok(true),
            HostKeyVerification::Unknown(info) => (info, None, None, None),
            HostKeyVerification::Changed {
                expected,
                actual,
                expected_state,
            } => (
                actual,
                Some(expected.algorithm),
                Some(expected.fingerprint),
                Some(expected_state),
            ),
        };

        let (responder, decision) = oneshot::channel();
        emit(
            events,
            SshEvent::HostKeyChallenge(HostKeyChallenge {
                host: self.host.clone(),
                port: self.port,
                info: info.clone(),
                is_changed: expected_state.is_some(),
                expected_algorithm,
                expected_fingerprint,
                responder,
            }),
        )
        .await?;

        let expected_state = match (decision.await, expected_state) {
            (Ok(HostKeyDecision::AcceptOnce), _) => {
                // A revocation may have been recorded while the prompt was open.
                self.read_host_key_verification(info.key_line_type, info.key_base64)
                    .await?;
                return Ok(true);
            }
            (Ok(HostKeyDecision::AcceptAndTrust), state @ None)
            | (Ok(HostKeyDecision::ReplaceAndTrust), state @ Some(_)) => state,
            (_, Some(_)) => {
                bail!(
                    "SSH host key changed for {}:{} and was rejected",
                    self.host,
                    self.port
                );
            }
            _ => bail!("SSH host key rejected"),
        };

        let known_hosts = Arc::clone(&self.known_hosts);
        let host = self.host.clone();
        let port = self.port;
        tokio::task::spawn_blocking(move || match expected_state {
            Some(state) => known_hosts.replace_host_key(
                &host,
                port,
                &info.key_line_type,
                &info.key_base64,
                &state,
            ),
            None => known_hosts.trust_host_key(&host, port, &info.key_line_type, &info.key_base64),
        })
        .await?
        .context("Could not save the SSH host key")?;
        Ok(true)
    }

    async fn read_host_key_verification(
        &self,
        key_line_type: String,
        key_base64: String,
    ) -> Result<HostKeyVerification> {
        let known_hosts = Arc::clone(&self.known_hosts);
        let host = self.host.clone();
        let port = self.port;
        Ok(tokio::task::spawn_blocking(move || {
            known_hosts.verify_host_key(&host, port, &key_line_type, &key_base64)
        })
        .await??)
    }
}

async fn authenticate_transport(
    config: SshConnectConfig,
    events: &Sender<SshEvent>,
    verification_canceled: oneshot::Receiver<()>,
    connection_lifetime: oneshot::Sender<()>,
    transport_id: TransportId,
    diagnostics: Arc<TransportTimeline>,
) -> Result<(client::Handle<SessionHandler>, TransportGuard)> {
    emit_phase(events, ConnectionPhase::ConnectingTcp).await?;
    let known_hosts = Arc::new(match config.known_hosts_path {
        Some(path) => KnownHostsStore::with_path(path),
        None => KnownHostsStore::new()?,
    });
    let known_algorithms = {
        let known_hosts = Arc::clone(&known_hosts);
        let host = config.host.clone();
        let port = config.port;
        tokio::task::spawn_blocking(move || known_hosts.known_key_algorithms(&host, port)).await??
    };
    let stream = TcpStream::connect((config.host.as_str(), config.port))
        .await
        .with_context(|| format!("Could not connect to {}:{}", config.host, config.port))?;
    let observation = Arc::new(TcpObservation::new());
    if let Err(error) = stream.set_nodelay(true) {
        tracing::warn!(?transport_id, %error, "Could not set TCP_NODELAY on SSH socket");
    }
    let keepalive_interval = (config.keepalive_interval_secs > 0)
        .then(|| Duration::from_secs(config.keepalive_interval_secs));
    let tcp_keepalive = if let Some(interval) = keepalive_interval {
        let keepalive = socket2::TcpKeepalive::new().with_time(interval);
        // socket2 has no TCP_KEEPINTVL configuration on platforms such as OpenBSD.
        #[cfg(any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "emscripten",
            target_os = "freebsd",
            target_os = "fuchsia",
            target_os = "illumos",
            target_os = "ios",
            target_os = "visionos",
            target_os = "linux",
            target_os = "macos",
            target_os = "netbsd",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "windows",
            target_os = "cygwin",
            target_os = "nuttx",
            all(target_os = "wasi", not(target_env = "p1")),
        ))]
        let keepalive = keepalive.with_interval(Duration::from_secs(10));
        if let Err(error) = socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive) {
            tracing::warn!(?transport_id, %error, "Could not set TCP keepalive on SSH socket");
            TcpKeepalive::Failed(IoErrorKind(error.kind()))
        } else {
            TcpKeepalive::Enabled
        }
    } else {
        TcpKeepalive::Disabled
    };
    let mut ssh_config = client::Config {
        keepalive_interval,
        ..Default::default()
    };
    diagnostics.tcp_connected(
        observation.clone(),
        KeepaliveConfig {
            ssh_interval_secs: config.keepalive_interval_secs,
            ssh_max_misses: ssh_config.keepalive_max,
            tcp: tcp_keepalive,
        },
    );
    let stream = stream
        .into_std()
        .context("Could not access SSH TCP socket")?;
    let transport = TransportGuard(Some(
        stream
            .try_clone()
            .context("Could not retain SSH TCP socket")?,
    ));
    let stream = TcpStream::from_std(stream).context("Could not register SSH TCP socket")?;
    emit_phase(events, ConnectionPhase::Handshaking).await?;
    let handler = SessionHandler {
        host: config.host,
        port: config.port,
        known_hosts,
        events: Some(events.clone()),
        verification_canceled: Some(verification_canceled),
        diagnostics,
        _connection_lifetime: connection_lifetime,
    };
    prioritize_known_host_keys(&mut ssh_config.preferred, &known_algorithms);
    let stream = ObservedTcpStream::new(stream, observation);
    let mut client = client::connect_stream(Arc::new(ssh_config), stream, handler)
        .await
        .context("SSH handshake failed")?;

    emit_phase(events, ConnectionPhase::Authenticating).await?;
    authenticate(&mut client, &config.username, config.auth, events).await?;
    Ok((client, transport))
}

fn prioritize_known_host_keys(preferred: &mut russh::Preferred, known: &[keys::Algorithm]) {
    use keys::Algorithm::Rsa;

    if !known.is_empty() {
        preferred.key.to_mut().sort_by_key(|allowed| {
            !known.iter().any(|stored| {
                stored == allowed || matches!((stored, allowed), (Rsa { .. }, Rsa { .. }))
            })
        });
    }
}

async fn authenticate(
    client: &mut client::Handle<SessionHandler>,
    username: &str,
    auth: ResolvedAuth,
    events: &Sender<SshEvent>,
) -> Result<()> {
    let used_password = matches!(&auth, ResolvedAuth::Password(_));
    let result = match auth {
        ResolvedAuth::Password(password) => client
            .authenticate_password(username, password)
            .await
            .context("SSH password authentication failed")?,
        ResolvedAuth::PrivateKey {
            key_path,
            passphrase,
        } => {
            let key = tokio::task::spawn_blocking(move || {
                keys::load_secret_key(&key_path, passphrase.as_deref()).with_context(|| {
                    format!("Could not load SSH private key {}", key_path.display())
                })
            })
            .await??;
            let hash = if key.algorithm().is_rsa() {
                client
                    .best_supported_rsa_hash()
                    .await
                    .context("Could not negotiate SSH RSA signature algorithm")?
                    .unwrap_or(Some(HashAlg::Sha256))
            } else {
                None
            };
            client
                .authenticate_publickey(username, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await
                .context("SSH private key authentication failed")?
        }
        ResolvedAuth::KeyboardInteractive => {
            return authenticate_interactively(client, username, events).await;
        }
    };
    match result {
        AuthResult::Success => Ok(()),
        AuthResult::Failure {
            remaining_methods,
            partial_success,
        } if remaining_methods.contains(&MethodKind::KeyboardInteractive)
            && (partial_success
                || (used_password && !remaining_methods.contains(&MethodKind::Password))) =>
        {
            authenticate_interactively(client, username, events).await
        }
        AuthResult::Failure { .. } => bail!("SSH authentication rejected"),
    }
}

async fn authenticate_interactively(
    client: &mut client::Handle<SessionHandler>,
    username: &str,
    events: &Sender<SshEvent>,
) -> Result<()> {
    let mut response = client
        .authenticate_keyboard_interactive_start(username, None::<String>)
        .await
        .context("Could not start SSH keyboard-interactive authentication")?;
    loop {
        response = match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(()),
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success: true,
            } if remaining_methods.contains(&MethodKind::KeyboardInteractive) => client
                .authenticate_keyboard_interactive_start(username, None::<String>)
                .await
                .context("Could not continue SSH keyboard-interactive authentication")?,
            KeyboardInteractiveAuthResponse::Failure { .. } => {
                bail!("SSH keyboard-interactive authentication rejected");
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                let prompt_count = prompts.len();
                let (responder, answers) = oneshot::channel();
                emit(
                    events,
                    SshEvent::KeyboardInteractiveChallenge(KeyboardInteractiveChallenge {
                        name,
                        instructions,
                        prompts: prompts
                            .into_iter()
                            .map(|prompt| KeyboardInteractivePrompt {
                                prompt: prompt.prompt,
                                echo: prompt.echo,
                            })
                            .collect(),
                        responder,
                    }),
                )
                .await?;
                let answers = answers
                    .await
                    .context("SSH keyboard-interactive authentication canceled")?;
                if answers.len() != prompt_count {
                    bail!("SSH keyboard-interactive authentication requires one answer per prompt");
                }
                client
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .context("Could not send SSH keyboard-interactive answers")?
            }
        };
    }
}

async fn emit_phase(events: &Sender<SshEvent>, phase: ConnectionPhase) -> Result<()> {
    emit(events, SshEvent::Phase(phase)).await
}

async fn emit(events: &Sender<SshEvent>, event: SshEvent) -> Result<()> {
    events
        .send(event)
        .await
        .map_err(|_| anyhow::anyhow!("SSH event receiver closed"))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::{HashMap, HashSet};
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context as TaskContext, Poll};

    use russh::keys::ssh_key::private::Ed25519Keypair;
    use russh::{Channel, ChannelId, ChannelOpenFailure, MethodSet, Pty, server};
    use tokio::io::{
        AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _,
        BufReader, ReadBuf,
    };
    use tokio::net::TcpListener;
    use tokio::task::JoinSet;

    use super::*;

    mod multiplex_tests;
    mod remote_tools;

    const TEST_TIMEOUT: Duration = Duration::from_secs(10);
    pub(super) const LOOPBACK: &str = "127.0.0.1";

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum TestAuth {
        Direct,
        PasswordAndOtp,
        PublicKeyAndOtp,
        PamOnly,
    }

    #[derive(Clone, Copy)]
    enum AdditionalChannels {
        Accept,
        LimitToOne,
        DeferAfter(usize),
    }

    #[derive(Debug)]
    enum ServerEvent {
        Accepted(std::net::TcpStream),
        Authenticated,
        OpenRequested {
            channel: ChannelId,
            confirm: Option<oneshot::Sender<()>>,
        },
        PtyRequested(ChannelId, String, u32, u32),
        ShellRequested(ChannelId),
        ExecRequested(ChannelId, Vec<u8>),
        SubsystemRequested(ChannelId, String),
        SftpRequestWaiting(oneshot::Sender<()>),
        WindowChanged(ChannelId, u32, u32),
        ChannelClosed {
            channel: ChannelId,
            received_eof: bool,
        },
        DisconnectReceived,
        Finished(Result<(), russh::Error>),
    }

    #[derive(Clone)]
    struct MultiplexProbe {
        events: Sender<ServerEvent>,
        additional_channels: AdditionalChannels,
        sftp: Option<remote_tools::SftpBehavior>,
    }

    impl MultiplexProbe {
        fn record(&self, event: ServerEvent) {
            let _ = self.events.try_send(event);
        }
    }

    struct TestStream {
        socket: TcpStream,
        multiplex: Option<MultiplexProbe>,
    }

    impl AsyncRead for TestStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.socket).poll_read(cx, buffer)
        }
    }

    impl AsyncWrite for TestStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buffer: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.socket).poll_write(cx, buffer)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.socket).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<io::Result<()>> {
            // This server never initiates a shutdown. russh enters its write
            // shutdown path after reading SSH_MSG_DISCONNECT. A bare TCP EOF
            // returns a packet read error before reaching this path.
            if let Some(probe) = self.multiplex.take() {
                probe.record(ServerEvent::DisconnectReceived);
            }
            Pin::new(&mut self.socket).poll_shutdown(cx)
        }
    }

    const FLOOD_REQUEST: &[u8] = b"fill paused channel";
    const OVERFLOW_REQUEST: &[u8] = b"overflow paused channel";

    pub(super) struct TestServer {
        pub(super) port: u16,
        pub(super) known_hosts_path: PathBuf,
        _directory: tempfile::TempDir,
        password_requested: Arc<AtomicBool>,
        task: tokio::task::JoinHandle<()>,
    }

    impl TestServer {
        pub(super) async fn start() -> Self {
            Self::start_with_auth(TestAuth::Direct).await
        }

        fn config(auth: TestAuth) -> server::Config {
            server::Config {
                methods: if auth == TestAuth::PamOnly {
                    MethodSet::from(&[MethodKind::KeyboardInteractive][..])
                } else {
                    MethodSet::server_supported()
                },
                keys: vec![test_key(7)],
                auth_rejection_time: Duration::ZERO,
                ..Default::default()
            }
        }

        async fn start_with_auth(auth: TestAuth) -> Self {
            Self::start_with_auth_and_config(auth, Self::config(auth)).await
        }

        pub(super) async fn start_with_auth_and_config(
            auth: TestAuth,
            config: server::Config,
        ) -> Self {
            Self::start_with_probe(auth, config, None).await
        }

        async fn start_with_probe(
            auth: TestAuth,
            config: server::Config,
            multiplex: Option<MultiplexProbe>,
        ) -> Self {
            let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let directory = tempfile::tempdir().unwrap();
            let known_hosts_path = directory.path().join("known_hosts");
            let password_requested = Arc::new(AtomicBool::new(false));
            let server_password_requested = Arc::clone(&password_requested);
            let config = Arc::new(config);
            let task = tokio::spawn(async move {
                let mut sessions = JoinSet::new();
                loop {
                    tokio::select! {
                        accepted = listener.accept() => {
                            let (stream, _) = accepted.unwrap();
                            let stream = if let Some(probe) = &multiplex {
                                let stream = stream.into_std().unwrap();
                                probe.record(ServerEvent::Accepted(stream.try_clone().unwrap()));
                                TcpStream::from_std(stream).unwrap()
                            } else {
                                stream
                            };
                            let handler = TestServerHandler {
                                password_requested: Arc::clone(&server_password_requested),
                                dimensions: HashMap::new(),
                                remote_channels: HashMap::new(),
                                eof_channels: HashSet::new(),
                                auth,
                                first_factor_accepted: false,
                                interactive_round: 0,
                                channel_requests: 0,
                                multiplex: multiplex.clone(),
                            };
                            let config = Arc::clone(&config);
                            let multiplex = multiplex.clone();
                            sessions.spawn(async move {
                                let stream = TestStream {
                                    socket: stream,
                                    multiplex: multiplex.clone(),
                                };
                                let session = server::run_stream(config, stream, handler).await.unwrap();
                                let result = session.await;
                                if let Some(probe) = multiplex {
                                    probe.record(ServerEvent::Finished(result));
                                }
                            });
                        }
                        Some(result) = sessions.join_next() => result.unwrap(),
                    }
                }
            });
            Self {
                port,
                known_hosts_path,
                _directory: directory,
                password_requested,
                task,
            }
        }

        pub(super) fn password_requested(&self) -> bool {
            self.password_requested.load(Ordering::Relaxed)
        }

        pub(super) fn connect(&self, auth: ResolvedAuth) -> SshSessionHandle {
            let mut config = SshConnectConfig::new(LOOPBACK, self.port, "tester", auth);
            config.known_hosts_path = Some(self.known_hosts_path.clone());
            spawn_ssh_session(&Handle::current(), config)
        }

        fn private_key_auth(&self) -> ResolvedAuth {
            let key_path = self.known_hosts_path.with_extension("client-key");
            test_key(9)
                .write_openssh_file(&key_path, keys::ssh_key::LineEnding::LF)
                .unwrap();
            ResolvedAuth::PrivateKey {
                key_path,
                passphrase: None,
            }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct TestServerHandler {
        password_requested: Arc<AtomicBool>,
        dimensions: HashMap<ChannelId, (u32, u32)>,
        remote_channels: HashMap<ChannelId, Channel<server::Msg>>,
        eof_channels: HashSet<ChannelId>,
        auth: TestAuth,
        first_factor_accepted: bool,
        interactive_round: u8,
        channel_requests: usize,
        multiplex: Option<MultiplexProbe>,
    }

    fn continue_auth(methods: &[MethodKind], partial_success: bool) -> server::Auth {
        server::Auth::Reject {
            proceed_with_methods: Some(MethodSet::from(methods)),
            partial_success,
        }
    }

    impl server::Handler for TestServerHandler {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> Result<server::Auth, Self::Error> {
            self.password_requested.store(true, Ordering::Relaxed);
            let interactive_only = [MethodKind::KeyboardInteractive];
            let both_methods = [MethodKind::Password, MethodKind::KeyboardInteractive];
            if self.auth == TestAuth::PamOnly {
                return Ok(continue_auth(&interactive_only, false));
            }
            if user != "tester" || password != "test password" {
                return Ok(continue_auth(&both_methods, false));
            }
            if self.auth == TestAuth::PasswordAndOtp {
                self.first_factor_accepted = true;
                return Ok(continue_auth(&both_methods, true));
            }
            Ok(server::Auth::Accept)
        }

        async fn auth_publickey(
            &mut self,
            user: &str,
            key: server::VerifiedPublicKey<'_>,
        ) -> Result<server::Auth, Self::Error> {
            if user != "tester" || key.public_key != test_key(9).public_key() {
                return Ok(server::Auth::reject());
            }
            if self.auth == TestAuth::PublicKeyAndOtp {
                self.first_factor_accepted = true;
                return Ok(continue_auth(&[MethodKind::KeyboardInteractive], true));
            }
            Ok(server::Auth::Accept)
        }

        async fn auth_keyboard_interactive<'a>(
            &'a mut self,
            user: &str,
            _: &str,
            response: Option<server::Response<'a>>,
        ) -> Result<server::Auth, Self::Error> {
            if user != "tester"
                || (matches!(
                    self.auth,
                    TestAuth::PasswordAndOtp | TestAuth::PublicKeyAndOtp
                ) && !self.first_factor_accepted)
            {
                return Ok(server::Auth::reject());
            }
            let (prompt, echo, answer): (_, _, &[u8]) = if self.auth == TestAuth::PamOnly {
                ("Password:", false, b"entered password")
            } else {
                ("Account:", true, b"tester")
            };
            let answers = response.map(|response| response.collect::<Vec<_>>());
            let prompts = match (self.interactive_round, answers.as_deref()) {
                (0, None) => vec![(prompt.into(), echo), ("Code:".into(), false)],
                (1, Some([first, code]))
                    if first.as_ref() == answer && code.as_ref() == b"1234" =>
                {
                    vec![("Backup code:".into(), false)]
                }
                (2, Some([backup])) if backup.as_ref() == b"5678" => {
                    self.interactive_round += 1;
                    return Ok(continue_auth(&[MethodKind::KeyboardInteractive], true));
                }
                (3, None) => vec![("Final code:".into(), false)],
                (4, Some([final_code])) if final_code.as_ref() == b"9012" => {
                    return Ok(server::Auth::Accept);
                }
                _ => return Ok(server::Auth::reject()),
            };
            self.interactive_round += 1;
            Ok(server::Auth::Partial {
                name: "Test authentication".into(),
                instructions: "Answer the challenge".into(),
                prompts: Cow::Owned(prompts),
            })
        }

        async fn channel_open_session(
            &mut self,
            channel: Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            let channel_id = channel.id();
            self.channel_requests += 1;
            if let Some(probe) = &self.multiplex {
                if let AdditionalChannels::DeferAfter(limit) = probe.additional_channels
                    && self.channel_requests > limit
                {
                    let (confirm, confirmed) = oneshot::channel();
                    probe.record(ServerEvent::OpenRequested {
                        channel: channel_id,
                        confirm: Some(confirm),
                    });
                    tokio::spawn(async move {
                        if confirmed.await.is_ok() {
                            reply.accept().await;
                        }
                    });
                    return Ok(());
                }
                probe.record(ServerEvent::OpenRequested {
                    channel: channel_id,
                    confirm: None,
                });
                if matches!(probe.additional_channels, AdditionalChannels::LimitToOne)
                    && !self.dimensions.is_empty()
                {
                    reply
                        .reject(ChannelOpenFailure::AdministrativelyProhibited)
                        .await;
                    return Ok(());
                }
            }
            if self
                .multiplex
                .as_ref()
                .is_some_and(|probe| probe.sftp.is_some())
            {
                self.remote_channels.insert(channel_id, channel);
            }
            self.dimensions.insert(channel_id, (0, 0));
            reply.accept().await;
            Ok(())
        }

        async fn auth_succeeded(&mut self, _: &mut server::Session) -> Result<(), Self::Error> {
            if let Some(probe) = &self.multiplex {
                probe.record(ServerEvent::Authenticated);
            }
            Ok(())
        }

        async fn channel_close(
            &mut self,
            channel: ChannelId,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.dimensions.remove(&channel);
            self.remote_channels.remove(&channel);
            let received_eof = self.eof_channels.remove(&channel);
            if let Some(probe) = &self.multiplex {
                probe.record(ServerEvent::ChannelClosed {
                    channel,
                    received_eof,
                });
            }
            Ok(())
        }

        async fn pty_request(
            &mut self,
            channel: ChannelId,
            term: &str,
            cols: u32,
            rows: u32,
            _: u32,
            _: u32,
            _: &[(Pty, u32)],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.remote_channels.remove(&channel);
            if let Some(probe) = &self.multiplex {
                probe.record(ServerEvent::PtyRequested(
                    channel,
                    term.to_owned(),
                    cols,
                    rows,
                ));
            } else {
                assert_eq!(term, "xterm-256color");
                assert_eq!((cols, rows), (80, 24));
            }
            self.dimensions.insert(channel, (cols, rows));
            session.channel_success(channel)
        }

        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if let Some(probe) = &self.multiplex {
                probe.record(ServerEvent::ShellRequested(channel));
            }
            session.channel_success(channel)
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            command: &[u8],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.remote_channels.remove(&channel);
            if let Some(probe) = &self.multiplex {
                probe.record(ServerEvent::ExecRequested(channel, command.to_vec()));
            }
            remote_tools::exec_request(channel, command, session)
        }

        async fn signal(
            &mut self,
            channel: ChannelId,
            signal: russh::Sig,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if matches!(signal, russh::Sig::KILL) {
                session.extended_data(channel, 1, Bytes::from_static(b"terminated"))?;
                session.exit_signal_request(channel, signal, false, "killed by request", "")?;
            }
            Ok(())
        }

        async fn channel_eof(
            &mut self,
            channel: ChannelId,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.eof_channels.insert(channel);
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            channel: ChannelId,
            name: &str,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            let Some(probe) = &self.multiplex else {
                return session.channel_failure(channel);
            };
            probe.record(ServerEvent::SubsystemRequested(channel, name.to_owned()));
            let Some(channel) = self.remote_channels.remove(&channel) else {
                return session.channel_failure(channel);
            };
            remote_tools::subsystem_request(channel, name, session, probe.clone()).await
        }

        async fn window_change_request(
            &mut self,
            channel: ChannelId,
            cols: u32,
            rows: u32,
            _: u32,
            _: u32,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.dimensions.insert(channel, (cols, rows));
            if let Some(probe) = &self.multiplex {
                probe.record(ServerEvent::WindowChanged(channel, cols, rows));
            }
            Ok(())
        }

        async fn data(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if self
                .multiplex
                .as_ref()
                .is_some_and(|probe| probe.sftp.is_some())
                && self.dimensions.get(&channel) == Some(&(0, 0))
            {
                return Ok(());
            }
            if self.multiplex.is_some() && matches!(data, FLOOD_REQUEST | OVERFLOW_REQUEST) {
                // Both bursts exceed the app and russh queues. The larger one
                // also exceeds the staging queue, without exceeding the SSH window.
                let packets = if data == FLOOD_REQUEST { 1_024 } else { 4_096 };
                for _ in 0..packets {
                    session.data(channel, Bytes::from_static(&[b'x'; 256]))?;
                }
                return Ok(());
            }
            let (cols, rows) = self.dimensions[&channel];
            session.data(channel, Bytes::copy_from_slice(data))?;
            session.extended_data(channel, 1, format!("{cols}x{rows}").into_bytes())?;
            if self.multiplex.is_some() {
                return Ok(());
            }
            session.eof(channel)?;
            session.exit_status_request(channel, 42)?;
            session.close(channel)
        }
    }

    pub(super) fn test_key(seed: u8) -> keys::PrivateKey {
        Ed25519Keypair::from_seed(&[seed; 32]).into()
    }

    pub(super) async fn next_event(session: &SshSessionHandle) -> SshEvent {
        tokio::time::timeout(TEST_TIMEOUT, session.events.recv())
            .await
            .expect("timed out waiting for SSH event")
            .expect("SSH event channel closed")
    }

    pub(super) async fn expect_phase(session: &SshSessionHandle, expected: ConnectionPhase) {
        if expected == ConnectionPhase::Connected {
            expect_connected_transport(session).await;
            return;
        }
        expect_phase_event(session, expected).await;
    }

    async fn expect_phase_event(session: &SshSessionHandle, expected: ConnectionPhase) {
        let event = next_event(session).await;
        assert!(
            matches!(event, SshEvent::Phase(phase) if phase == expected),
            "{event:?}"
        );
    }

    async fn expect_connected_transport(session: &SshSessionHandle) -> SshTransport {
        expect_phase_event(session, ConnectionPhase::Connected).await;
        match next_event(session).await {
            SshEvent::TransportReady(transport) => transport,
            event => panic!("expected SSH transport, got {event:?}"),
        }
    }

    pub(super) async fn expect_host_key(session: &SshSessionHandle) -> HostKeyChallenge {
        expect_phase(session, ConnectionPhase::ConnectingTcp).await;
        expect_phase(session, ConnectionPhase::Handshaking).await;
        expect_phase(session, ConnectionPhase::VerifyingHostKey).await;
        match next_event(session).await {
            SshEvent::HostKeyChallenge(challenge) => challenge,
            event => panic!("expected host key challenge, got {event:?}"),
        }
    }

    async fn accept_host_key_once(session: &SshSessionHandle) {
        let challenge = expect_host_key(session).await;
        assert!(!challenge.is_changed);
        challenge
            .responder
            .send(HostKeyDecision::AcceptOnce)
            .unwrap();
        expect_phase(session, ConnectionPhase::Authenticating).await;
    }

    async fn expect_keyboard_prompts(
        session: &SshSessionHandle,
        expected: &[(&str, bool)],
    ) -> KeyboardInteractiveChallenge {
        let SshEvent::KeyboardInteractiveChallenge(challenge) = next_event(session).await else {
            panic!("expected keyboard-interactive challenge");
        };
        assert_eq!(challenge.name, "Test authentication");
        assert_eq!(challenge.instructions, "Answer the challenge");
        let prompts: Vec<_> = challenge
            .prompts
            .iter()
            .map(|prompt| (prompt.prompt.as_str(), prompt.echo))
            .collect();
        assert_eq!(prompts, expected);
        challenge
    }

    async fn complete_keyboard_auth(
        session: &SshSessionHandle,
        first_prompt: (&str, bool),
        first_answer: &str,
    ) -> SshTransport {
        expect_keyboard_prompts(session, &[first_prompt, ("Code:", false)])
            .await
            .responder
            .send(vec![first_answer.into(), "1234".into()])
            .unwrap();
        expect_keyboard_prompts(session, &[("Backup code:", false)])
            .await
            .responder
            .send(vec!["5678".into()])
            .unwrap();
        expect_keyboard_prompts(session, &[("Final code:", false)])
            .await
            .responder
            .send(vec!["9012".into()])
            .unwrap();
        expect_phase(session, ConnectionPhase::OpeningPty).await;
        expect_connected_transport(session).await
    }

    #[tokio::test]
    async fn password_session_opens_pty_and_reports_output_and_exit_after_eof() {
        let server = TestServer::start().await;
        let session = server.connect(ResolvedAuth::Password("test password".into()));
        let challenge = expect_host_key(&session).await;
        assert!(!challenge.is_changed);
        assert_eq!(challenge.host, LOOPBACK);
        assert_eq!(challenge.port, server.port);
        assert!(!server.password_requested());
        challenge
            .responder
            .send(HostKeyDecision::AcceptAndTrust)
            .unwrap();
        expect_phase(&session, ConnectionPhase::Authenticating).await;
        expect_phase(&session, ConnectionPhase::OpeningPty).await;
        expect_phase(&session, ConnectionPhase::Connected).await;
        assert!(server.known_hosts_path.is_file());

        session
            .commands
            .send(SshCommand::Resize {
                cols: 132,
                rows: 48,
            })
            .await
            .unwrap();
        session
            .commands
            .send(SshCommand::Write(Bytes::from_static(b"echo")))
            .await
            .unwrap();
        assert!(matches!(next_event(&session).await, SshEvent::Data(data) if data == "echo"));
        assert!(matches!(next_event(&session).await, SshEvent::Data(data) if data == "132x48"));
        assert!(matches!(
            next_event(&session).await,
            SshEvent::ExitStatus(42)
        ));
        expect_phase(&session, ConnectionPhase::Disconnected).await;
        assert!(matches!(
            next_event(&session).await,
            SshEvent::Disconnected(_)
        ));
    }

    #[tokio::test]
    async fn private_key_session_connects_without_prompt_for_known_host() {
        let server = TestServer::start().await;
        KnownHostsStore::with_path(server.known_hosts_path.clone())
            .trust_host_key(
                LOOPBACK,
                server.port,
                "ssh-ed25519",
                &test_key(7).public_key_base64(),
            )
            .unwrap();
        let session = server.connect(server.private_key_auth());

        for phase in [
            ConnectionPhase::ConnectingTcp,
            ConnectionPhase::Handshaking,
            ConnectionPhase::VerifyingHostKey,
            ConnectionPhase::Authenticating,
            ConnectionPhase::OpeningPty,
            ConnectionPhase::Connected,
        ] {
            expect_phase(&session, phase).await;
        }
        session.commands.send(SshCommand::Disconnect).await.unwrap();
        expect_phase(&session, ConnectionPhase::Disconnected).await;
        assert!(matches!(
            next_event(&session).await,
            SshEvent::Disconnected(_)
        ));
    }

    #[tokio::test]
    async fn keyboard_interactive_supports_multiple_rounds_and_local_disconnect() {
        let server = TestServer::start().await;
        let session = server.connect(ResolvedAuth::KeyboardInteractive);
        accept_host_key_once(&session).await;
        complete_keyboard_auth(&session, ("Account:", true), "tester").await;
        assert!(!server.known_hosts_path.exists());
        session.commands.send(SshCommand::Disconnect).await.unwrap();
        expect_phase(&session, ConnectionPhase::Disconnected).await;
        assert!(
            matches!(next_event(&session).await, SshEvent::Disconnected(reason) if reason == "Disconnected locally")
        );
    }

    #[tokio::test]
    async fn partial_password_success_continues_with_otp() {
        let server = TestServer::start_with_auth(TestAuth::PasswordAndOtp).await;
        let session = server.connect(ResolvedAuth::Password("test password".into()));
        accept_host_key_once(&session).await;
        complete_keyboard_auth(&session, ("Account:", true), "tester").await;
    }

    #[tokio::test]
    async fn partial_public_key_success_continues_with_otp() {
        let server = TestServer::start_with_auth(TestAuth::PublicKeyAndOtp).await;
        let session = server.connect(server.private_key_auth());
        accept_host_key_once(&session).await;
        complete_keyboard_auth(&session, ("Account:", true), "tester").await;
    }

    #[tokio::test]
    async fn password_auth_falls_back_to_pam_with_user_supplied_answers() {
        let server = TestServer::start_with_auth(TestAuth::PamOnly).await;
        let session = server.connect(ResolvedAuth::Password("stored password".into()));
        accept_host_key_once(&session).await;
        complete_keyboard_auth(&session, ("Password:", false), "entered password").await;
    }

    #[tokio::test]
    async fn password_rejection_does_not_fall_back_when_password_remains_available() {
        let server = TestServer::start_with_auth(TestAuth::PasswordAndOtp).await;
        let session = server.connect(ResolvedAuth::Password("wrong password".into()));
        accept_host_key_once(&session).await;
        assert!(
            matches!(next_event(&session).await, SshEvent::Error(error) if error.contains("authentication rejected"))
        );
        expect_phase(&session, ConnectionPhase::Disconnected).await;
        assert!(matches!(
            next_event(&session).await,
            SshEvent::Disconnected(_)
        ));
    }

    #[tokio::test]
    async fn incorrect_otp_rejects_without_prompting_again() {
        let server = TestServer::start_with_auth(TestAuth::PasswordAndOtp).await;
        let session = server.connect(ResolvedAuth::Password("test password".into()));
        accept_host_key_once(&session).await;
        expect_keyboard_prompts(&session, &[("Account:", true), ("Code:", false)])
            .await
            .responder
            .send(vec!["tester".into(), "wrong code".into()])
            .unwrap();
        assert!(
            matches!(next_event(&session).await, SshEvent::Error(error) if error.contains("keyboard-interactive authentication rejected"))
        );
        expect_phase(&session, ConnectionPhase::Disconnected).await;
        assert!(matches!(
            next_event(&session).await,
            SshEvent::Disconnected(_)
        ));
    }

    #[tokio::test]
    async fn dropping_otp_response_cancels_authentication() {
        let server = TestServer::start_with_auth(TestAuth::PasswordAndOtp).await;
        let session = server.connect(ResolvedAuth::Password("test password".into()));
        accept_host_key_once(&session).await;
        drop(expect_keyboard_prompts(&session, &[("Account:", true), ("Code:", false)]).await);
        assert!(
            matches!(next_event(&session).await, SshEvent::Error(error) if error.contains("keyboard-interactive authentication canceled"))
        );
        expect_phase(&session, ConnectionPhase::Disconnected).await;
        assert!(matches!(
            next_event(&session).await,
            SshEvent::Disconnected(_)
        ));
    }

    #[tokio::test]
    async fn disconnect_during_handshake_closes_the_tcp_transport() {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let session = spawn_ssh_session(
            &Handle::current(),
            SshConnectConfig::new(
                LOOPBACK,
                port,
                "tester",
                ResolvedAuth::Password(String::new()),
            ),
        );
        let (peer, _) = tokio::time::timeout(TEST_TIMEOUT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut peer = BufReader::new(peer);
        peer.write_all(b"SSH-2.0-RSSH_TEST\r\n").await.unwrap();
        let mut banner = String::new();
        let first_packet_len = tokio::time::timeout(TEST_TIMEOUT, async {
            peer.read_line(&mut banner).await?;
            peer.read_u32().await
        })
        .await
        .unwrap()
        .unwrap();
        assert!(banner.starts_with("SSH-2.0-"));
        assert!(first_packet_len > 0);

        expect_phase(&session, ConnectionPhase::ConnectingTcp).await;
        expect_phase(&session, ConnectionPhase::Handshaking).await;
        session.commands.send(SshCommand::Disconnect).await.unwrap();
        expect_phase(&session, ConnectionPhase::Disconnected).await;
        assert!(matches!(
            next_event(&session).await,
            SshEvent::Disconnected(_)
        ));
        let result = tokio::time::timeout(TEST_TIMEOUT, peer.read_to_end(&mut Vec::new()))
            .await
            .expect("the TCP stream remained open after the session was canceled");
        if let Err(error) = result {
            assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
        }
    }
}

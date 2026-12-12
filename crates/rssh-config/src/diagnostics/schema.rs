use std::{fmt, io};

use serde::{Serialize, Serializer};

pub const TRANSPORT_TIMELINE_CAPACITY: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectClass {
    ReceivedDisconnect,
    TcpEof,
    TcpError,
    KeepaliveTimeout,
    LocalIdle,
    JoinFallback,
    SshError,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectSource {
    Handler,
    Join,
    LocalIdle,
    Setup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectError {
    UnexpectedEof,
    Io,
    KeepaliveTimeout,
    InactivityTimeout,
    ConnectionTimeout,
    Protocol,
    Disconnected,
    Join,
    Send,
    Other,
}

/// The stable, sanitized part of a disconnect record for callers and the UI.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct DisconnectSummary {
    pub classification: DisconnectClass,
    pub source: DisconnectSource,
    pub error: Option<DisconnectError>,
    pub remote_reason_code: Option<u32>,
    pub connected_duration_ms: u64,
    pub since_last_tcp_rx_ms: Option<u64>,
    pub since_last_tcp_tx_ms: Option<u64>,
    pub saw_tcp_eof: bool,
    pub tcp_eof_delta_ms: Option<u64>,
}

impl fmt::Display for DisconnectSummary {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.classification {
            DisconnectClass::ReceivedDisconnect => match self.remote_reason_code {
                Some(code) => write!(formatter, "SSH server disconnected (reason {code})"),
                None => formatter.write_str("SSH server disconnected"),
            },
            DisconnectClass::TcpEof => formatter.write_str("SSH transport closed: TCP EOF"),
            DisconnectClass::TcpError => formatter.write_str("SSH transport closed: TCP I/O error"),
            DisconnectClass::KeepaliveTimeout => {
                formatter.write_str("SSH transport closed: keepalive timeout")
            }
            DisconnectClass::LocalIdle => {
                formatter.write_str("SSH transport closed after last channel")
            }
            DisconnectClass::JoinFallback | DisconnectClass::SshError => {
                formatter.write_str("SSH transport closed")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IoErrorKind(pub io::ErrorKind);

impl Serialize for IoErrorKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:?}", self.0))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct TcpSnapshot {
    pub connected_at_utc_ms: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_operations: u64,
    pub tx_operations: u64,
    pub last_rx_ms: Option<u64>,
    pub last_tx_ms: Option<u64>,
    pub first_eof_ms: Option<u64>,
    pub last_rx_error: Option<IoErrorKind>,
    pub last_tx_error: Option<IoErrorKind>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TcpKeepalive {
    Disabled,
    Enabled,
    Failed(IoErrorKind),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct KeepaliveConfig {
    pub ssh_interval_secs: u64,
    pub ssh_max_misses: usize,
    pub tcp: TcpKeepalive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum SshProtocolVersion {
    #[serde(rename = "2.0")]
    V2,
    #[serde(rename = "1.99")]
    V199,
    #[serde(rename = "unknown")]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SshSoftwareFamily {
    OpenSsh,
    Dropbear,
    LibSsh,
    LibSsh2,
    Russh,
    Bitvise,
    Putty,
    Tectia,
    Cisco,
    Paramiko,
    Go,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct PeerIdentification {
    pub protocol: SshProtocolVersion,
    pub software: SshSoftwareFamily,
}

impl PeerIdentification {
    pub fn from_ssh_banner(banner: &[u8]) -> Self {
        let banner = &banner[..banner.len().min(255)];
        let (protocol, software_version) = if let Some(version) = banner.strip_prefix(b"SSH-2.0-") {
            (SshProtocolVersion::V2, version)
        } else if let Some(version) = banner.strip_prefix(b"SSH-1.99-") {
            (SshProtocolVersion::V199, version)
        } else {
            return Self {
                protocol: SshProtocolVersion::Unknown,
                software: SshSoftwareFamily::Unknown,
            };
        };
        use SshSoftwareFamily::*;
        let families: &[(&[u8], SshSoftwareFamily)] = &[
            (b"openssh", OpenSsh),
            (b"dropbear", Dropbear),
            (b"libssh2", LibSsh2),
            (b"libssh", LibSsh),
            (b"russh", Russh),
            (b"bitvise", Bitvise),
            (b"putty", Putty),
            (b"tectia", Tectia),
            (b"cisco", Cisco),
            (b"paramiko", Paramiko),
            (b"go", Go),
        ];
        let software = families
            .iter()
            .find(|(prefix, _)| {
                let Some(head) = software_version.get(..prefix.len()) else {
                    return false;
                };
                head.eq_ignore_ascii_case(prefix)
                    && software_version.get(prefix.len()).is_none_or(|byte| {
                        byte.is_ascii_whitespace() || matches!(byte, b'_' | b'-' | b'.')
                    })
            })
            .map_or(Unknown, |(_, family)| *family);
        Self { protocol, software }
    }
}

/// Only algorithm names supported by the SSH implementation can be recorded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct AlgorithmName(&'static str);

impl AlgorithmName {
    pub fn from_ssh_name(name: &str) -> Option<Self> {
        const NAMES: &[&str] = &[
            "curve25519-sha256",
            "curve25519-sha256@libssh.org",
            "mlkem768x25519-sha256",
            "diffie-hellman-group-exchange-sha1",
            "diffie-hellman-group-exchange-sha256",
            "diffie-hellman-group1-sha1",
            "diffie-hellman-group14-sha1",
            "diffie-hellman-group14-sha256",
            "diffie-hellman-group15-sha512",
            "diffie-hellman-group16-sha512",
            "diffie-hellman-group17-sha512",
            "diffie-hellman-group18-sha512",
            "ecdh-sha2-nistp256",
            "ecdh-sha2-nistp384",
            "ecdh-sha2-nistp521",
            "ssh-dss",
            "ssh-ed25519",
            "ssh-rsa",
            "rsa-sha2-256",
            "rsa-sha2-512",
            "ecdsa-sha2-nistp256",
            "ecdsa-sha2-nistp384",
            "ecdsa-sha2-nistp521",
            "sk-ecdsa-sha2-nistp256@openssh.com",
            "sk-ssh-ed25519@openssh.com",
            "3des-cbc",
            "aes128-ctr",
            "aes192-ctr",
            "aes256-ctr",
            "aes128-cbc",
            "aes192-cbc",
            "aes256-cbc",
            "aes128-gcm@openssh.com",
            "aes256-gcm@openssh.com",
            "chacha20-poly1305@openssh.com",
            "hmac-sha1",
            "hmac-sha2-256",
            "hmac-sha2-512",
            "hmac-sha1-etm@openssh.com",
            "hmac-sha2-256-etm@openssh.com",
            "hmac-sha2-512-etm@openssh.com",
            "zlib",
            "zlib@openssh.com",
            "none",
        ];
        NAMES
            .iter()
            .find(|accepted| **accepted == name)
            .map(|accepted| Self(accepted))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct NegotiatedAlgorithms {
    pub kex: Option<AlgorithmName>,
    pub host_key: Option<AlgorithmName>,
    pub cipher: Option<AlgorithmName>,
    pub client_mac: Option<AlgorithmName>,
    pub server_mac: Option<AlgorithmName>,
    pub client_compression: Option<AlgorithmName>,
    pub server_compression: Option<AlgorithmName>,
    pub strict_kex: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Pty,
    Exec,
    Sftp,
    SharedSftp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenFailureClass {
    AdministrativelyProhibited,
    ConnectFailed,
    UnknownChannelType,
    ResourceShortage,
    Other,
}

/// SSH permits arbitrary sender-defined signal names. Never persist the peer's text.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ExecSignalName(&'static str);

impl ExecSignalName {
    pub fn from_ssh_name(name: &str) -> Self {
        const NAMES: &[&str] = &[
            "ABRT", "ALRM", "FPE", "HUP", "ILL", "INT", "KILL", "PIPE", "QUIT", "SEGV", "TERM",
            "USR1", "USR2",
        ];
        Self(
            NAMES
                .iter()
                .copied()
                .find(|&s| s == name)
                .unwrap_or("OTHER"),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecOutcome {
    Exited,
    Killed,
    TimedOut,
    TransportClosed,
    RequestRejected,
    RequestTimedOut,
    RequestCanceled,
    RequestClosed,
    RequestFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ExecSummary {
    pub exit_status: Option<u32>,
    pub exit_signal: Option<ExecSignalName>,
    pub termination: ExecOutcome,
    /// Raw stream sizes before truncation or UTF-8 conversion.
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChannelEvent {
    OpenRequested,
    OpenConfirmed,
    OpenRejected {
        reason_code: u32,
        reason: OpenFailureClass,
    },
    OpenFailed,
    OpenCanceled,
    OpenTimedOut,
    OpenDetached,
    OpenSaturated,
    ExecRequestAccepted,
    ExecRequestRejected,
    ExecFinished(ExecSummary),
    RemoteEof,
    RemoteClose,
    LocalEofQueued,
    LocalEofFailed,
    LocalEofTimedOut,
    LocalCloseQueued,
    LocalCloseFailed,
    LocalCloseTimedOut,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct ChannelCounts {
    pub active_pty: usize,
    pub active_exec: usize,
    pub active_sftp: usize,
    pub background_in_use: usize,
    pub background_limit: usize,
    pub shared_sftp_intents: usize,
    pub pending_open_cleanup: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedSftpEviction {
    #[serde(rename = "idle_60s")]
    Idle60s,
    PermitYield,
    ChannelClosed,
    Timeout,
    IoError,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", content = "reason", rename_all = "snake_case")]
pub enum SharedSftpEvent {
    Created,
    Reused,
    Evicted(SharedSftpEviction),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum TimelineEvent {
    HostKey {
        algorithm: Option<AlgorithmName>,
        certificate: bool,
    },
    KexDone {
        peer: PeerIdentification,
        algorithms: NegotiatedAlgorithms,
        rekey: bool,
    },
    Channel {
        kind: Option<ChannelKind>,
        channel_id: Option<u32>,
        #[serde(flatten)]
        event: ChannelEvent,
    },
    Counts {
        #[serde(flatten)]
        counts: ChannelCounts,
    },
    SharedSftp {
        instance_id: u64,
        #[serde(flatten)]
        event: SharedSftpEvent,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct TimelineEntry {
    pub at_ms: u64,
    #[serde(flatten)]
    pub event: TimelineEvent,
}

#[derive(Clone, Debug, Serialize)]
pub struct TransportSnapshot {
    pub transport_id: u64,
    #[serde(flatten)]
    pub summary: DisconnectSummary,
    pub peer: Option<PeerIdentification>,
    pub algorithms: Option<NegotiatedAlgorithms>,
    pub tcp: TcpSnapshot,
    pub keepalive: KeepaliveConfig,
    pub channels: ChannelCounts,
    timeline: Vec<TimelineEntry>,
}

impl TransportSnapshot {
    pub fn new(
        transport_id: u64,
        summary: DisconnectSummary,
        peer: Option<PeerIdentification>,
        algorithms: Option<NegotiatedAlgorithms>,
        tcp: TcpSnapshot,
        keepalive: KeepaliveConfig,
        channels: ChannelCounts,
        mut timeline: Vec<TimelineEntry>,
    ) -> Self {
        let excess = timeline.len().saturating_sub(TRANSPORT_TIMELINE_CAPACITY);
        timeline.drain(..excess);
        Self {
            transport_id,
            summary,
            peer,
            algorithms,
            tcp,
            keepalive,
            channels,
            timeline,
        }
    }

    pub fn timeline(&self) -> &[TimelineEntry] {
        &self.timeline
    }
}

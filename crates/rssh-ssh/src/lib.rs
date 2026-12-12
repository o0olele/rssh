//! SSH connections, authentication, and channel management.

mod known_hosts;
mod session;

pub use known_hosts::{
    HostKeyInfo, HostKeyVerification, KnownHostKeyState, KnownHostsError, KnownHostsStore,
};
pub use russh::ChannelOpenFailure;
pub use session::{
    ConnectionPhase, DisconnectClass, DisconnectError, DisconnectSource, DisconnectSummary,
    ExecChannel, ExecExitSignal, ExecOptions, ExecOutput, ExecResult, ExecTerminalOutput,
    ExecTermination, HostKeyChallenge, HostKeyDecision, KeyboardInteractiveChallenge,
    KeyboardInteractivePrompt, RemoteDirEntry, RemoteDirListing, RemoteFileKind, RemoteFileStat,
    RemoteFs, RemoteTextFile, RemoteWriteResult, ResolvedAuth, SshChannel, SshClient, SshCommand,
    SshConnectConfig, SshError, SshEvent, SshSessionHandle, SshTransport, TransportDiagnostics,
    TransportId, spawn_ssh_session,
};

use std::sync::Arc;

/// Errors from opening or using an independent channel on an SSH transport.
#[derive(Clone, Debug, thiserror::Error)]
pub enum SshError {
    #[error("{0}")]
    TransportClosed(String),
    #[error("SSH server refused the session channel ({0:?})")]
    OpenRejected(russh::ChannelOpenFailure),
    #[error("SSH channel open cleanup is full")]
    OpenCleanupSaturated,
    #[error("SSH channel closed during {operation}")]
    ChannelClosed { operation: &'static str },
    #[error("SSH channel I/O failed during {operation}: {source}")]
    ChannelIo {
        operation: &'static str,
        #[source]
        source: Arc<russh::Error>,
    },
    #[error("SSH server rejected the exec request")]
    ExecRejected,
    #[error("SSH subsystem unavailable: {0}")]
    SubsystemUnavailable(&'static str),
    #[error("Timed out during SSH {operation}")]
    Timeout { operation: &'static str },
    #[error("SFTP operation failed: {0}")]
    Sftp(#[from] russh_sftp::client::error::Error),
    #[error("SFTP channel closed because its input queue filled up")]
    SftpBacklog,
    #[error("Remote file is not valid UTF-8: {0}")]
    InvalidText(#[from] std::str::Utf8Error),
    #[error("Invalid SSH operation argument: {0}")]
    InvalidInput(&'static str),
}

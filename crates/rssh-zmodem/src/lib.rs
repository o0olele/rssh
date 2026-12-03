//! ZMODEM byte-stream interception, async transfers, and reusable transfer state.

mod download;
mod engine;
mod progress;
mod stream;
mod wire;

pub use download::sanitize_filename;
pub use engine::{
    CancellationToken, TransferIo, TransferOutcome, run_zmodem_download,
    run_zmodem_download_with_selection, run_zmodem_upload, run_zmodem_upload_with_selection,
    validate_upload_size,
};
pub use progress::{
    ConflictAction, ConflictDecision, ConflictInfo, TransferDirection, TransferId,
    TransferProgress, TransferStatus,
};
pub use stream::{StreamDetector, StreamEvent, StreamMode, ZmodemInterceptor, ZmodemTrigger};

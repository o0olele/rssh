use std::fs;
use std::future::{Future, Ready, pending, ready};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use bytes::{Bytes, BytesMut};
use rssh_zmodem::{
    CancellationToken, ConflictAction, ConflictDecision, ConflictInfo, TransferDirection,
    TransferId, TransferIo, TransferOutcome, TransferProgress, TransferStatus, run_zmodem_download,
    run_zmodem_upload,
};
use tempfile::tempdir;

#[path = "support/sha256.rs"]
mod sha256;

const DEADLINE: Duration = Duration::from_secs(15);
const PROMPT: &[u8] = b"\r\nrssh$ ";
const LOCAL_CANCEL: &[u8] =
    b"\x18\x18\x18\x18\x18\x18\x18\x18\x08\x08\x08\x08\x08\x08\x08\x08\x08\x08";
// Independent ZBIN ZFILE/ZCRCW for legacy.txt (12 bytes), with CRC-16/XMODEM.
const LEGACY_OFFER: &[u8] = b"*\x18A\x04\0\0\0\0\x89\x06legacy.txt\x0012\0\x18kI\xef";

struct Endpoint {
    io: TransferIo,
    incoming: Sender<Bytes>,
    outgoing: Receiver<Bytes>,
    progress: Receiver<TransferProgress>,
}

fn endpoint(id: u64) -> Endpoint {
    let (incoming, wire_rx) = async_channel::unbounded();
    let (wire_tx, outgoing) = async_channel::unbounded();
    let (progress_tx, progress) = async_channel::unbounded();
    Endpoint {
        io: TransferIo {
            id: TransferId(id),
            wire_rx,
            wire_tx,
            cancel: CancellationToken::default(),
            progress_tx,
        },
        incoming,
        outgoing,
        progress,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseScript {
    Finish,
    CancelLocally,
    CancelRemotely,
}

struct Batch {
    upload: TransferOutcome,
    download: TransferOutcome,
    upload_terminal: Bytes,
    download_terminal: Bytes,
    received_headers: Vec<Bytes>,
    upload_progress: Vec<TransferProgress>,
    download_progress: Vec<TransferProgress>,
}

async fn transfer<Resolve, Decision>(
    files: Vec<PathBuf>,
    directory: &Path,
    resolve: Resolve,
    script: CloseScript,
) -> Batch
where
    Resolve: FnMut(ConflictInfo) -> Decision,
    Decision: Future<Output = ConflictDecision>,
{
    let upload = endpoint(1);
    let download = endpoint(2);
    let upload_inbox = upload.io.wire_rx.clone();
    let download_inbox = download.io.wire_rx.clone();
    let upload_cancel = upload.io.cancel.clone();
    let download_cancel = download.io.cancel.clone();

    let from_upload = async {
        while let Ok(frame) = upload.outgoing.recv().await {
            if frame.as_ref() == b"OO" {
                // Split OO and its immediately following flow control bytes.
                for part in [b"O".as_slice(), b"O\x11", b"\x93\r\nrssh$ "] {
                    send(&download.incoming, part);
                }
            } else if script != CloseScript::CancelRemotely || frame.as_ref() != LOCAL_CANCEL {
                send(&download.incoming, &frame);
            }
        }
    };
    let from_download = async {
        let mut first_acknowledged_block = false;
        let mut headers = Vec::new();
        while let Ok(frame) = download.outgoing.recv().await {
            headers.push(frame.clone());
            if script != CloseScript::Finish
                && !first_acknowledged_block
                && frame.starts_with(b"**\x18B03")
            {
                // Hold the first data ACK so the upload cannot complete before we cancel.
                first_acknowledged_block = true;
                match script {
                    CloseScript::CancelLocally => download_cancel.cancel(),
                    CloseScript::CancelRemotely => {
                        send(&download.incoming, b"\x18\x18");
                        send(&download.incoming, b"\x18\x18");
                        send(&download.incoming, b"\x18\r\nrssh$ ");
                    }
                    CloseScript::Finish => unreachable!(),
                }
            } else if frame.as_ref() == LOCAL_CANCEL {
                // A prompt arriving in the cancellation chunk survives termination.
                let mut with_prompt = BytesMut::from(LOCAL_CANCEL);
                with_prompt.extend_from_slice(PROMPT);
                send(&upload.incoming, &with_prompt);
            } else {
                send(&upload.incoming, &frame);
            }
        }
        headers
    };
    let receive = async {
        let outcome = run_zmodem_download(directory.to_path_buf(), download.io, resolve).await;
        if script == CloseScript::CancelRemotely {
            // Our synthetic peer signal models a sender that has already stopped.
            upload_cancel.cancel();
        }
        outcome
    };

    let (mut upload_outcome, mut download_outcome, (), received_headers) =
        tokio::time::timeout(DEADLINE, async {
            tokio::join!(
                run_zmodem_upload(files, upload.io),
                receive,
                from_upload,
                from_download,
            )
        })
        .await
        .expect("in-memory transfer did not terminate");
    let upload_terminal = terminal_output(&mut upload_outcome, &upload_inbox);
    let download_terminal = terminal_output(&mut download_outcome, &download_inbox);

    Batch {
        upload: upload_outcome,
        download: download_outcome,
        upload_terminal,
        download_terminal,
        received_headers,
        upload_progress: std::iter::from_fn(|| upload.progress.try_recv().ok()).collect(),
        download_progress: std::iter::from_fn(|| download.progress.try_recv().ok()).collect(),
    }
}

fn send(wire: &Sender<Bytes>, bytes: &[u8]) {
    wire.try_send(Bytes::copy_from_slice(bytes)).unwrap();
}

fn terminal_output(outcome: &mut TransferOutcome, incoming: &Receiver<Bytes>) -> Bytes {
    let mut output = BytesMut::from(outcome.terminal_bytes.as_ref());
    while let Ok(chunk) = incoming.try_recv() {
        output.extend_from_slice(&outcome.resume_terminal(&chunk));
    }
    output.freeze()
}

fn fixture(seed: u8, len: usize) -> Vec<u8> {
    let mut bytes: Vec<_> = (0..len)
        .map(|index| {
            (index as u8)
                .wrapping_mul(37)
                .rotate_left((index % 5) as u32)
                ^ seed
        })
        .collect();
    if len >= 32 {
        // The protocol must escape CAN runs in actual file data.
        bytes[..32].fill(0x18);
    }
    bytes
}

fn insert_file(directory: &Path, name: &str, contents: &[u8]) -> PathBuf {
    let path = directory.join(name);
    fs::write(&path, contents).unwrap();
    path
}

fn assert_file(path: &Path, expected: &[u8]) {
    let actual = fs::read(path).unwrap();
    assert_eq!(actual.len(), expected.len(), "{}", path.display());
    assert_eq!(sha256::digest(&actual), sha256::digest(expected));
}

fn unexpected_conflict(info: ConflictInfo) -> Ready<ConflictDecision> {
    panic!("unexpected conflict for {}", info.local_path.display());
}

fn assert_complete(batch: &Batch, files: &[&str]) {
    assert_eq!(batch.upload.status, TransferStatus::Completed);
    assert_eq!(batch.download.status, TransferStatus::Completed);
    assert_eq!(batch.download_terminal.as_ref(), PROMPT);
    let saved_names: Vec<_> = batch
        .download
        .saved_paths
        .iter()
        .map(|path| path.file_name().unwrap().to_str().unwrap())
        .collect();
    assert_eq!(saved_names, files);
    for (progress, id, direction) in [
        (
            &batch.upload_progress,
            TransferId(1),
            TransferDirection::Upload,
        ),
        (
            &batch.download_progress,
            TransferId(2),
            TransferDirection::Download,
        ),
    ] {
        let final_update = progress.last().expect("terminal progress event");
        assert_eq!(final_update.status, TransferStatus::Completed);
        assert_eq!(final_update.id, id);
        assert_eq!(final_update.direction, direction);
    }
}

#[tokio::test]
async fn single_file_preserves_sha256_and_returns_prompt_after_fragmented_oo() {
    let send_dir = tempdir().unwrap();
    let receive_dir = tempdir().unwrap();
    let data = fixture(11, 30_013);
    let source = insert_file(send_dir.path(), "one.bin", &data);

    let batch = transfer(
        vec![source],
        receive_dir.path(),
        unexpected_conflict,
        CloseScript::Finish,
    )
    .await;

    assert_complete(&batch, &["one.bin"]);
    assert!(batch.upload_terminal.is_empty());
    assert_file(&receive_dir.path().join("one.bin"), &data);
}

#[tokio::test]
async fn batch_preserves_sha256_for_three_files_including_an_empty_file() {
    let send_dir = tempdir().unwrap();
    let receive_dir = tempdir().unwrap();
    let files = [
        ("alpha.bin", fixture(21, 24_001)),
        ("empty.bin", Vec::new()),
        ("第三个.bin", fixture(23, 34_057)),
    ];
    let sources = files
        .iter()
        .map(|(name, data)| insert_file(send_dir.path(), name, data))
        .collect();

    let batch = transfer(
        sources,
        receive_dir.path(),
        unexpected_conflict,
        CloseScript::Finish,
    )
    .await;

    assert_complete(&batch, &["alpha.bin", "empty.bin", "第三个.bin"]);
    for (name, expected) in files {
        assert_file(&receive_dir.path().join(name), &expected);
    }
    assert!(
        batch
            .upload_progress
            .iter()
            .any(|progress| { progress.file_index == 3 && progress.total_files == Some(3) })
    );
}

async fn conflict_case(action: ConflictAction) {
    let send_dir = tempdir().unwrap();
    let receive_dir = tempdir().unwrap();
    let data = fixture(37, 48_913);
    let local = if action == ConflictAction::Resume {
        &data[..data.len() / 2]
    } else {
        b"original contents"
    };
    let first = insert_file(send_dir.path(), "collision.bin", &data);
    let last = insert_file(send_dir.path(), "next.bin", b"next in batch");
    let existing = insert_file(receive_dir.path(), "collision.bin", local);
    let mut resolver_calls = 0;

    let batch = transfer(
        vec![first, last],
        receive_dir.path(),
        |info| {
            resolver_calls += 1;
            assert_eq!(info.file_name, "collision.bin");
            assert_eq!(info.local_path.file_name(), existing.file_name());
            assert_eq!(info.local_size, local.len() as u64);
            assert_eq!(info.remote_size, Some(data.len() as u64));
            assert!(info.local_modified.is_some());
            assert_eq!(info.direction, TransferDirection::Download);
            ready(ConflictDecision {
                action,
                apply_to_all: false,
            })
        },
        CloseScript::Finish,
    )
    .await;

    assert_eq!(resolver_calls, 1);
    assert!(
        batch
            .download_progress
            .iter()
            .any(|progress| { progress.status == TransferStatus::AwaitingConflictDecision })
    );
    assert_file(&receive_dir.path().join("next.bin"), b"next in batch");
    match action {
        ConflictAction::Overwrite => {
            assert_complete(&batch, &["collision.bin", "next.bin"]);
            assert_file(&existing, &data);
        }
        ConflictAction::Rename => {
            assert_complete(&batch, &["collision (1).bin", "next.bin"]);
            assert_file(&existing, local);
            assert_file(&receive_dir.path().join("collision (1).bin"), &data);
        }
        ConflictAction::Skip => {
            assert_complete(&batch, &["next.bin"]);
            assert_file(&existing, local);
        }
        ConflictAction::Resume => {
            assert_complete(&batch, &["collision.bin", "next.bin"]);
            assert_file(&existing, &data);
            let encoded_offset: String = (local.len() as u32)
                .to_le_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert!(batch.received_headers.iter().any(|frame| {
                frame.starts_with(format!("**\x18B09{encoded_offset}").as_bytes())
            }));
        }
    }
    assert!(!receive_dir.path().join(".collision.bin.rssh-part").exists());
}

#[tokio::test]
async fn overwrite_conflicting_file_and_continue_batch() {
    conflict_case(ConflictAction::Overwrite).await;
}

#[tokio::test]
async fn rename_conflicting_file_and_continue_batch() {
    conflict_case(ConflictAction::Rename).await;
}

#[tokio::test]
async fn resume_from_existing_file_offset_and_continue_batch() {
    conflict_case(ConflictAction::Resume).await;
}

#[tokio::test]
async fn skip_conflicting_file_and_continue_batch() {
    conflict_case(ConflictAction::Skip).await;
}

#[tokio::test]
async fn apply_to_all_reuses_conflict_decision_for_the_batch() {
    let send_dir = tempdir().unwrap();
    let receive_dir = tempdir().unwrap();
    let alpha = fixture(41, 12_345);
    let beta = fixture(43, 23_456);
    let sources = vec![
        insert_file(send_dir.path(), "alpha.bin", &alpha),
        insert_file(send_dir.path(), "beta.bin", &beta),
    ];
    insert_file(receive_dir.path(), "alpha.bin", b"old alpha");
    insert_file(receive_dir.path(), "beta.bin", b"old beta");
    let mut calls = 0;

    let batch = transfer(
        sources,
        receive_dir.path(),
        |info| {
            calls += 1;
            assert_eq!(info.file_name, "alpha.bin");
            ready(ConflictDecision {
                action: ConflictAction::Rename,
                apply_to_all: true,
            })
        },
        CloseScript::Finish,
    )
    .await;

    assert_eq!(calls, 1);
    assert_complete(&batch, &["alpha (1).bin", "beta (1).bin"]);
    assert_file(&receive_dir.path().join("alpha.bin"), b"old alpha");
    assert_file(&receive_dir.path().join("beta.bin"), b"old beta");
    assert_file(&receive_dir.path().join("alpha (1).bin"), &alpha);
    assert_file(&receive_dir.path().join("beta (1).bin"), &beta);
}

async fn cancellation_case(script: CloseScript) {
    let send_dir = tempdir().unwrap();
    let receive_dir = tempdir().unwrap();
    let data = fixture(47, 512 * 1024);
    let source = insert_file(send_dir.path(), "large.bin", &data);
    let previous = b"original destination";
    if script == CloseScript::CancelLocally {
        insert_file(receive_dir.path(), "large.bin", previous);
    }

    let batch = transfer(
        vec![source.clone()],
        receive_dir.path(),
        |info| {
            assert!(script == CloseScript::CancelLocally);
            assert_eq!(info.local_size, previous.len() as u64);
            ready(ConflictDecision {
                action: ConflictAction::Overwrite,
                apply_to_all: false,
            })
        },
        script,
    )
    .await;

    assert_eq!(batch.upload.status, TransferStatus::Cancelled);
    assert_eq!(batch.download.status, TransferStatus::Cancelled);
    assert!(batch.download.saved_paths.is_empty());
    let partial = fs::read(receive_dir.path().join(".large.bin.rssh-part")).unwrap();
    assert!(!partial.is_empty());
    assert!(partial.len() < data.len());
    assert_eq!(partial, data[..partial.len()]);
    if script == CloseScript::CancelLocally {
        assert_file(&receive_dir.path().join("large.bin"), previous);
        assert!(
            batch
                .received_headers
                .iter()
                .any(|bytes| bytes.as_ref() == LOCAL_CANCEL)
        );
        assert_eq!(batch.upload_terminal.as_ref(), PROMPT);
    } else {
        assert!(!receive_dir.path().join("large.bin").exists());
        assert_eq!(batch.download_terminal.as_ref(), PROMPT);
        let resumed = transfer(
            vec![source],
            receive_dir.path(),
            |info| {
                assert_eq!(info.local_size, partial.len() as u64);
                ready(ConflictDecision {
                    action: ConflictAction::Resume,
                    apply_to_all: false,
                })
            },
            CloseScript::Finish,
        )
        .await;
        assert_complete(&resumed, &["large.bin"]);
        assert_file(&receive_dir.path().join("large.bin"), &data);
        assert!(!receive_dir.path().join(".large.bin.rssh-part").exists());
    }
}

#[tokio::test]
async fn local_cancellation_sends_standard_cancel_and_keeps_download_partial() {
    cancellation_case(CloseScript::CancelLocally).await;
}

#[tokio::test]
async fn remote_fragmented_bare_cancel_returns_prompt_and_keeps_download_partial() {
    cancellation_case(CloseScript::CancelRemotely).await;
}

#[tokio::test]
async fn peer_cancel_interrupts_a_pending_conflict_prompt() {
    let receive_dir = tempdir().unwrap();
    let existing = insert_file(receive_dir.path(), "legacy.txt", b"existing");
    let peer = endpoint(1);
    let (resolver_entered, resolver_started) = async_channel::bounded(1);
    let resolve = |info: ConflictInfo| {
        let resolver_entered = resolver_entered.clone();
        async move {
            assert_eq!(info.file_name, "legacy.txt");
            resolver_entered.try_send(()).unwrap();
            pending::<ConflictDecision>().await
        }
    };
    let play_frames = async {
        assert!(
            peer.outgoing
                .recv()
                .await
                .unwrap()
                .starts_with(b"**\x18B01")
        );
        send(&peer.incoming, LEGACY_OFFER);
        resolver_started.recv().await.unwrap();
        send(&peer.incoming, b"\x18\x18\x18\x18\x18\r\nrssh$ ");
    };

    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(
            run_zmodem_download(receive_dir.path().to_path_buf(), peer.io, resolve),
            play_frames,
        )
    })
    .await
    .expect("peer cancellation did not interrupt the conflict prompt");

    assert_eq!(outcome.status, TransferStatus::Cancelled);
    assert_eq!(outcome.terminal_bytes.as_ref(), PROMPT);
    assert!(outcome.saved_paths.is_empty());
    assert_file(&existing, b"existing");
    assert!(!receive_dir.path().join(".legacy.txt.rssh-part").exists());
}

#[tokio::test]
async fn upload_diagnoses_crc16_only_peer_before_sending_file() {
    let send_dir = tempdir().unwrap();
    let source = insert_file(send_dir.path(), "test.bin", b"payload");
    let peer = endpoint(1);
    // ZRINIT with CANFDX only, CRC-16/XMODEM of [1, 0, 0, 0, 1] == 0xba70.
    send(&peer.incoming, b"**\x18B0100000001ba70\r\n\x11");

    let result = tokio::time::timeout(DEADLINE, run_zmodem_upload(vec![source], peer.io))
        .await
        .expect("upload did not diagnose the legacy peer");

    let TransferStatus::Failed(message) = result.status else {
        panic!("expected a CRC capability error, got {:?}", result.status);
    };
    assert!(message.contains("CRC16"), "{message}");
    assert!(message.contains("CANFC32"), "{message}");
    assert!(
        !std::iter::from_fn(|| peer.outgoing.try_recv().ok())
            .any(|frame| frame.starts_with(b"*\x18C\x04"))
    );
}

#[tokio::test]
async fn download_accepts_crc16_file_frames_from_an_older_sender() {
    const DATA: &[u8] = b"legacy CRC16";
    // ZBIN ZDATA/ZCRCE/ZEOF frames and an ordinary ZHEX ZFIN reply.
    const CONTENTS: &[u8] =
        b"*\x18A\x0a\0\0\0\0F\xaelegacy CRC16\x18h\xc5\xd5*\x18A\x0b\x0c\0\0\0\xa3\xcd";
    const FINISH: &[u8] = b"**\x18B0800000000022d\r\n";

    let receive_dir = tempdir().unwrap();
    let peer = endpoint(1);
    let play_frames = async {
        assert!(
            peer.outgoing
                .recv()
                .await
                .unwrap()
                .starts_with(b"**\x18B01")
        );
        for byte in LEGACY_OFFER {
            send(&peer.incoming, &[*byte]);
        }
        assert!(
            peer.outgoing
                .recv()
                .await
                .unwrap()
                .starts_with(b"**\x18B09")
        );
        for byte in CONTENTS {
            send(&peer.incoming, &[*byte]);
        }
        assert!(
            peer.outgoing
                .recv()
                .await
                .unwrap()
                .starts_with(b"**\x18B01")
        );
        send(&peer.incoming, FINISH);
        assert!(
            peer.outgoing
                .recv()
                .await
                .unwrap()
                .starts_with(b"**\x18B08")
        );
        send(&peer.incoming, b"OO\r\nrssh$ ");
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(
            run_zmodem_download(
                receive_dir.path().to_path_buf(),
                peer.io,
                unexpected_conflict
            ),
            play_frames,
        )
    })
    .await
    .expect("scripted CRC16 peer did not finish");

    assert_eq!(outcome.status, TransferStatus::Completed);
    assert_eq!(outcome.terminal_bytes.as_ref(), PROMPT);
    assert_file(&receive_dir.path().join("legacy.txt"), DATA);
}

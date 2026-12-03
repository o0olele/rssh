use std::{future::Future, time::Duration};

use async_channel::{Receiver, Sender};
use bytes::{Buf, Bytes, BytesMut};
use thiserror::Error;

use crate::CancellationToken;

const CAN: u8 = 0x18;
const BS: u8 = 0x08;
const CANCEL_LEN: usize = 5;
const MAX_PAUSED_INPUT: usize = 256 * 1024;
const CLOSE_WAIT: Duration = Duration::from_millis(300);
const RESPONSE_WAIT: Duration = Duration::from_secs(5);

pub(crate) const LOCAL_CANCEL: [u8; 18] = [
    CAN, CAN, CAN, CAN, CAN, CAN, CAN, CAN, BS, BS, BS, BS, BS, BS, BS, BS, BS, BS,
];

#[derive(Debug, Error)]
pub(crate) enum TransferError {
    #[error("transfer cancelled locally")]
    LocalCancel,
    #[error("transfer cancelled by the peer")]
    PeerCancel,
    #[error("ZMODEM transport closed")]
    WireClosed,
    #[error("ZMODEM peer stopped responding")]
    PeerTimeout,
    #[error("ZMODEM transport blocked while sending")]
    WriteTimeout,
    #[error("ZMODEM peer sent too much data while waiting for a local decision or write")]
    InputOverflow,
    #[error(
        "ZMODEM peer does not advertise CANFC32 and may only support CRC16. zmodem2 0.7.3 requires CRC-32 when sending files"
    )]
    Crc16OnlyPeer,
    #[error("ZMODEM protocol error: {0}")]
    Protocol(#[from] zmodem2::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Invalid(String),
}

pub(crate) struct Wire {
    rx: Receiver<Bytes>,
    tx: Sender<Bytes>,
    cancel: CancellationToken,
    pending: BytesMut,
    trailing_can: usize,
    cancel_at: Option<usize>,
    retries: u8,
}

impl Wire {
    pub(crate) fn new(rx: Receiver<Bytes>, tx: Sender<Bytes>, cancel: CancellationToken) -> Self {
        Self {
            rx,
            tx,
            cancel,
            pending: BytesMut::new(),
            trailing_can: 0,
            cancel_at: None,
            retries: 0,
        }
    }

    pub(crate) fn check_cancel(&self) -> Result<(), TransferError> {
        if self.cancel.is_cancelled() {
            return Err(TransferError::LocalCancel);
        }
        if self.cancel_at == Some(0) {
            return Err(TransferError::PeerCancel);
        }
        Ok(())
    }

    pub(crate) fn input(&self) -> &[u8] {
        let end = self
            .cancel_at
            .unwrap_or(self.pending.len() - self.trailing_can);
        &self.pending[..end]
    }

    pub(crate) fn advance(&mut self, bytes: usize) {
        self.pending.advance(bytes);
        if let Some(at) = &mut self.cancel_at {
            *at -= bytes;
        }
    }

    fn append(&mut self, incoming: &[u8]) {
        if self.cancel_at.is_none() {
            for (index, &byte) in incoming.iter().enumerate() {
                self.trailing_can = if byte == CAN {
                    self.trailing_can + 1
                } else {
                    0
                };
                if self.trailing_can == CANCEL_LEN {
                    self.cancel_at = Some(self.pending.len() + index + 1 - CANCEL_LEN);
                    break;
                }
            }
        }
        self.pending.extend_from_slice(incoming);
    }

    /// False asks the protocol state machine to perform its timeout retry.
    pub(crate) async fn read(&mut self) -> Result<bool, TransferError> {
        let received = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(TransferError::LocalCancel),
            result = tokio::time::timeout(RESPONSE_WAIT, self.rx.recv()) => result,
        };
        match received {
            Ok(Ok(bytes)) => {
                self.append(&bytes);
                if !bytes.is_empty() {
                    self.retries = 0;
                }
                Ok(true)
            }
            Ok(Err(_)) => Err(TransferError::WireClosed),
            Err(_) if self.retries < 2 => {
                self.retries += 1;
                Ok(false)
            }
            Err(_) => Err(TransferError::PeerTimeout),
        }
    }

    pub(crate) async fn write(&mut self, bytes: &[u8]) -> Result<usize, TransferError> {
        let tx = self.tx.clone();
        let bytes = Bytes::copy_from_slice(bytes);
        let count = bytes.len();
        self.await_operation(async move {
            tokio::time::timeout(RESPONSE_WAIT, tx.send(bytes))
                .await
                .map_err(|_| TransferError::WriteTimeout)?
                .map_err(|_| TransferError::WireClosed)
        })
        .await??;
        Ok(count)
    }

    /// The peer can cancel while the UI or a backpressured wire write is waiting.
    pub(crate) async fn await_operation<T>(
        &mut self,
        operation: impl Future<Output = T>,
    ) -> Result<T, TransferError> {
        tokio::pin!(operation);
        loop {
            self.check_cancel()?;
            if self.cancel_at.is_some() {
                return Err(TransferError::PeerCancel);
            }
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Err(TransferError::LocalCancel),
                value = &mut operation => return Ok(value),
                incoming = self.rx.recv() => {
                    let incoming = incoming.map_err(|_| TransferError::WireClosed)?;
                    self.append(&incoming);
                    if self.pending.len() > MAX_PAUSED_INPUT {
                        return Err(TransferError::InputOverflow);
                    }
                }
            }
        }
    }

    pub(crate) async fn send_cancel(&self) {
        let _ =
            tokio::time::timeout(CLOSE_WAIT, self.tx.send(Bytes::from_static(&LOCAL_CANCEL))).await;
    }

    pub(crate) async fn finish(&mut self, expect_oo: bool) -> (TerminalTail, Bytes) {
        let mut tail = TerminalTail::Fin { line: 0, expect_oo };
        let mut terminal = BytesMut::new();
        tail.extend(&mut terminal, &self.pending.split());
        let deadline = tokio::time::Instant::now() + CLOSE_WAIT;
        while expect_oo && matches!(tail, TerminalTail::Fin { .. } | TerminalTail::FirstO) {
            match tokio::time::timeout_at(deadline, self.rx.recv()).await {
                Ok(Ok(next)) => tail.extend(&mut terminal, &next),
                Ok(Err(_)) => {
                    terminal.extend_from_slice(tail.flush());
                    break;
                }
                Err(_) => break,
            }
        }
        (tail, terminal.freeze())
    }

    pub(crate) fn cancelled(&mut self, by_peer: bool) -> (TerminalTail, Bytes) {
        // An interrupted readiness check may leave the detected header and
        // peer's cancel response in the transport queue instead of pending.
        while self.pending.len() < MAX_PAUSED_INPUT {
            let Ok(incoming) = self.rx.try_recv() else {
                break;
            };
            self.append(&incoming);
        }
        if let Some(at) = self.cancel_at {
            self.pending.advance(at + CANCEL_LEN);
            let mut tail = TerminalTail::CancelSuffix {
                cans: 5,
                backspaces: 10,
            };
            let terminal = tail.filter(&self.pending.split());
            return (tail, terminal);
        }
        if by_peer {
            // A framed ZCAN/ZABORT may leave the hex line trailer unread.
            let mut tail = TerminalTail::Fin {
                line: 0,
                expect_oo: false,
            };
            let terminal = tail.filter(&self.pending.split());
            return (tail, terminal);
        }
        // Other buffered data belongs to the interrupted frame. Recognize a
        // remote cancel response if it arrives after the transport is released.
        (TerminalTail::CancelPrefix(0), Bytes::new())
    }
}

#[derive(Debug, Default)]
pub(crate) enum TerminalTail {
    #[default]
    Plain,
    Fin {
        line: u8,
        expect_oo: bool,
    },
    FirstO,
    Flow,
    CancelPrefix(u8),
    CancelSuffix {
        cans: u8,
        backspaces: u8,
    },
}

impl TerminalTail {
    pub(crate) fn filter(&mut self, bytes: &[u8]) -> Bytes {
        let mut terminal = BytesMut::new();
        self.extend(&mut terminal, bytes);
        terminal.freeze()
    }

    fn extend(&mut self, terminal: &mut BytesMut, bytes: &[u8]) {
        for (index, &byte) in bytes.iter().enumerate() {
            match self {
                Self::Plain => {
                    terminal.extend_from_slice(&bytes[index..]);
                    break;
                }
                Self::Fin { line, expect_oo } => match byte {
                    b'\r' | 0x8d if *line == 0 => *line = 1,
                    b'\n' | 0x8a if *line < 2 => *line = 2,
                    0x11 | 0x13 | 0x91 | 0x93 => *line = 2,
                    b'O' if *expect_oo => *self = Self::FirstO,
                    _ => {
                        *self = Self::Plain;
                        terminal.extend_from_slice(&bytes[index..]);
                        break;
                    }
                },
                Self::FirstO if byte == b'O' => *self = Self::Flow,
                Self::FirstO => {
                    *self = Self::Plain;
                    terminal.extend_from_slice(b"O");
                    terminal.extend_from_slice(&bytes[index..]);
                    break;
                }
                Self::Flow if matches!(byte, 0x11 | 0x13 | 0x91 | 0x93) => {}
                Self::CancelPrefix(count) if byte == CAN => {
                    *count += 1;
                    if *count == CANCEL_LEN as u8 {
                        *self = Self::CancelSuffix {
                            cans: 5,
                            backspaces: 10,
                        };
                    }
                }
                Self::CancelPrefix(count) => {
                    terminal.extend_from_slice(&[CAN; CANCEL_LEN][..usize::from(*count)]);
                    *self = Self::Plain;
                    terminal.extend_from_slice(&bytes[index..]);
                    break;
                }
                Self::CancelSuffix { cans, .. } if byte == CAN && *cans > 0 => *cans -= 1,
                Self::CancelSuffix { cans, backspaces } if byte == BS && *backspaces > 0 => {
                    *cans = 0;
                    *backspaces -= 1;
                    if *backspaces == 0 {
                        *self = Self::Plain;
                    }
                }
                _ => {
                    *self = Self::Plain;
                    terminal.extend_from_slice(&bytes[index..]);
                    break;
                }
            }
        }
    }

    pub(crate) fn flush(&mut self) -> &'static [u8] {
        match std::mem::take(self) {
            Self::FirstO => b"O",
            Self::CancelPrefix(count) => &[CAN; CANCEL_LEN][..usize::from(count)],
            _ => &[],
        }
    }
}

/// Observe the same incoming headers as Sender after it validates their CRC.
/// Its public API does not expose the peer flags and its ZFILE/ZDATA writers
/// always emit CRC-32. Receiver independently accepts CRC-16 and CRC-32.
#[derive(Default)]
pub(crate) struct ReceiverCaps {
    padded: bool,
    encoding_pending: bool,
    encoding: u8,
    escaped: bool,
    len: usize,
    bytes: [u8; 14],
}

impl ReceiverCaps {
    pub(crate) fn inspect(&mut self, consumed: &[u8]) -> Result<(), TransferError> {
        for &byte in consumed {
            if self.encoding_pending {
                self.encoding = byte;
                self.encoding_pending = false;
                continue;
            }
            let needed = match self.encoding {
                b'A' => 7,
                b'B' => 14,
                b'C' => 9,
                _ => {
                    self.encoding_pending = self.padded && byte == CAN;
                    self.padded = byte == b'*';
                    continue;
                }
            };
            let value = if self.escaped {
                self.escaped = false;
                match byte {
                    0x6c => 0x7f,
                    0x6d => 0xff,
                    b if b & 0x60 == 0x40 => b ^ 0x40,
                    b => b,
                }
            } else if byte == CAN {
                self.escaped = true;
                continue;
            } else {
                byte
            };
            self.bytes[self.len] = value;
            self.len += 1;
            if self.len == needed {
                let (frame, flags) = if self.encoding == b'B' {
                    (hex_byte(&self.bytes[..2]), hex_byte(&self.bytes[8..10]))
                } else {
                    (Some(self.bytes[0]), Some(self.bytes[4]))
                };
                self.len = 0;
                self.encoding = 0;
                if frame == Some(1) && flags.is_some_and(|value| value & 0x20 == 0) {
                    return Err(TransferError::Crc16OnlyPeer);
                }
            }
        }
        Ok(())
    }
}

fn hex_byte(pair: &[u8]) -> Option<u8> {
    let high = char::from(pair[0]).to_digit(16)? as u8;
    let low = char::from(pair[1]).to_digit(16)? as u8;
    Some((high << 4) | low)
}

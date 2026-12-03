const SEND_PREFIX: &[u8] = b"**\x18B00";
const RECEIVE_PREFIX: &[u8] = b"**\x18B01";
const CAN: u8 = 0x18;
const BACKSPACE: u8 = 0x08;
const CANCEL_PREFIX: &[u8] = &[CAN; 5];

/// The remote command that initiated a ZMODEM session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ZmodemTrigger {
    /// The remote runs `sz`, so the local engine receives files.
    RemoteSend,
    /// The remote runs `rz`, so the local engine sends files.
    RemoteReceive,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StreamMode {
    #[default]
    PassThrough,
    Active(ZmodemTrigger),
}

/// Ordered outputs from the channel interceptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StreamEvent {
    Terminal(Vec<u8>),
    Started(ZmodemTrigger),
    Protocol(Vec<u8>),
    /// Five consecutive CAN bytes were consumed in pass-through mode.
    Cancelled,
    /// A cancellation sequence continued to ten CAN and ten backspace bytes.
    ModemClose,
}

/// Splits a channel into terminal and ZMODEM bytes across arbitrary chunk boundaries.
/// Once taken over, the engine receives the wire unchanged and owns protocol framing.
#[derive(Debug, Default)]
pub struct StreamDetector {
    mode: StreamMode,
    pending: Vec<u8>,
    cancel_tail: Option<CancelTail>,
}

pub type ZmodemInterceptor = StreamDetector;

impl StreamDetector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mode(&self) -> StreamMode {
        self.mode
    }

    /// Command to send while the detector waits for the remote receive handshake.
    pub const fn manual_upload_command() -> &'static [u8] {
        b"rz\r"
    }

    /// Command to send while the detector waits for the remote send handshake.
    pub const fn manual_download_command() -> &'static [u8] {
        b"sz\r"
    }

    /// Takes over the wire explicitly and returns any held bytes for the terminal.
    pub fn activate(&mut self, trigger: ZmodemTrigger) -> Vec<u8> {
        self.mode = StreamMode::Active(trigger);
        self.cancel_tail = None;
        self.flush_terminal()
    }

    /// Resumes terminal scan after the engine finishes processing the protocol tail.
    pub fn restore_pass_through(&mut self) {
        self.mode = StreamMode::PassThrough;
        self.cancel_tail = None;
    }

    /// Resumes terminal scan after the engine consumed exactly five remote CAN bytes.
    /// Push any remaining channel bytes through this detector to consume the cancel tail.
    pub fn restore_after_cancel(&mut self) {
        self.mode = StreamMode::PassThrough;
        self.cancel_tail = Some(CancelTail::default());
    }

    /// Releases a held literal prefix when the input closes or routing changes.
    pub fn flush_terminal(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<StreamEvent> {
        if bytes.is_empty() {
            return Vec::new();
        }
        if matches!(self.mode, StreamMode::Active(_)) {
            return vec![StreamEvent::Protocol(bytes.to_vec())];
        }

        let mut events = Vec::new();
        let mut terminal = Vec::new();
        for (index, &byte) in bytes.iter().enumerate() {
            if let Some(tail) = &mut self.cancel_tail {
                match tail.consume(byte) {
                    TailByte::Consumed => continue,
                    TailByte::Closed => {
                        self.cancel_tail = None;
                        events.push(StreamEvent::ModemClose);
                        continue;
                    }
                    TailByte::Other => self.cancel_tail = None,
                }
            }

            if self.pending.is_empty() && byte != b'*' && byte != CAN {
                terminal.push(byte);
                continue;
            }

            self.pending.push(byte);
            while !SEND_PREFIX.starts_with(&self.pending)
                && !RECEIVE_PREFIX.starts_with(&self.pending)
                && !CANCEL_PREFIX.starts_with(&self.pending)
            {
                terminal.push(self.pending.remove(0));
            }

            if self.pending == CANCEL_PREFIX {
                self.pending.clear();
                self.cancel_tail = Some(CancelTail::default());
                emit_terminal(&mut events, &mut terminal);
                events.push(StreamEvent::Cancelled);
                continue;
            }

            let trigger = match self.pending.as_slice() {
                SEND_PREFIX => ZmodemTrigger::RemoteSend,
                RECEIVE_PREFIX => ZmodemTrigger::RemoteReceive,
                _ => continue,
            };

            self.mode = StreamMode::Active(trigger);
            emit_terminal(&mut events, &mut terminal);
            events.push(StreamEvent::Started(trigger));
            let mut protocol = std::mem::take(&mut self.pending);
            protocol.extend_from_slice(&bytes[index + 1..]);
            events.push(StreamEvent::Protocol(protocol));
            return events;
        }
        emit_terminal(&mut events, &mut terminal);
        events
    }
}

fn emit_terminal(events: &mut Vec<StreamEvent>, terminal: &mut Vec<u8>) {
    if !terminal.is_empty() {
        events.push(StreamEvent::Terminal(std::mem::take(terminal)));
    }
}

#[derive(Debug)]
struct CancelTail {
    cans: u8,
    backspaces: u8,
}

impl Default for CancelTail {
    fn default() -> Self {
        Self {
            cans: CANCEL_PREFIX.len() as u8,
            backspaces: 0,
        }
    }
}

impl CancelTail {
    fn consume(&mut self, byte: u8) -> TailByte {
        if byte == CAN && self.backspaces == 0 {
            self.cans = self.cans.saturating_add(1);
            return TailByte::Consumed;
        }
        if byte == BACKSPACE && self.backspaces < 10 {
            self.backspaces += 1;
            if self.backspaces == 10 && self.cans == 10 {
                return TailByte::Closed;
            }
            return TailByte::Consumed;
        }
        TailByte::Other
    }
}

enum TailByte {
    Consumed,
    Closed,
    Other,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triggers_both_directions_one_byte_at_a_time() {
        for (prefix, trigger) in [
            (SEND_PREFIX, ZmodemTrigger::RemoteSend),
            (RECEIVE_PREFIX, ZmodemTrigger::RemoteReceive),
        ] {
            let mut detector = StreamDetector::new();
            for &byte in &prefix[..prefix.len() - 1] {
                assert!(detector.push(&[byte]).is_empty());
                assert_eq!(detector.mode(), StreamMode::PassThrough);
            }
            assert_eq!(
                detector.push(&prefix[prefix.len() - 1..]),
                [
                    StreamEvent::Started(trigger),
                    StreamEvent::Protocol(prefix.to_vec()),
                ]
            );
            assert_eq!(detector.mode(), StreamMode::Active(trigger));
        }
    }

    #[test]
    fn splits_terminal_and_protocol_at_every_chunk_boundary() {
        for (prefix, trigger) in [
            (SEND_PREFIX, ZmodemTrigger::RemoteSend),
            (RECEIVE_PREFIX, ZmodemTrigger::RemoteReceive),
        ] {
            let terminal = b"ordinary **output*";
            let protocol = [prefix, b"hello\x18\x18\x18\x18\x18world"].concat();
            let incoming = [terminal.as_slice(), &protocol].concat();
            for split in 0..=incoming.len() {
                let mut detector = StreamDetector::new();
                let mut events = detector.push(&incoming[..split]);
                events.extend(detector.push(&incoming[split..]));
                let mut rendered = Vec::new();
                let mut wire = Vec::new();
                let mut started = false;
                for event in events {
                    match event {
                        StreamEvent::Terminal(bytes) if !started => rendered.extend(bytes),
                        StreamEvent::Started(found) if !started => {
                            assert_eq!(found, trigger);
                            started = true;
                        }
                        StreamEvent::Protocol(bytes) if started => wire.extend(bytes),
                        event => panic!("unexpected event at {split}: {event:?}"),
                    }
                }
                assert!(started);
                assert_eq!(rendered, terminal);
                assert_eq!(wire, protocol);
            }
        }
    }

    #[test]
    fn releases_failed_and_incomplete_prefixes_as_terminal_bytes() {
        let mut detector = StreamDetector::new();
        assert_eq!(
            detector.push(b"**\x18B09*literal \x18\x18text**"),
            [StreamEvent::Terminal(
                b"**\x18B09*literal \x18\x18text".to_vec()
            )]
        );
        assert_eq!(detector.flush_terminal(), b"**");
    }

    #[test]
    fn reports_bare_cancel_at_the_fifth_byte_and_keeps_prompt() {
        let mut detector = StreamDetector::new();
        assert_eq!(
            detector.push(b"text\x18\x18"),
            [StreamEvent::Terminal(b"text".to_vec())]
        );
        assert!(detector.push(&[CAN; 2]).is_empty());
        assert_eq!(
            detector.push(b"\x18prompt$ "),
            [
                StreamEvent::Cancelled,
                StreamEvent::Terminal(b"prompt$ ".to_vec())
            ]
        );
    }

    #[test]
    fn recognizes_modem_close_across_single_byte_chunks() {
        let mut detector = StreamDetector::new();
        let events: Vec<_> = [CAN; 10]
            .into_iter()
            .chain([BACKSPACE; 10])
            .flat_map(|byte| detector.push(&[byte]))
            .collect();
        assert_eq!(events, [StreamEvent::Cancelled, StreamEvent::ModemClose]);
        assert_eq!(
            detector.push(b"\x08prompt$ "),
            [StreamEvent::Terminal(b"\x08prompt$ ".to_vec())]
        );
    }

    #[test]
    fn manual_commands_leave_echo_visible_and_allow_explicit_takeover() {
        let mut detector = StreamDetector::new();
        assert_eq!(StreamDetector::manual_upload_command(), b"rz\r");
        assert_eq!(StreamDetector::manual_download_command(), b"sz\r");
        assert_eq!(
            detector.push(b"rz\r\n**"),
            [StreamEvent::Terminal(b"rz\r\n".to_vec())]
        );
        assert_eq!(detector.activate(ZmodemTrigger::RemoteReceive), b"**");
        assert_eq!(detector.push(b"x"), [StreamEvent::Protocol(b"x".to_vec())]);
        detector.restore_after_cancel();
        assert!(detector.push(&[CAN; 3]).is_empty());
        assert!(detector.push(&[BACKSPACE; 10]).is_empty());
        assert_eq!(
            detector.push(b"shell$ "),
            [StreamEvent::Terminal(b"shell$ ".to_vec())]
        );
        detector.activate(ZmodemTrigger::RemoteSend);
        detector.restore_pass_through();
        assert_eq!(detector.mode(), StreamMode::PassThrough);
    }
}

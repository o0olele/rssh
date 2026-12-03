use gpui_kit::{Keystroke, Modifiers};

const ESC: u8 = b'\x1b';

/// Encodes a GPUI keystroke while reserving the RSSH application shortcuts.
///
/// When a view installs a GPUI input handler, send the committed UTF-8 from
/// `replace_text_in_range` to the PTY. Let GPUI handle key-down events for text
/// that the input handler will commit, including in-progress IME composition.
pub fn encode_keystroke(keystroke: &Keystroke, app_cursor: bool) -> Option<Vec<u8>> {
    if is_application_shortcut(keystroke) {
        return None;
    }

    encode_terminal_keystroke(keystroke, app_cursor)
}

/// Encodes a keystroke after the caller has dispatched its application shortcuts.
pub fn encode_terminal_keystroke(keystroke: &Keystroke, app_cursor: bool) -> Option<Vec<u8>> {
    let key = keystroke.key.as_str();
    let modifiers = keystroke.modifiers;
    if modifiers.platform {
        return None;
    }

    let modifier_code = xterm_modifier(modifiers);
    let cursor_key = match key {
        "up" => Some('A'),
        "down" => Some('B'),
        "right" => Some('C'),
        "left" => Some('D'),
        "home" => Some('H'),
        "end" => Some('F'),
        _ => None,
    };
    if let Some(final_byte) = cursor_key {
        return Some(encode_letter_key(final_byte, modifier_code, app_cursor));
    }

    let function_key = match key {
        "f1" => Some('P'),
        "f2" => Some('Q'),
        "f3" => Some('R'),
        "f4" => Some('S'),
        _ => None,
    };
    if let Some(final_byte) = function_key {
        return Some(encode_letter_key(final_byte, modifier_code, true));
    }

    let tilde_key = match key {
        "insert" => Some(2),
        "delete" => Some(3),
        "pageup" => Some(5),
        "pagedown" => Some(6),
        "f5" => Some(15),
        "f6" => Some(17),
        "f7" => Some(18),
        "f8" => Some(19),
        "f9" => Some(20),
        "f10" => Some(21),
        "f11" => Some(23),
        "f12" => Some(24),
        _ => None,
    };
    if let Some(code) = tilde_key {
        return Some(if modifier_code == 1 {
            format!("\x1b[{code}~").into_bytes()
        } else {
            format!("\x1b[{code};{modifier_code}~").into_bytes()
        });
    }

    let control_key: &[u8] = match key {
        "enter" => b"\r",
        "backspace" => b"\x7f",
        "tab" if modifiers.shift => b"\x1b[Z",
        "tab" => b"\t",
        "escape" => b"\x1b",
        _ => return encode_printable_key(keystroke),
    };
    Some(with_alt_prefix(control_key, modifiers.alt))
}

fn is_application_shortcut(keystroke: &Keystroke) -> bool {
    let modifiers = keystroke.modifiers;
    if modifiers.platform || modifiers.function {
        return false;
    }

    let key = keystroke.key.as_str();
    match (modifiers.control, modifiers.alt, modifiers.shift) {
        (true, false, false) => matches!(
            key,
            "b" | "f"
                | "k"
                | "w"
                | "tab"
                | "="
                | "+"
                | "-"
                | "0"
                | "1"
                | "2"
                | "3"
                | "4"
                | "5"
                | "6"
                | "7"
                | "8"
                | "9"
        ),
        (true, false, true) => matches!(
            key,
            "c" | "d" | "e" | "f" | "n" | "p" | "t" | "u" | "v" | "y" | "tab" | "=" | "+"
        ),
        (false, true, false) => matches!(key, "up" | "down" | "right" | "left"),
        _ => false,
    }
}

fn xterm_modifier(modifiers: Modifiers) -> u8 {
    1 + u8::from(modifiers.shift) + 2 * u8::from(modifiers.alt) + 4 * u8::from(modifiers.control)
}

fn encode_letter_key(final_byte: char, modifier_code: u8, ss3: bool) -> Vec<u8> {
    if modifier_code == 1 {
        let introducer = if ss3 { b'O' } else { b'[' };
        vec![ESC, introducer, final_byte as u8]
    } else {
        format!("\x1b[1;{modifier_code}{final_byte}").into_bytes()
    }
}

fn encode_printable_key(keystroke: &Keystroke) -> Option<Vec<u8>> {
    let modifiers = keystroke.modifiers;
    let key = keystroke.key.as_str();
    let text = keystroke
        .key_char
        .as_deref()
        .filter(|text| !text.is_empty() && text.chars().all(|ch| !ch.is_control()));

    if modifiers.control {
        // Windows reports a printable AltGr character with both Ctrl and Alt set.
        if modifiers.alt
            && let Some(text) = text
        {
            return Some(text.as_bytes().to_vec());
        }

        let byte = control_byte(key, modifiers.shift)?;
        return Some(with_alt_prefix(&[byte], modifiers.alt));
    }

    if let Some(text) = text {
        return Some(with_alt_prefix(text.as_bytes(), modifiers.alt));
    }

    if key == "space" {
        return Some(with_alt_prefix(b" ", modifiers.alt));
    }

    let mut chars = key.chars();
    let ch = chars.next()?;
    if ch.is_control() || chars.next().is_some() {
        return None;
    }
    if modifiers.shift && ch.is_ascii_lowercase() {
        return Some(with_alt_prefix(
            &[ch.to_ascii_uppercase() as u8],
            modifiers.alt,
        ));
    }

    Some(with_alt_prefix(key.as_bytes(), modifiers.alt))
}

fn control_byte(key: &str, shift: bool) -> Option<u8> {
    match key.as_bytes() {
        [byte @ (b'@'..=b'_' | b'a'..=b'z')] => Some(byte & 0x1f),
        [b' '] | b"space" => Some(0),
        [b'2'] if shift => Some(0),
        [b'6'] if shift => Some(0x1e),
        [b'-'] if shift => Some(0x1f),
        [b'/'] if shift => Some(0x7f),
        [b'?'] => Some(0x7f),
        _ => None,
    }
}

fn with_alt_prefix(bytes: &[u8], alt: bool) -> Vec<u8> {
    if !alt {
        return bytes.to_vec();
    }

    let mut encoded = Vec::with_capacity(bytes.len() + 1);
    encoded.push(ESC);
    encoded.extend_from_slice(bytes);
    encoded
}

/// Normalizes line endings for PTY input and applies the bracketed-paste delimiters.
pub fn format_paste(text: &str, bracketed_paste: bool) -> Vec<u8> {
    const START: &[u8] = b"\x1b[200~";
    const END: &[u8] = b"\x1b[201~";

    let delimiter_length = if bracketed_paste {
        START.len() + END.len()
    } else {
        0
    };
    let mut encoded = Vec::with_capacity(text.len() + delimiter_length);
    if bracketed_paste {
        encoded.extend_from_slice(START);
    }

    let mut bytes = text.bytes().peekable();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\r' => {
                bytes.next_if_eq(&b'\n');
                encoded.push(b'\r');
            }
            b'\n' => encoded.push(b'\r'),
            _ => encoded.push(byte),
        }
    }

    if bracketed_paste {
        encoded.extend_from_slice(END);
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::{encode_keystroke, encode_terminal_keystroke, format_paste};
    use gpui_kit::Keystroke;

    fn assert_key(key: &'static str, app_cursor: bool, expected: &[u8]) {
        let keystroke = Keystroke::parse(key).unwrap();
        assert_eq!(
            encode_keystroke(&keystroke, app_cursor).as_deref(),
            Some(expected),
            "{key}"
        );
    }

    #[test]
    fn encodes_cursor_keys_and_xterm_modifiers() {
        for (key, normal, application) in [
            ("up", b"\x1b[A", b"\x1bOA"),
            ("down", b"\x1b[B", b"\x1bOB"),
            ("right", b"\x1b[C", b"\x1bOC"),
            ("left", b"\x1b[D", b"\x1bOD"),
            ("home", b"\x1b[H", b"\x1bOH"),
            ("end", b"\x1b[F", b"\x1bOF"),
        ] {
            assert_key(key, false, normal);
            assert_key(key, true, application);
        }
        assert_key("ctrl-left", false, b"\x1b[1;5D");
        assert_key("shift-up", true, b"\x1b[1;2A");
        assert_key("ctrl-alt-shift-right", true, b"\x1b[1;8C");
    }

    #[test]
    fn encodes_navigation_and_function_keys() {
        let cases: &[(&str, &[u8])] = &[
            ("insert", b"\x1b[2~"),
            ("delete", b"\x1b[3~"),
            ("pageup", b"\x1b[5~"),
            ("pagedown", b"\x1b[6~"),
            ("f1", b"\x1bOP"),
            ("f2", b"\x1bOQ"),
            ("f3", b"\x1bOR"),
            ("f4", b"\x1bOS"),
            ("f5", b"\x1b[15~"),
            ("f6", b"\x1b[17~"),
            ("f7", b"\x1b[18~"),
            ("f8", b"\x1b[19~"),
            ("f9", b"\x1b[20~"),
            ("f10", b"\x1b[21~"),
            ("f11", b"\x1b[23~"),
            ("f12", b"\x1b[24~"),
            ("ctrl-f2", b"\x1b[1;5Q"),
            ("alt-f5", b"\x1b[15;3~"),
            ("shift-pagedown", b"\x1b[6;2~"),
        ];
        for &(key, expected) in cases {
            assert_key(key, false, expected);
        }
    }

    #[test]
    fn encodes_control_keys_and_bytes() {
        assert_key("enter", false, b"\r");
        assert_key("backspace", false, b"\x7f");
        assert_key("tab", false, b"\t");
        assert_key("shift-tab", false, b"\x1b[Z");
        assert_key("escape", false, b"\x1b");
        assert_key("ctrl-c", false, b"\x03");
        assert_key("ctrl-space", false, b"\0");
        assert_key("ctrl-@", false, b"\0");
        assert_key("ctrl-[", false, b"\x1b");
        assert_key(r"ctrl-\", false, b"\x1c");
        assert_key("ctrl-]", false, b"\x1d");
        assert_key("ctrl-^", false, b"\x1e");
        assert_key("ctrl-_", false, b"\x1f");
        assert_key("ctrl-shift-2", false, b"\x00");
        assert_key("ctrl-alt-x", false, b"\x1b\x18");
    }

    #[test]
    fn encodes_printable_text_alt_and_unicode() {
        assert_key("alt-x", false, b"\x1bx");
        assert_key("shift-a", false, b"A");
        assert_key("space", false, b" ");
        assert_key("q->中文🙂", false, "中文🙂".as_bytes());
        assert_key("alt-e->é", false, "\x1bé".as_bytes());
        assert_key("ctrl-alt-q->@", false, b"@");
        assert_eq!(
            encode_keystroke(&Keystroke::parse("win-a").unwrap(), false),
            None
        );
    }

    #[test]
    fn reserves_rssh_application_shortcuts() {
        for key in [
            "ctrl-b",
            "ctrl-f",
            "ctrl-k",
            "ctrl-w",
            "ctrl-shift-c",
            "ctrl-shift-v",
            "ctrl-shift-d",
            "ctrl-shift-e",
            "ctrl-shift-n",
            "ctrl-shift-t",
            "ctrl-shift-f",
            "ctrl-shift-u",
            "ctrl-shift-y",
            "ctrl-shift-p",
            "ctrl-tab",
            "ctrl-shift-tab",
            "ctrl-1",
            "ctrl-9",
            "ctrl-0",
            "ctrl-=",
            "ctrl--",
            "alt-up",
            "alt-down",
            "alt-right",
            "alt-left",
        ] {
            assert_eq!(
                encode_keystroke(&Keystroke::parse(key).unwrap(), false),
                None,
                "{key}"
            );
        }

        assert_eq!(
            encode_terminal_keystroke(&Keystroke::parse("ctrl-w").unwrap(), false),
            Some(vec![0x17])
        );
        assert_eq!(
            encode_terminal_keystroke(&Keystroke::parse("alt-left").unwrap(), false).as_deref(),
            Some(b"\x1b[1;3D".as_slice())
        );
    }

    #[test]
    fn normalizes_and_brackets_paste() {
        assert_eq!(format_paste("a\r\n中\nb\r", false), "a\r中\rb\r".as_bytes());
        assert_eq!(
            format_paste("a\r\n中\nb\r", true),
            "\x1b[200~a\r中\rb\r\x1b[201~".as_bytes()
        );
        assert!(format_paste("", false).is_empty());
        assert_eq!(format_paste("", true), b"\x1b[200~\x1b[201~");
    }
}

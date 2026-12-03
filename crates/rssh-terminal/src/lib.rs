//! Terminal state and GPUI rendering.

mod element;
mod engine;
pub mod input;
mod palette;

pub use alacritty_terminal::{
    selection::SelectionType,
    term::cell::Flags as TerminalCellFlags,
    vte::ansi::{Color as TerminalColor, CursorShape},
};
pub use element::{TerminalElement, TerminalMetrics};
pub use engine::{
    TerminalCell, TerminalContextSummary, TerminalCursor, TerminalEngine, TerminalSearchMatch,
    TerminalSnapshot,
};
pub use input::{encode_keystroke, encode_terminal_keystroke, format_paste};
pub use palette::TerminalPalette;

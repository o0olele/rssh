use std::mem;
use std::sync::Arc;
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Row, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionRange};
use alacritty_terminal::term::cell::{Cell, Flags, LineLength};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::{
    Config, MIN_COLUMNS, MIN_SCREEN_LINES, Term, TermMode, point_to_viewport, viewport_to_point,
};
use alacritty_terminal::vte::ansi::{Color, CursorShape, Processor};
use parking_lot::{Mutex, MutexGuard};

pub use alacritty_terminal::selection::SelectionType;

const SCROLLBACK_LINES: usize = 10_000;
const WIDE_SPACERS: Flags = Flags::WIDE_CHAR_SPACER.union(Flags::LEADING_WIDE_CHAR_SPACER);

/// One visible grid cell, with VT colors and attributes preserved for the renderer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalCell {
    pub character: char,
    pub zerowidth: Vec<char>,
    pub fg: Color,
    pub bg: Color,
    pub flags: Flags,
    pub underline_color: Option<Color>,
    pub selected: bool,
}

/// Cursor position in viewport coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalCursor {
    pub col: usize,
    pub row: usize,
    pub shape: CursorShape,
}

/// Owned copy of one frame. Consumers can shape and paint it without holding the grid lock.
#[derive(Clone)]
pub struct TerminalSnapshot {
    pub cols: usize,
    pub rows: usize,
    /// All visible cells in row-major order, including wide-character spacers.
    pub cells: Vec<TerminalCell>,
    /// Absent when hidden by the remote application or outside the viewport.
    pub cursor: Option<TerminalCursor>,
    pub display_offset: usize,
    /// Palette entries overridden by OSC sequences from the remote application.
    pub colors: Colors,
}

/// Metadata from the terminal's current grid and selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalContextSummary {
    pub title: Option<String>,
    pub cols: usize,
    pub rows: usize,
    pub history_lines: usize,
    pub display_offset: usize,
    pub has_selection: bool,
    /// The selected text in the same form as [`TerminalEngine::selected_text`].
    pub selection_preview: Option<String>,
    /// Zero-based row in the live screen, independent of scrollback and cursor visibility.
    pub cursor_row: usize,
    /// Zero-based column in the live screen.
    pub cursor_col: usize,
}

/// A terminal match in grid coordinates, including lines in scrollback.
#[derive(Clone, Debug)]
pub struct TerminalSearchMatch(Match);

/// Shared VT state. Clones can feed SSH output and read display snapshots from different threads.
#[derive(Clone)]
pub struct TerminalEngine {
    state: Arc<Mutex<State>>,
}

struct State {
    term: Term<EventProxy>,
    processor: Processor,
    events: EventProxy,
}

#[derive(Clone, Default)]
struct EventProxy(Arc<Mutex<PendingEvents>>);

#[derive(Default)]
struct PendingEvents {
    title: Option<String>,
    writes: Vec<Vec<u8>>,
    bells: usize,
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        match event {
            Event::Title(title) => self.0.lock().title = Some(title),
            Event::ResetTitle => self.0.lock().title = None,
            Event::PtyWrite(text) => self.0.lock().writes.push(text.into_bytes()),
            Event::Bell => {
                let mut events = self.0.lock();
                events.bells = events.bells.saturating_add(1);
            }
            _ => {}
        }
    }
}

struct GridSize {
    cols: usize,
    rows: usize,
}

impl GridSize {
    fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols: cols.max(MIN_COLUMNS),
            rows: rows.max(MIN_SCREEN_LINES),
        }
    }
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

impl Default for TerminalEngine {
    fn default() -> Self {
        Self::new(80, 24)
    }
}

impl TerminalEngine {
    pub fn new(cols: usize, rows: usize) -> Self {
        let config = Config {
            scrolling_history: SCROLLBACK_LINES,
            ..Config::default()
        };
        let events = EventProxy::default();
        let term = Term::new(config, &GridSize::new(cols, rows), events.clone());
        Self {
            state: Arc::new(Mutex::new(State {
                term,
                processor: Processor::new(),
                events,
            })),
        }
    }

    pub fn advance_bytes(&self, bytes: &[u8]) {
        let mut state = self.lock();
        let State {
            term, processor, ..
        } = &mut *state;
        processor.advance(term, bytes);
    }

    /// Drain replies in the order the parser generated them for this terminal's SSH channel.
    pub fn take_pending_writes(&self) -> Vec<Vec<u8>> {
        mem::take(&mut self.lock().events.0.lock().writes)
    }

    /// Drain the count of bells since the last call.
    pub fn take_bells(&self) -> usize {
        mem::take(&mut self.lock().events.0.lock().bells)
    }

    pub fn resize(&self, cols: usize, rows: usize) {
        self.resize_if_needed(cols, rows);
    }

    pub(crate) fn resize_if_needed(&self, cols: usize, rows: usize) -> bool {
        let size = GridSize::new(cols, rows);
        let mut state = self.lock();
        if (state.term.columns(), state.term.screen_lines()) == (size.cols, size.rows) {
            return false;
        }
        state.term.resize(size);
        true
    }

    /// Positive deltas move toward older lines in scrollback.
    pub fn scroll_lines(&self, delta: i32) {
        // Alacritty adds the delta to its current offset using i32 arithmetic.
        let limit = SCROLLBACK_LINES as i32;
        self.lock()
            .term
            .scroll_display(Scroll::Delta(delta.clamp(-limit, limit)));
    }

    pub fn scroll_to_bottom(&self) {
        self.lock().term.scroll_display(Scroll::Bottom);
    }

    /// Search the screen and scrollback, following wrapped terminal lines.
    pub fn search_matches(
        &self,
        query: &str,
        case_sensitive: bool,
        regex: bool,
    ) -> Result<Vec<TerminalSearchMatch>, String> {
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let pattern = if regex {
            query.to_owned()
        } else {
            let mut literal = String::new();
            for ch in query.chars() {
                if matches!(
                    ch,
                    '\\' | '.'
                        | '+'
                        | '*'
                        | '?'
                        | '('
                        | ')'
                        | '|'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '^'
                        | '$'
                ) {
                    literal.push('\\');
                }
                literal.push(ch);
            }
            literal
        };
        let flag = if case_sensitive { "-i" } else { "i" };
        let mut regex =
            RegexSearch::new(&format!("(?{flag}:{pattern})")).map_err(|error| error.to_string())?;
        let state = self.lock();
        let term = &state.term;
        let start = Point::new(term.topmost_line(), Column(0));
        let end = Point::new(term.bottommost_line(), term.last_column());
        Ok(RegexIter::new(
            start,
            end,
            alacritty_terminal::index::Direction::Right,
            term,
            &mut regex,
        )
        .map(TerminalSearchMatch)
        .collect())
    }

    /// Scroll a search result into view and select its text.
    pub fn reveal_match(&self, matched: &TerminalSearchMatch) -> bool {
        let mut state = self.lock();
        let term = &mut state.term;
        let (start, end) = (*matched.0.start(), *matched.0.end());
        if start.line < term.topmost_line()
            || end.line > term.bottommost_line()
            || start.column.0 >= term.columns()
            || end.column.0 >= term.columns()
        {
            return false;
        }
        term.scroll_to_point(end);
        term.scroll_to_point(start);
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        selection.include_all();
        term.selection = Some(selection);
        true
    }

    /// Begin selection at a viewport cell. `Semantic` selects a word and `Lines` selects a line.
    pub fn start_selection(&self, col: usize, row: usize, ty: SelectionType) {
        let mut state = self.lock();
        let point = selection_point(&state.term, col, row);
        state.term.selection = Some(Selection::new(ty, point, Side::Left));
    }

    /// Extend selection to include the given viewport cell in either drag direction.
    pub fn update_selection(&self, col: usize, row: usize) {
        let mut state = self.lock();
        let point = selection_point(&state.term, col, row);
        if let Some(selection) = &mut state.term.selection {
            selection.update(point, Side::Right);
            selection.include_all();
        }
    }

    pub fn clear_selection(&self) {
        self.lock().term.selection = None;
    }

    pub fn has_selection(&self) -> bool {
        let state = self.lock();
        let term = &state.term;
        term.selection
            .as_ref()
            .is_some_and(|selection| selection.to_range(term).is_some())
    }

    pub fn selected_text(&self) -> Option<String> {
        let state = self.lock();
        let term = &state.term;
        let selection = term.selection.as_ref()?;
        read_selection(term, selection.ty, selection.to_range(term)?)
    }

    pub fn is_bracketed_paste_enabled(&self) -> bool {
        self.lock().term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    pub fn is_mouse_reporting_enabled(&self) -> bool {
        self.lock().term.mode().intersects(TermMode::MOUSE_MODE)
    }

    pub fn is_app_cursor_mode(&self) -> bool {
        self.lock().term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn grid_size(&self) -> (usize, usize) {
        let state = self.lock();
        (state.term.columns(), state.term.screen_lines())
    }

    pub fn title(&self) -> Option<String> {
        self.lock().events.0.lock().title.clone()
    }

    /// Export the displayed grid rows as plain text, including blank rows in the viewport.
    pub fn visible_text(&self) -> String {
        // The usual lock may flush expired synchronized VT output. Export the committed grid.
        let state = self.state.lock();
        let grid = state.term.grid();
        let first_line = -(grid.display_offset() as i32);
        let end_line = first_line + grid.screen_lines() as i32;
        (first_line..end_line)
            .map(|line| plain_text_line(&grid[Line(line)]))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Export up to `max_lines` from the live screen and scrollback in chronological order.
    /// Trailing blank rows are omitted. The viewport can be scrolled to a different position.
    pub fn recent_lines(&self, max_lines: usize) -> String {
        if max_lines == 0 {
            return String::new();
        }

        let state = self.state.lock();
        let grid = state.term.grid();
        let mut lines: Vec<_> = (grid.topmost_line().0..=grid.bottommost_line().0)
            .rev()
            .map(|line| plain_text_line(&grid[Line(line)]))
            .skip_while(String::is_empty)
            .take(max_lines)
            .collect();
        lines.reverse();
        lines.join("\n")
    }

    /// Read grid metadata and selection from a single view of the terminal state.
    pub fn context_summary(&self) -> TerminalContextSummary {
        let state = self.state.lock();
        let term = &state.term;
        let grid = term.grid();
        let selection = term
            .selection
            .as_ref()
            .and_then(|selection| selection.to_range(term).map(|range| (selection.ty, range)));
        let title = state.events.0.lock().title.clone();

        TerminalContextSummary {
            title,
            cols: grid.columns(),
            rows: grid.screen_lines(),
            history_lines: grid.history_size(),
            display_offset: grid.display_offset(),
            has_selection: selection.is_some(),
            selection_preview: selection.and_then(|(ty, range)| read_selection(term, ty, range)),
            cursor_row: grid.cursor.point.line.0 as usize,
            cursor_col: grid.cursor.point.column.0,
        }
    }

    pub fn snapshot(&self) -> TerminalSnapshot {
        let state = self.lock();
        let term = &state.term;
        let cols = term.columns();
        let rows = term.screen_lines();
        let grid = term.grid();
        let display_offset = grid.display_offset();
        let vi_mode = term.mode().contains(TermMode::VI);
        let mut cursor_point = if vi_mode {
            term.vi_mode_cursor.point
        } else {
            grid.cursor.point
        };
        if cursor_point.column.0 > 0 && grid[cursor_point].flags.contains(Flags::WIDE_CHAR_SPACER) {
            cursor_point.column -= 1;
        }
        let cursor_shape = if vi_mode || term.mode().contains(TermMode::SHOW_CURSOR) {
            term.cursor_style().shape
        } else {
            CursorShape::Hidden
        };
        let cursor = point_to_viewport(display_offset, cursor_point)
            .filter(|point| point.line < rows && cursor_shape != CursorShape::Hidden)
            .map(|point| TerminalCursor {
                col: point.column.0,
                row: point.line,
                shape: cursor_shape,
            });

        let selection = term
            .selection
            .as_ref()
            .and_then(|selection| selection.to_range(term));
        let mut cells = Vec::with_capacity(cols * rows);
        for indexed in grid.display_iter() {
            let cell = indexed.cell;
            let selected = selection.is_some_and(|selection| {
                // Keep both cells of a wide glyph highlighted, even at an endpoint.
                selection.contains_cell(&indexed, cursor_point, CursorShape::Hidden)
                    || (indexed.point.column.0 > 0
                        && cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                        && selection
                            .contains(Point::new(indexed.point.line, indexed.point.column - 1)))
            });
            cells.push(TerminalCell {
                character: cell.c,
                zerowidth: cell.zerowidth().unwrap_or_default().to_vec(),
                fg: cell.fg,
                bg: cell.bg,
                flags: cell.flags,
                underline_color: cell.underline_color(),
                selected,
            });
        }

        TerminalSnapshot {
            cols,
            rows,
            cells,
            cursor,
            display_offset,
            colors: *term.colors(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock();
        let State {
            term, processor, ..
        } = &mut *state;
        // An interrupted synchronized update should become visible after VTE's deadline.
        if processor
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            processor.stop_sync(term);
        }
        state
    }
}

fn plain_text_line(row: &Row<Cell>) -> String {
    let mut text = String::new();
    for cell in &row[..row.line_length()] {
        if cell.flags.intersects(WIDE_SPACERS) {
            continue;
        }
        if cell.flags.contains(Flags::HIDDEN) || cell.c == '\t' {
            text.push(' ');
            if cell.flags.contains(Flags::WIDE_CHAR) {
                text.push(' ');
            }
        } else {
            text.push(cell.c);
            text.extend(cell.zerowidth().unwrap_or_default());
        }
    }
    text.truncate(text.trim_end().len());
    text
}

fn read_selection(
    term: &Term<EventProxy>,
    ty: SelectionType,
    range: SelectionRange,
) -> Option<String> {
    let grid = term.grid();
    let first_line = grid.topmost_line();
    let last_col = grid.last_column();
    let may_have_orphan = !range.is_block || range.start.column.0 == 0;
    let has_orphan = may_have_orphan
        && (range.start.line.0..=range.end.line.0).any(|line| {
            grid[Line(line)][Column(0)]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        });
    let oldest_wrap = range.contains(Point::new(first_line, last_col))
        && (range.end.line == first_line || (range.is_block && range.start.column.0 != 0))
        && grid[first_line][last_col]
            .flags
            .contains(Flags::LEADING_WIDE_CHAR_SPACER);
    if !has_orphan && !oldest_wrap {
        return term.selection_to_string().filter(|text| !text.is_empty());
    }

    // Alacritty's copy routine expects a neighboring cell when a selection starts on a spacer.
    // Handle grid edges while leaving the cells and the selection intact.
    let mut text = String::new();
    for line in (range.start.line.0..=range.end.line.0).map(Line) {
        let row = &grid[line];
        let last_line = line == range.end.line;
        let mut start = if range.is_block || line == range.start.line {
            range.start.column
        } else {
            Column(0)
        };
        let end = if range.is_block || last_line {
            range.end.column
        } else {
            last_col
        };
        let wrapped_wide =
            end == last_col && row[end].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER);
        let include_wrapped_wide = last_line || (range.is_block && start.0 != 0);
        let safe_end = if wrapped_wide && (!include_wrapped_wide || line == first_line) {
            end - 1
        } else {
            end
        };
        let mut line_text = String::new();
        if start.0 == 0 && row[start].flags.contains(Flags::WIDE_CHAR_SPACER) {
            if row.line_length().0 != 0 {
                line_text.push(row[start].c);
                line_text.extend(row[start].zerowidth().unwrap_or_default());
            }
            start += 1;
        }
        if start <= safe_end {
            line_text.push_str(
                &term.bounds_to_string(Point::new(line, start), Point::new(line, safe_end)),
            );
        }
        if wrapped_wide
            && include_wrapped_wide
            && line == first_line
            && line < grid.bottommost_line()
        {
            let cell = &grid[line + 1i32][Column(0)];
            if cell.flags.contains(Flags::WIDE_CHAR) {
                line_text.push(cell.c);
                line_text.extend(cell.zerowidth().unwrap_or_default());
            }
        }

        if range.is_block {
            text.push_str(line_text.trim_end());
            if !last_line {
                text.push('\n');
            }
        } else {
            text.push_str(&line_text);
            let line_len = row.line_length();
            if end == last_col
                && (line_len.0 == 0 || !row[line_len - 1].flags.contains(Flags::WRAPLINE))
            {
                text.push('\n');
            }
        }
    }
    if !range.is_block && text.ends_with('\n') {
        text.pop();
    }
    if ty == SelectionType::Lines {
        text.push('\n');
    }
    Some(text).filter(|text| !text.is_empty())
}

fn selection_point(term: &Term<EventProxy>, col: usize, row: usize) -> Point {
    let grid = term.grid();
    viewport_to_point(
        grid.display_offset(),
        Point::new(
            row.min(grid.screen_lines() - 1),
            Column(col.min(grid.columns() - 1)),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_search_finds_literal_and_regex_matches_in_scrollback() {
        let terminal = TerminalEngine::new(32, 2);
        terminal.advance_bytes(b"Error [7]\r\nother\r\nerror [8]\r\nlast line");
        let matches = terminal.search_matches("error [7]", false, false).unwrap();
        assert_eq!(matches.len(), 1);
        assert!(terminal.reveal_match(&matches[0]));
        assert_eq!(terminal.selected_text().as_deref(), Some("Error [7]"));
        assert!(terminal.snapshot().display_offset > 0);
        assert!(
            terminal
                .search_matches("error [7]", true, false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            terminal
                .search_matches(r"error \[\d\]", false, true)
                .unwrap()
                .len(),
            2
        );
        assert!(terminal.search_matches("[", false, true).is_err());
    }
    use alacritty_terminal::vte::ansi::{NamedColor, Rgb};

    #[test]
    fn vt_output_keeps_colors_attributes_and_cursor_in_snapshot() {
        let terminal = TerminalEngine::new(8, 3);
        terminal.advance_bytes(b"\x1b[2;3H\x1b[1;3;4;7;9;31;48;2;1;2;3mA\x1b[6 q");

        let snapshot = terminal.snapshot();
        let cell = &snapshot.cells[8 + 2];
        assert_eq!(cell.character, 'A');
        assert_eq!(cell.fg, Color::Named(NamedColor::Red));
        assert_eq!(cell.bg, Color::Spec(Rgb { r: 1, g: 2, b: 3 }));
        assert!(cell.flags.contains(
            Flags::BOLD | Flags::ITALIC | Flags::UNDERLINE | Flags::INVERSE | Flags::STRIKEOUT
        ));
        assert_eq!(
            snapshot.cursor,
            Some(TerminalCursor {
                row: 1,
                col: 3,
                shape: CursorShape::Beam,
            })
        );

        terminal.advance_bytes(b"\x1b[?25l");
        assert_eq!(terminal.snapshot().cursor, None);
    }

    #[test]
    fn events_track_titles_and_drain_replies_and_bells() {
        let terminal = TerminalEngine::default();
        terminal.advance_bytes(b"\x1b[22t\x1b]2;remote");
        terminal.advance_bytes(b" title\x07\x1b[3;8H\x1b[c\x1b[6n\x07\x07");

        assert_eq!(terminal.title().as_deref(), Some("remote title"));
        assert_eq!(
            terminal.take_pending_writes(),
            [b"\x1b[?6c".to_vec(), b"\x1b[3;8R".to_vec()]
        );
        assert!(terminal.take_pending_writes().is_empty());
        assert_eq!(terminal.take_bells(), 2);
        assert_eq!(terminal.take_bells(), 0);

        terminal.advance_bytes(b"\x1b[23t");
        assert_eq!(terminal.title(), None);
    }

    #[test]
    fn wide_glyphs_and_combining_marks_keep_their_grid_columns() {
        let terminal = TerminalEngine::new(8, 2);
        for chunk in "A中e\u{301}B".as_bytes().chunks(2) {
            terminal.advance_bytes(chunk);
        }

        let snapshot = terminal.snapshot();
        assert_eq!(snapshot.cells[0].character, 'A');
        assert_eq!(snapshot.cells[1].character, '中');
        assert!(snapshot.cells[1].flags.contains(Flags::WIDE_CHAR));
        assert!(snapshot.cells[2].flags.contains(Flags::WIDE_CHAR_SPACER));
        assert_eq!(snapshot.cells[3].character, 'e');
        assert_eq!(snapshot.cells[3].zerowidth, ['\u{301}']);
        assert_eq!(snapshot.cells[4].character, 'B');

        terminal.start_selection(2, 0, SelectionType::Simple);
        terminal.update_selection(2, 0);
        assert_eq!(terminal.selected_text().as_deref(), Some("中"));
        let snapshot = terminal.snapshot();
        assert!(snapshot.cells[1].selected && snapshot.cells[2].selected);
        assert!(!snapshot.cells[0].selected && !snapshot.cells[3].selected);
    }

    #[test]
    fn context_exports_scrollback_and_live_rows_without_changing_the_terminal() {
        let terminal = TerminalEngine::new(16, 4);
        terminal.advance_bytes(b"\x1b]2;remote build\x07\x1b[?2004h");
        terminal.advance_bytes("zero\r\none 中e\u{301}   \r\n\r\nthree🙂\r\nfour\r\n".as_bytes());
        terminal.scroll_lines(2);
        terminal.start_selection(4, 1, SelectionType::Simple);
        terminal.update_selection(6, 1);

        let (grid_before, selection_before, mode_before) = {
            let state = terminal.state.lock();
            let term = &state.term;
            (term.grid().clone(), term.selection.clone(), *term.mode())
        };
        assert_eq!(terminal.selected_text().as_deref(), Some("中e\u{301}"));
        assert_eq!(terminal.visible_text(), "zero\none 中e\u{301}\n\nthree🙂");
        assert_eq!(terminal.recent_lines(0), "");
        assert_eq!(terminal.recent_lines(1), "four");
        assert_eq!(terminal.recent_lines(3), "\nthree🙂\nfour");
        assert_eq!(
            terminal.recent_lines(usize::MAX),
            "zero\none 中e\u{301}\n\nthree🙂\nfour"
        );
        assert_eq!(
            terminal.context_summary(),
            TerminalContextSummary {
                title: Some("remote build".to_owned()),
                cols: 16,
                rows: 4,
                history_lines: 2,
                display_offset: 2,
                has_selection: true,
                selection_preview: Some("中e\u{301}".to_owned()),
                cursor_row: 3,
                cursor_col: 0,
            }
        );

        let state = terminal.state.lock();
        let term = &state.term;
        let grid = term.grid();
        assert_eq!(grid.columns(), grid_before.columns());
        assert_eq!(grid.screen_lines(), grid_before.screen_lines());
        assert_eq!(grid.history_size(), grid_before.history_size());
        assert_eq!(grid.display_offset(), grid_before.display_offset());
        assert_eq!(grid.cursor, grid_before.cursor);
        assert_eq!(grid.saved_cursor, grid_before.saved_cursor);
        for line in (grid.topmost_line().0..=grid.bottommost_line().0).map(Line) {
            assert_eq!(grid[line], grid_before[line]);
        }
        assert_eq!(term.selection, selection_before);
        assert_eq!(*term.mode(), mode_before);
    }

    #[test]
    fn context_exports_skip_wide_wrap_spacers_and_keep_visible_blank_rows() {
        let terminal = TerminalEngine::new(4, 3);
        assert_eq!(terminal.visible_text(), "\n\n");
        assert_eq!(terminal.recent_lines(2), "");
        terminal.advance_bytes("abc中🙂".as_bytes());
        assert_eq!(terminal.visible_text(), "abc\n中🙂\n");
        assert_eq!(terminal.recent_lines(3), "abc\n中🙂");

        terminal.start_selection(3, 0, SelectionType::Simple);
        terminal.update_selection(3, 0);
        assert_eq!(
            terminal.context_summary().selection_preview.as_deref(),
            Some("中")
        );
        assert_eq!(terminal.selected_text().as_deref(), Some("中"));
    }

    #[test]
    fn cursor_and_bracketed_paste_modes_follow_vt_toggles() {
        let terminal = TerminalEngine::default();
        assert!(!terminal.is_app_cursor_mode());
        assert!(!terminal.is_bracketed_paste_enabled());
        terminal.advance_bytes(b"\x1b[?1;2004h");
        assert!(terminal.is_app_cursor_mode());
        assert!(terminal.is_bracketed_paste_enabled());
        terminal.advance_bytes(b"\x1b[?1;2004l");
        assert!(!terminal.is_app_cursor_mode());
        assert!(!terminal.is_bracketed_paste_enabled());
    }

    #[test]
    fn mouse_reporting_follows_tracking_modes() {
        let terminal = TerminalEngine::default();
        terminal.advance_bytes(b"\x1b[?1006h");
        assert!(!terminal.is_mouse_reporting_enabled());

        for (enable, disable) in [
            (b"\x1b[?1000h", b"\x1b[?1000l"),
            (b"\x1b[?1002h", b"\x1b[?1002l"),
            (b"\x1b[?1003h", b"\x1b[?1003l"),
        ] {
            terminal.advance_bytes(enable);
            assert!(terminal.is_mouse_reporting_enabled());
            terminal.advance_bytes(disable);
            assert!(!terminal.is_mouse_reporting_enabled());
        }
    }

    #[test]
    fn selection_supports_reverse_drag_word_and_line() {
        let terminal = TerminalEngine::new(16, 2);
        terminal.advance_bytes(b"alpha beta");

        terminal.start_selection(3, 0, SelectionType::Simple);
        assert_eq!(terminal.selected_text(), None);
        terminal.update_selection(1, 0);
        assert_eq!(terminal.selected_text().as_deref(), Some("lph"));

        terminal.start_selection(2, 0, SelectionType::Semantic);
        assert_eq!(terminal.selected_text().as_deref(), Some("alpha"));

        terminal.start_selection(2, 0, SelectionType::Lines);
        assert_eq!(terminal.selected_text().as_deref(), Some("alpha beta\n"));
        terminal.clear_selection();
        assert_eq!(terminal.selected_text(), None);
    }

    #[test]
    fn selection_of_unwritten_cells_has_no_text() {
        let terminal = TerminalEngine::new(12, 2);
        terminal.advance_bytes(b"a b");

        terminal.start_selection(4, 0, SelectionType::Simple);
        terminal.update_selection(6, 0);
        assert!(terminal.has_selection());
        assert_eq!(terminal.selected_text(), None);

        terminal.start_selection(1, 0, SelectionType::Simple);
        terminal.update_selection(1, 0);
        assert_eq!(terminal.selected_text().as_deref(), Some(" "));
    }

    #[test]
    fn scrollback_uses_viewport_coordinates_and_caps_history() {
        let terminal = TerminalEngine::new(8, 2);
        terminal.advance_bytes(b"zero\r\none\r\ntwo\r\nthree");

        terminal.scroll_lines(i32::MAX);
        let snapshot = terminal.snapshot();
        assert_eq!(snapshot.display_offset, 2);
        assert_eq!(snapshot.cells[0].character, 'z');
        assert_eq!(snapshot.cursor, None);

        terminal.start_selection(1, 0, SelectionType::Semantic);
        assert_eq!(terminal.selected_text().as_deref(), Some("zero"));

        terminal.scroll_to_bottom();
        assert_eq!(terminal.snapshot().display_offset, 0);
        assert!(terminal.snapshot().cursor.is_some());

        terminal.advance_bytes(&b"\r\n".repeat(SCROLLBACK_LINES));
        terminal.scroll_lines(i32::MAX);
        assert_eq!(terminal.snapshot().display_offset, SCROLLBACK_LINES);
    }

    #[test]
    fn resizing_reflows_and_keeps_size_queries_current() {
        let terminal = TerminalEngine::new(8, 3);
        terminal.advance_bytes(b"abcdef");
        terminal.resize(4, 3);
        assert_eq!(terminal.grid_size(), (4, 3));

        // Reflow creates one extra row and moves the first half into scrollback.
        terminal.scroll_lines(1);
        let snapshot = terminal.snapshot();
        assert_eq!(snapshot.display_offset, 1);
        assert_eq!(snapshot.cells.len(), 12);
        let contents: String = snapshot.cells.iter().map(|cell| cell.character).collect();
        assert!(contents.starts_with("abcdef"), "{contents:?}");

        terminal.resize(0, 0);
        assert_eq!(terminal.grid_size(), (2, 1));
        terminal.advance_bytes(b"\x1b[18t");
        assert_eq!(terminal.take_pending_writes(), [b"\x1b[8;1;2t".to_vec()]);
    }

    #[test]
    fn snapshot_copies_terminal_palette_overrides() {
        let terminal = TerminalEngine::default();
        terminal.advance_bytes(b"\x1b]4;123;#123456\x07");
        let snapshot = terminal.snapshot();
        assert_eq!(
            snapshot.colors[123],
            Some(Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56
            })
        );

        terminal.advance_bytes(b"\x1b]104;123\x07");
        assert_eq!(terminal.snapshot().colors[123], None);
        assert!(snapshot.colors[123].is_some());
    }

    #[test]
    fn left_edge_wide_spacer_has_no_previous_column() {
        let terminal = TerminalEngine::new(8, 3);
        terminal.advance_bytes(b" ab\r");
        let left_edge = Point::new(Line(0), Column(0));
        terminal.lock().term.grid_mut()[left_edge]
            .flags
            .insert(Flags::WIDE_CHAR_SPACER);

        terminal.start_selection(1, 0, SelectionType::Simple);
        terminal.update_selection(2, 0);
        let snapshot = terminal.snapshot();
        assert_eq!(snapshot.cursor.unwrap().col, 0);
        assert!(!snapshot.cells[0].selected);

        terminal.start_selection(0, 0, SelectionType::Lines);
        assert_eq!(
            terminal.context_summary().selection_preview.as_deref(),
            Some(" ab\n")
        );
        assert_eq!(terminal.selected_text().as_deref(), Some(" ab\n"));
        assert!(
            terminal.state.lock().term.grid()[left_edge]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        );
    }
}

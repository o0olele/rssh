use std::{panic::Location, sync::Arc};

use alacritty_terminal::{
    term::cell::Flags,
    term::{MIN_COLUMNS, MIN_SCREEN_LINES},
    vte::ansi::{Color, NamedColor},
};
use gpui_kit::{
    App, BorderStyle, Bounds, ContentMask, Element, ElementId, Font, FontFallbacks, FontFeatures,
    Global, GlobalElementId, Hsla, InspectorElementId, LayoutId, Pixels, Point, SharedString,
    Style, TextAlign, TextRun, UnderlineStyle, Window, fill, font, outline, point, px, relative,
    rgb, size,
};
use parking_lot::Mutex;

use crate::{CursorShape, TerminalCell, TerminalEngine, TerminalPalette, TerminalSnapshot};

const PADDING_X: Pixels = px(12.);
const PADDING_Y: Pixels = px(10.);
const DEFAULT_FONT_SIZE: Pixels = px(13.5);
const LINE_HEIGHT_FACTOR: f32 = 1.38;
const SPACERS: Flags = Flags::WIDE_CHAR_SPACER.union(Flags::LEADING_WIDE_CHAR_SPACER);

/// Viewport geometry in GPUI window coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalMetrics {
    pub origin_x: Pixels,
    pub origin_y: Pixels,
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub cols: usize,
    pub rows: usize,
}

impl TerminalMetrics {
    fn new(bounds: Bounds<Pixels>, cell_width: Pixels, line_height: Pixels) -> Self {
        let inner = content_bounds(bounds);
        Self {
            origin_x: inner.origin.x,
            origin_y: inner.origin.y,
            cell_width,
            line_height,
            cols: ((inner.size.width / cell_width) as usize).max(MIN_COLUMNS),
            rows: ((inner.size.height / line_height) as usize).max(MIN_SCREEN_LINES),
        }
    }

    /// Return the viewport column and row, clamped to the grid for drag selection.
    pub fn pixel_to_cell(&self, point: Point<Pixels>) -> (usize, usize) {
        let col = ((point.x - self.origin_x) / self.cell_width) as usize;
        let row = ((point.y - self.origin_y) / self.line_height) as usize;
        (
            col.min(self.cols.saturating_sub(1)),
            row.min(self.rows.saturating_sub(1)),
        )
    }

    fn cell_bounds(&self, col: usize, row: usize, cols: usize) -> Bounds<Pixels> {
        Bounds::new(
            point(
                self.origin_x + self.cell_width * col,
                self.origin_y + self.line_height * row,
            ),
            size(self.cell_width * cols, self.line_height),
        )
    }
}

/// A terminal canvas. Its containing view owns focus, input dispatch and SSH I/O.
pub struct TerminalElement {
    engine: TerminalEngine,
    palette: TerminalPalette,
    font_size: Pixels,
    font_family: Option<SharedString>,
    line_height_factor: f32,
    ligatures: bool,
    is_focused: bool,
    on_resize: Option<Arc<dyn Fn(usize, usize) + Send + Sync>>,
    metrics: Option<Arc<Mutex<Option<TerminalMetrics>>>>,
    source_location: &'static Location<'static>,
}

impl TerminalElement {
    /// Width required by the renderer, including both horizontal insets.
    pub fn width_for_columns(
        columns: usize,
        family: &str,
        font_size: Pixels,
        ligatures: bool,
        window: &Window,
        cx: &mut App,
    ) -> Pixels {
        let (_, cell, _) = TerminalFonts::measure(Some(family), font_size, ligatures, window, cx);
        PADDING_X * 2. + cell * columns
    }

    #[track_caller]
    pub fn new(engine: TerminalEngine) -> Self {
        Self {
            engine,
            palette: TerminalPalette::obsidian_slate(),
            font_size: DEFAULT_FONT_SIZE,
            font_family: None,
            line_height_factor: LINE_HEIGHT_FACTOR,
            ligatures: false,
            is_focused: true,
            on_resize: None,
            metrics: None,
            source_location: Location::caller(),
        }
    }

    pub fn palette(mut self, palette: TerminalPalette) -> Self {
        self.palette = palette;
        self
    }

    pub fn font_size(mut self, font_size: Pixels) -> Self {
        if font_size >= px(1.) && (font_size * LINE_HEIGHT_FACTOR).as_f32().is_finite() {
            self.font_size = font_size;
        }
        self
    }

    pub fn font_family(mut self, family: impl Into<SharedString>) -> Self {
        self.font_family = Some(family.into());
        self
    }

    pub fn line_height(mut self, factor: f32) -> Self {
        if factor.is_finite() && factor >= 1. && (self.font_size * factor).as_f32().is_finite() {
            self.line_height_factor = factor;
        }
        self
    }

    pub fn ligatures(mut self, enabled: bool) -> Self {
        self.ligatures = enabled;
        self
    }

    pub fn focused(mut self, is_focused: bool) -> Self {
        self.is_focused = is_focused;
        self
    }

    /// After a layout-driven engine resize, notify the view to resize the remote PTY.
    pub fn on_resize(mut self, callback: Arc<dyn Fn(usize, usize) + Send + Sync>) -> Self {
        self.on_resize = Some(callback);
        self
    }

    /// Publish the latest geometry for mouse handlers on the containing view.
    pub fn track_metrics(mut self, metrics: Arc<Mutex<Option<TerminalMetrics>>>) -> Self {
        self.metrics = Some(metrics);
        self
    }
}

struct TerminalFonts {
    regular: Font,
    names: Vec<String>,
    no_ligatures: FontFeatures,
}

impl Global for TerminalFonts {}

impl TerminalFonts {
    fn measure(
        family: Option<&str>,
        size: Pixels,
        ligatures: bool,
        window: &Window,
        cx: &mut App,
    ) -> (Font, Pixels, Pixels) {
        if !cx.has_global::<Self>() {
            cx.set_global(Self::load(window));
        }
        let defaults = cx.global::<Self>();
        let mut regular = defaults.regular.clone();
        if let Some(family) = family
            && regular.family.as_ref() != family
            && defaults
                .names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(family))
        {
            regular.family = family.to_owned().into();
        }
        if !ligatures {
            regular.features = defaults.no_ligatures.clone();
        }
        let sample = window.text_system().layout_line(
            "0",
            size,
            &[TextRun {
                len: 1,
                font: regular.clone(),
                ..TextRun::default()
            }],
            None,
        );
        (
            regular,
            sample.width.max(px(1.)),
            sample.ascent - sample.descent,
        )
    }

    fn load(window: &Window) -> Self {
        let names = window.text_system().all_font_names();
        let family = ["JetBrains Mono", "Cascadia Mono", "Consolas"]
            .into_iter()
            .find(|family| names.iter().any(|name| name.eq_ignore_ascii_case(family)))
            .unwrap_or(".ZedMono");
        let mut regular = font(family);
        regular.fallbacks = Some(FontFallbacks::from_fonts(vec![
            "Microsoft YaHei".into(),
            "Sarasa Mono SC".into(),
        ]));
        Self {
            regular,
            names,
            no_ligatures: FontFeatures(Arc::new(vec![("calt".into(), 0), ("liga".into(), 0)])),
        }
    }
}

#[doc(hidden)]
pub struct TerminalLayout {
    fonts: [Font; 4],
    cell_width: Pixels,
    line_height: Pixels,
    baseline: Pixels,
}

impl Element for TerminalElement {
    type RequestLayoutState = TerminalLayout;
    type PrepaintState = (TerminalMetrics, TerminalSnapshot);

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        Some(self.source_location)
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let (regular, cell_width, baseline_offset) = TerminalFonts::measure(
            self.font_family.as_deref(),
            self.font_size,
            self.ligatures,
            window,
            cx,
        );
        let line_height = self.font_size * self.line_height_factor;
        let baseline = (line_height + baseline_offset) * 0.5;

        let style = Style {
            size: size(relative(1.).into(), relative(1.).into()),
            min_size: size(px(0.).into(), px(0.).into()),
            flex_grow: 1.,
            ..Style::default()
        };
        let layout = TerminalLayout {
            fonts: [
                regular.clone(),
                regular.clone().bold(),
                regular.clone().italic(),
                regular.bold().italic(),
            ],
            cell_width,
            line_height,
            baseline,
        };
        (window.request_layout(style, [], cx), layout)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        _: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        let metrics = TerminalMetrics::new(bounds, layout.cell_width, layout.line_height);
        let inner = content_bounds(bounds);
        let has_content = inner.size.width > px(0.) && inner.size.height > px(0.);
        if let Some(tracked) = &self.metrics {
            *tracked.lock() = has_content.then_some(metrics);
        }
        if has_content
            && self.engine.resize_if_needed(metrics.cols, metrics.rows)
            && let Some(callback) = &self.on_resize
        {
            callback(metrics.cols, metrics.rows);
        }
        (metrics, self.engine.snapshot())
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        (metrics, snapshot): &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let background = self
            .palette
            .resolve_color_with_overrides(Color::Named(NamedColor::Background), &snapshot.colors);
        window.paint_quad(fill(bounds, background));
        if self.is_focused {
            let indicator = Bounds::new(bounds.origin, size(bounds.size.width, px(2.)));
            window.paint_quad(fill(indicator.intersect(&bounds), rgb(0x5B9BFF)));
        }

        let inner = content_bounds(bounds);
        if inner.size.width <= px(0.) || inner.size.height <= px(0.) {
            return;
        }
        window.with_content_mask(Some(ContentMask { bounds: inner }), |window| {
            self.paint_grid(*metrics, snapshot, layout, background, window, cx);
        });
    }
}

impl TerminalElement {
    fn paint_grid(
        &self,
        metrics: TerminalMetrics,
        snapshot: &TerminalSnapshot,
        layout: &TerminalLayout,
        background: Hsla,
        window: &mut Window,
        cx: &mut App,
    ) {
        let cursor_color = self.palette.cursor_color(&snapshot.colors);
        let cols = snapshot.cols.min(metrics.cols);
        let mut colors = Vec::with_capacity(cols);
        let mut runs: Vec<TextRun> = Vec::new();
        let mut text = String::with_capacity(cols);
        for (row, cells) in snapshot
            .cells
            .chunks_exact(snapshot.cols)
            .take(metrics.rows)
            .enumerate()
        {
            let cells = &cells[..cols];
            colors.clear();
            colors.extend(cells.iter().map(|cell| {
                self.palette
                    .resolve_cell_colors(cell.fg, cell.bg, cell.flags, &snapshot.colors)
            }));

            let mut col = 0;
            for span in colors.chunk_by(|left, right| left.1 == right.1) {
                if span[0].1 != background {
                    window.paint_quad(fill(metrics.cell_bounds(col, row, span.len()), span[0].1));
                }
                col += span.len();
            }
            col = 0;
            for span in cells.chunk_by(|left, right| left.selected == right.selected) {
                if span[0].selected {
                    window.paint_quad(fill(
                        metrics.cell_bounds(col, row, span.len()),
                        self.palette.selection_bg,
                    ));
                }
                col += span.len();
            }

            let cursor = snapshot
                .cursor
                .as_ref()
                .filter(|cursor| cursor.row == row && cursor.col < cols)
                .map(|cursor| {
                    let cols = glyph_width(&cells[cursor.col]).min(cols - cursor.col);
                    (cursor, metrics.cell_bounds(cursor.col, row, cols))
                });
            let cursor = cursor.filter(|(cursor, _)| cursor.shape != CursorShape::Hidden);
            let block =
                cursor.filter(|(cursor, _)| self.is_focused && cursor.shape == CursorShape::Block);
            if let Some((cursor, bounds)) = block {
                window.paint_quad(fill(bounds, cursor_color));
                let (fg, bg) = &mut colors[cursor.col];
                *fg = if *bg == cursor_color { background } else { *bg };
            }

            let row_bounds = metrics.cell_bounds(0, row, cols);
            window.with_content_mask(Some(ContentMask { bounds: row_bounds }), |window| {
                for (col, segment) in text_segments(cells) {
                    text.clear();
                    runs.clear();
                    for (index, cell) in segment.iter().enumerate() {
                        let start = text.len();
                        if cell.flags.contains(Flags::HIDDEN) || cell.character == '\t' {
                            text.push(' ');
                        } else {
                            text.push(cell.character);
                            text.extend(cell.zerowidth.iter().copied());
                        }
                        let len = text.len() - start;
                        let color = colors[col + index].0;
                        let font = &layout.fonts[font_index(cell.flags)];
                        if let Some(last) = runs
                            .last_mut()
                            .filter(|run| run.font == *font && run.color == color)
                        {
                            last.len += len;
                        } else {
                            runs.push(TextRun {
                                len,
                                font: font.clone(),
                                color,
                                ..TextRun::default()
                            });
                        }
                    }
                    let ascii = is_simple(&segment[0]);
                    let width = if ascii {
                        segment.len()
                    } else {
                        glyph_width(&segment[0])
                    };
                    let bounds = metrics.cell_bounds(col, row, width);
                    let force_width = (ascii && !self.ligatures).then_some(metrics.cell_width);
                    let line = window.text_system().shape_line(
                        SharedString::new(&text),
                        self.font_size,
                        &runs,
                        force_width,
                    );
                    let y = bounds.origin.y + layout.baseline
                        - (metrics.line_height + line.ascent - line.descent) * 0.5;
                    let mut paint = |window: &mut Window| {
                        if let Err(error) = line.paint(
                            point(bounds.origin.x, y),
                            metrics.line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        ) {
                            tracing::debug!(%error, "could not paint terminal text");
                        }
                    };
                    if ascii {
                        paint(window);
                    } else {
                        window.with_content_mask(Some(ContentMask { bounds }), paint);
                    }
                }

                for (col, cell) in cells.iter().enumerate() {
                    if cell.flags.intersects(SPACERS | Flags::HIDDEN)
                        || !cell
                            .flags
                            .intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
                    {
                        continue;
                    }
                    let foreground = colors[col].0;
                    let bounds = metrics.cell_bounds(col, row, glyph_width(cell));
                    if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                        let color = cell.underline_color.map_or(foreground, |color| {
                            self.palette
                                .resolve_foreground(color, cell.flags, &snapshot.colors)
                        });
                        paint_underline(window, bounds, color, cell.flags);
                    }
                    if cell.flags.contains(Flags::STRIKEOUT) {
                        let y = bounds.origin.y + layout.baseline - self.font_size * 0.3;
                        paint_rule(
                            window,
                            point(bounds.origin.x, y),
                            bounds.size.width,
                            foreground,
                        );
                    }
                }
            });

            if let Some((cursor, bounds)) = cursor {
                if !self.is_focused || cursor.shape == CursorShape::HollowBlock {
                    window.paint_quad(outline(bounds, cursor_color, BorderStyle::Solid));
                } else if cursor.shape == CursorShape::Beam {
                    window.paint_quad(fill(
                        Bounds::new(bounds.origin, size(px(1.), bounds.size.height)),
                        cursor_color,
                    ));
                } else if cursor.shape == CursorShape::Underline {
                    paint_rule(
                        window,
                        point(bounds.origin.x, bounds.bottom() - px(1.)),
                        bounds.size.width,
                        cursor_color,
                    );
                }
            }
        }
    }
}

fn content_bounds(bounds: Bounds<Pixels>) -> Bounds<Pixels> {
    Bounds::new(
        bounds.origin + point(PADDING_X, PADDING_Y),
        size(
            (bounds.size.width - PADDING_X * 2.).max(px(0.)),
            (bounds.size.height - PADDING_Y * 2.).max(px(0.)),
        ),
    )
}

fn is_simple(cell: &TerminalCell) -> bool {
    cell.character.is_ascii()
        && cell.zerowidth.is_empty()
        && !cell.flags.intersects(SPACERS | Flags::WIDE_CHAR)
}

fn glyph_width(cell: &TerminalCell) -> usize {
    if cell.flags.contains(Flags::WIDE_CHAR) {
        2
    } else {
        1
    }
}

fn font_index(flags: Flags) -> usize {
    usize::from(flags.contains(Flags::BOLD)) + 2 * usize::from(flags.contains(Flags::ITALIC))
}

fn text_segments(cells: &[TerminalCell]) -> impl Iterator<Item = (usize, &[TerminalCell])> {
    let end = cells
        .iter()
        .rposition(|cell| {
            !cell.flags.intersects(SPACERS | Flags::HIDDEN)
                && (!matches!(cell.character, ' ' | '\t') || !cell.zerowidth.is_empty())
        })
        .map_or(0, |last| last + 1);
    // Place fallback glyphs and combining sequences at their own grid origins. Text shaping
    // measures glyph advances, whereas only the terminal grid knows how many cells they occupy.
    cells[..end]
        .chunk_by(|left, right| is_simple(left) && is_simple(right))
        .scan(0, |col, segment| {
            let start = *col;
            *col += segment.len();
            Some((start, segment))
        })
        .filter(|(_, segment)| {
            !segment[0].flags.intersects(SPACERS | Flags::HIDDEN) || is_simple(&segment[0])
        })
}

fn paint_rule(window: &mut Window, origin: Point<Pixels>, width: Pixels, color: Hsla) {
    window.paint_quad(fill(Bounds::new(origin, size(width, px(1.))), color));
}

fn paint_underline(window: &mut Window, bounds: Bounds<Pixels>, color: Hsla, flags: Flags) {
    let origin = point(bounds.origin.x, bounds.bottom() - px(2.));
    if flags.contains(Flags::UNDERCURL) {
        window.paint_underline(
            origin,
            bounds.size.width,
            &UnderlineStyle {
                thickness: px(1.),
                color: Some(color),
                wavy: true,
            },
        );
    } else if flags.intersects(Flags::DOTTED_UNDERLINE | Flags::DASHED_UNDERLINE) {
        let dash = if flags.contains(Flags::DOTTED_UNDERLINE) {
            px(1.)
        } else {
            px(3.)
        };
        let mut offset = px(0.);
        while offset < bounds.size.width {
            paint_rule(
                window,
                point(origin.x + offset, origin.y),
                dash.min(bounds.size.width - offset),
                color,
            );
            offset += dash * 2.;
        }
    } else {
        paint_rule(window, origin, bounds.size.width, color);
        if flags.contains(Flags::DOUBLE_UNDERLINE) {
            paint_rule(
                window,
                origin - point(px(0.), px(2.)),
                bounds.size.width,
                color,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_account_for_padding_and_clamp_selection() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(108.), px(80.)));
        let metrics = TerminalMetrics::new(bounds, px(8.), px(18.));
        assert_eq!((metrics.origin_x, metrics.origin_y), (px(22.), px(30.)));
        assert_eq!((metrics.cols, metrics.rows), (10, 3));
        assert_eq!(metrics.pixel_to_cell(point(px(21.), px(29.))), (0, 0));
        assert_eq!(metrics.pixel_to_cell(point(px(38.), px(48.))), (2, 1));
        assert_eq!(metrics.pixel_to_cell(point(px(110.), px(95.))), (9, 2));
    }

    #[test]
    fn window_coordinates_select_visible_and_scrolled_text() {
        use crate::SelectionType;

        let bounds = Bounds::new(point(px(180.), px(74.)), size(px(104.), px(74.)));
        let metrics = TerminalMetrics::new(bounds, px(8.), px(18.));
        let terminal = TerminalEngine::new(metrics.cols, metrics.rows);
        terminal.advance_bytes("old 中\r\nlive one\r\nnext two\r\nlast".as_bytes());

        let (col, row) = metrics.pixel_to_cell(point(px(220.), px(88.)));
        terminal.start_selection(col, row, SelectionType::Simple);
        let (col, row) = metrics.pixel_to_cell(point(px(196.), px(88.)));
        terminal.update_selection(col, row);
        assert_eq!(terminal.selected_text().as_deref(), Some("live"));

        terminal.scroll_lines(1);
        assert_eq!(terminal.snapshot().display_offset, 1);
        let (col, row) = metrics.pixel_to_cell(point(px(236.), px(88.)));
        terminal.start_selection(col, row, SelectionType::Simple);
        let (col, row) = metrics.pixel_to_cell(point(px(220.), px(106.)));
        terminal.update_selection(col, row);
        assert_eq!(terminal.selected_text().as_deref(), Some("中\nlive"));
    }

    #[test]
    fn text_segments_keep_columns_after_wide_and_combined_glyphs() {
        let engine = TerminalEngine::new(12, 1);
        engine.advance_bytes("ab界cdéXy\u{301}Z".as_bytes());
        let snapshot = engine.snapshot();
        let segments: Vec<_> = text_segments(&snapshot.cells)
            .map(|(col, cells)| {
                (
                    col,
                    cells.iter().map(|cell| cell.character).collect::<String>(),
                )
            })
            .collect();
        assert_eq!(
            segments,
            [
                (0, "ab"),
                (2, "界"),
                (4, "cd"),
                (6, "é"),
                (7, "X"),
                (8, "y"),
                (9, "Z")
            ]
            .map(|(col, text)| (col, text.to_owned()))
        );

        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(120.), px(40.)));
        let metrics = TerminalMetrics::new(bounds, px(8.), px(18.));
        assert_eq!(
            metrics.cell_bounds(2, 0, 2).right(),
            metrics.cell_bounds(4, 0, 1).left()
        );
    }
}

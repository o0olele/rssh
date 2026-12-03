use alacritty_terminal::term::{cell::Flags, color::Colors};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use gpui_kit::{Hsla, Rgba, rgb};

const OBSIDIAN_ANSI: [u32; 16] = [
    0x1E2430, 0xF87171, 0x4ADE80, 0xFACC15, 0x60A5FA, 0xC084FC, 0x2DD4BF, 0xCBD5E1, 0x475569,
    0xFCA5A5, 0x86EFAC, 0xFDE047, 0x93C5FD, 0xD8B4FE, 0x5EEAD4, 0xF8FAFC,
];

// GitHub Light High Contrast, Primer Primitives 7.10.0.
// https://cdn.jsdelivr.net/npm/@primer/primitives@7.10.0/dist/json/colors/light_high_contrast.json
const PORCELAIN_ANSI: [u32; 16] = [
    0x0E1116, 0xA0111F, 0x024C1A, 0x3F2200, 0x0349B4, 0x622CBC, 0x1B7C83, 0x66707B, 0x4B535D,
    0x86061D, 0x055D20, 0x4E2C00, 0x1168E3, 0x844AE7, 0x3192AA, 0x88929D,
];

// Alacritty's factor for deriving dim colors from normal colors.
const DIM_FACTOR: f32 = 0.66;

/// Canvas colors and default ANSI slots for a terminal theme.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalPalette {
    pub background: Hsla,
    pub foreground: Hsla,
    pub cursor: Hsla,
    pub selection_bg: Hsla,
    /// Normal slots 0–7 followed by bright slots 8–15.
    pub ansi: [Hsla; 16],
}

impl Default for TerminalPalette {
    fn default() -> Self {
        Self::obsidian_slate()
    }
}

impl TerminalPalette {
    pub fn obsidian_slate() -> Self {
        let cursor = rgb(0x5B9BFF).into();
        Self {
            background: rgb(0x0D0F13).into(),
            foreground: rgb(0xE6EDF5).into(),
            cursor,
            selection_bg: Hsla { a: 0.28, ..cursor },
            ansi: OBSIDIAN_ANSI.map(|value| rgb(value).into()),
        }
    }

    pub fn porcelain_mist() -> Self {
        let cursor = rgb(0x2563EB).into();
        Self {
            background: rgb(0xFAFBFD).into(),
            foreground: rgb(0x0F172A).into(),
            cursor,
            selection_bg: Hsla { a: 0.18, ..cursor },
            ansi: PORCELAIN_ANSI.map(|value| rgb(value).into()),
        }
    }

    /// Resolve an ANSI color using the theme defaults.
    pub fn resolve_color(&self, color: Color) -> Hsla {
        self.resolve_color_with_overrides(color, &Colors::default())
    }

    /// Resolve an ANSI color with any OSC overrides from the terminal.
    pub fn resolve_color_with_overrides(&self, color: Color, colors: &Colors) -> Hsla {
        match color {
            Color::Named(name) => self.named_color(name, colors),
            Color::Indexed(index) => self.indexed_color(index, colors),
            Color::Spec(value) => from_rgb(value),
        }
    }

    /// Resolve a foreground or underline color with the cell's SGR intensity.
    pub fn resolve_foreground(&self, color: Color, flags: Flags, colors: &Colors) -> Hsla {
        match (flags & Flags::DIM_BOLD, color) {
            (Flags::BOLD, Color::Named(name)) => self.named_color(name.to_bright(), colors),
            (Flags::BOLD, Color::Indexed(index @ 0..=7)) => self.indexed_color(index + 8, colors),
            (Flags::DIM, Color::Named(name)) => self.named_color(name.to_dim(), colors),
            (Flags::DIM_BOLD, Color::Named(NamedColor::Foreground))
                if colors[NamedColor::BrightForeground].is_none() =>
            {
                self.named_color(NamedColor::DimForeground, colors)
            }
            (Flags::DIM, Color::Indexed(index @ 0..=7)) => self.dim_ansi(index as usize, colors),
            (Flags::DIM, Color::Indexed(index @ 8..=15)) => self.indexed_color(index - 8, colors),
            (Flags::DIM, Color::Indexed(index)) => dim(self.indexed_color(index, colors)),
            (Flags::DIM | Flags::DIM_BOLD, Color::Spec(value)) => dim(from_rgb(value)),
            _ => self.resolve_color_with_overrides(color, colors),
        }
    }

    /// Return the displayed foreground and background, in that order.
    pub fn resolve_cell_colors(
        &self,
        fg: Color,
        bg: Color,
        flags: Flags,
        colors: &Colors,
    ) -> (Hsla, Hsla) {
        let fg = self.resolve_foreground(fg, flags, colors);
        let bg = self.resolve_color_with_overrides(bg, colors);
        if flags.contains(Flags::INVERSE) {
            (bg, fg)
        } else {
            (fg, bg)
        }
    }

    pub fn cursor_color(&self, colors: &Colors) -> Hsla {
        self.named_color(NamedColor::Cursor, colors)
    }

    fn named_color(&self, name: NamedColor, colors: &Colors) -> Hsla {
        use NamedColor::*;

        if let Some(color) = colors[name] {
            return from_rgb(color);
        }

        match name {
            Foreground => self.foreground,
            Background => self.background,
            Cursor => self.cursor,
            BrightForeground => self.named_color(Foreground, colors),
            DimForeground => dim(self.named_color(Foreground, colors)),
            DimBlack | DimRed | DimGreen | DimYellow | DimBlue | DimMagenta | DimCyan
            | DimWhite => {
                let index = name as usize - DimBlack as usize;
                dim(self.indexed_color(index as u8, colors))
            }
            Black | Red | Green | Yellow | Blue | Magenta | Cyan | White | BrightBlack
            | BrightRed | BrightGreen | BrightYellow | BrightBlue | BrightMagenta | BrightCyan
            | BrightWhite => self.ansi[name as usize],
        }
    }

    fn indexed_color(&self, index: u8, colors: &Colors) -> Hsla {
        if let Some(color) = colors[index as usize] {
            return from_rgb(color);
        }

        match index {
            0..=15 => self.ansi[index as usize],
            16..=231 => {
                const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let slot = usize::from(index - 16);
                from_rgb(Rgb {
                    r: STEPS[slot / 36],
                    g: STEPS[(slot / 6) % 6],
                    b: STEPS[slot % 6],
                })
            }
            232..=255 => {
                let level = 8 + 10 * (index - 232);
                from_rgb(Rgb {
                    r: level,
                    g: level,
                    b: level,
                })
            }
        }
    }

    fn dim_ansi(&self, normal_index: usize, colors: &Colors) -> Hsla {
        let dim_index = NamedColor::DimBlack as usize + normal_index;
        colors[dim_index].map_or_else(
            || dim(self.indexed_color(normal_index as u8, colors)),
            from_rgb,
        )
    }
}

fn from_rgb(value: Rgb) -> Hsla {
    rgb(u32::from_be_bytes([0, value.r, value.g, value.b])).into()
}

fn dim(color: Hsla) -> Hsla {
    let Rgba { r, g, b, a } = color.into();
    Rgba {
        r: r * DIM_FACTOR,
        g: g * DIM_FACTOR,
        b: b * DIM_FACTOR,
        a,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_canvas_and_selection_tokens() {
        for (palette, background, foreground, cursor, alpha) in [
            (
                TerminalPalette::obsidian_slate(),
                0x0D0F13,
                0xE6EDF5,
                0x5B9BFF,
                0.28,
            ),
            (
                TerminalPalette::porcelain_mist(),
                0xFAFBFD,
                0x0F172A,
                0x2563EB,
                0.18,
            ),
        ] {
            assert_eq!(palette.background, rgb(background).into());
            assert_eq!(palette.foreground, rgb(foreground).into());
            assert_eq!(palette.cursor, rgb(cursor).into());
            assert_eq!(
                palette.selection_bg,
                Hsla {
                    a: alpha,
                    ..palette.cursor
                }
            );
        }
    }

    #[test]
    fn ansi_slots_match_named_and_indexed_colors() {
        use NamedColor::*;
        let palette = TerminalPalette::obsidian_slate();
        let names = [
            Black,
            Red,
            Green,
            Yellow,
            Blue,
            Magenta,
            Cyan,
            White,
            BrightBlack,
            BrightRed,
            BrightGreen,
            BrightYellow,
            BrightBlue,
            BrightMagenta,
            BrightCyan,
            BrightWhite,
        ];
        for (index, name) in names.into_iter().enumerate() {
            let expected: Hsla = rgb(OBSIDIAN_ANSI[index]).into();
            assert_eq!(palette.resolve_color(Color::Named(name)), expected);
            assert_eq!(palette.resolve_color(Color::Indexed(index as u8)), expected);
        }
    }

    #[test]
    fn xterm_cube_grayscale_and_true_color() {
        let palette = TerminalPalette::default();
        for (index, hex) in [
            (16, 0x000000),
            (17, 0x00005F),
            (34, 0x00AF00),
            (196, 0xFF0000),
            (231, 0xFFFFFF),
            (232, 0x080808),
            (255, 0xEEEEEE),
        ] {
            assert_eq!(
                palette.resolve_color(Color::Indexed(index)),
                rgb(hex).into()
            );
        }
        assert_eq!(
            palette.resolve_color(Color::Spec(Rgb {
                r: 3,
                g: 72,
                b: 241
            })),
            rgb(0x0348F1).into()
        );
    }

    #[test]
    fn sgr_intensity_precedes_inverse() {
        let palette = TerminalPalette::default();
        let colors = Colors::default();
        let fg = Color::Named(NamedColor::Red);
        let bg = Color::Indexed(25);
        assert_eq!(
            palette.resolve_cell_colors(fg, bg, Flags::BOLD | Flags::INVERSE, &colors),
            (palette.resolve_color(bg), palette.ansi[9])
        );
        assert_eq!(
            palette.resolve_cell_colors(Color::Indexed(1), bg, Flags::BOLD, &colors),
            (palette.ansi[9], palette.resolve_color(bg))
        );
        let dim_red = palette.resolve_color(Color::Named(NamedColor::DimRed));
        assert_eq!(palette.resolve_foreground(fg, Flags::DIM, &colors), dim_red);
        assert_eq!(
            palette.resolve_foreground(Color::Indexed(1), Flags::DIM, &colors),
            dim_red
        );
        let normal_rgb: Rgba = palette.ansi[1].into();
        let dim_rgb: Rgba = dim_red.into();
        assert!((dim_rgb.r - normal_rgb.r * 0.66).abs() < 0.0001);
    }

    #[test]
    fn runtime_palette_overrides_follow_index_and_named_slots() {
        let palette = TerminalPalette::default();
        let mut colors = Colors::default();
        let custom = Rgb {
            r: 0x12,
            g: 0x34,
            b: 0x56,
        };
        let expected: Hsla = rgb(0x123456).into();
        colors[NamedColor::Red] = Some(custom);
        colors[NamedColor::Background] = Some(custom);
        colors[NamedColor::Cursor] = Some(custom);
        colors[197] = Some(custom);

        for color in [
            Color::Named(NamedColor::Red),
            Color::Named(NamedColor::Background),
            Color::Indexed(1),
            Color::Indexed(197),
        ] {
            assert_eq!(
                palette.resolve_color_with_overrides(color, &colors),
                expected
            );
        }
        assert_eq!(palette.cursor_color(&colors), expected);
        assert_eq!(
            palette.resolve_foreground(Color::Indexed(1), Flags::DIM, &colors),
            dim(expected)
        );
    }
}

//! The web client's colour tokens (web/src/styles.css) for the terminal, in
//! truecolor, the 256-colour palette or no colour at all (`NO_COLOR`).

use ratatui::style::{Color, Modifier, Style};

use crate::config::{Theme, parse_color};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    True,
    Ansi256,
    /// `NO_COLOR`: only bold, dim, italic and reverse.
    None,
}

impl Depth {
    /// `NO_COLOR` (any value but empty) wins; `COLORTERM=truecolor|24bit`
    /// means 24-bit colour; anything else gets the 256-colour palette.
    pub fn detect() -> Depth {
        Self::from_env(
            std::env::var_os("NO_COLOR").as_deref(),
            std::env::var("COLORTERM").ok().as_deref(),
        )
    }

    pub fn from_env(no_color: Option<&std::ffi::OsStr>, colorterm: Option<&str>) -> Depth {
        if no_color.is_some_and(|v| !v.is_empty()) {
            return Depth::None;
        }
        match colorterm.map(str::to_ascii_lowercase).as_deref() {
            Some("truecolor" | "24bit") => Depth::True,
            _ => Depth::Ansi256,
        }
    }
}

type Rgb = (u8, u8, u8);

/// One set of tokens, named like the CSS variables.
pub struct Tokens {
    pub canvas: Rgb,
    pub chrome: Rgb,
    pub raised: Rgb,
    pub inset: Rgb,
    pub line: Rgb,
    pub text: Rgb,
    pub text2: Rgb,
    pub text3: Rgb,
    pub need: Rgb,
    pub work: Rgb,
    pub ok: Rgb,
    pub bad: Rgb,
}

/// `:root` in web/src/styles.css. Translucent lines are mixed onto the canvas.
pub const DARK: Tokens = Tokens {
    canvas: (0x13, 0x11, 0x0e),
    chrome: (0x19, 0x16, 0x12),
    raised: (0x20, 0x1c, 0x17),
    inset: (0x0e, 0x0c, 0x0a),
    line: (0x35, 0x30, 0x2a),
    text: (0xf1, 0xea, 0xde),
    text2: (0xb3, 0xa7, 0x96),
    text3: (0x8a, 0x7e, 0x6e),
    need: (0xe0, 0xb0, 0x56),
    work: (0xd9, 0xcf, 0xc1),
    ok: (0x8c, 0xc4, 0x9a),
    bad: (0xec, 0x6f, 0x62),
};

/// The light theme block of web/src/styles.css.
pub const LIGHT: Tokens = Tokens {
    canvas: (0xfc, 0xfa, 0xf6),
    chrome: (0xf5, 0xf0, 0xe8),
    raised: (0xf0, 0xe9, 0xde),
    inset: (0xf7, 0xf2, 0xea),
    line: (0xdc, 0xd4, 0xc8),
    text: (0x1f, 0x1a, 0x13),
    text2: (0x5b, 0x50, 0x44),
    text3: (0x7f, 0x73, 0x66),
    need: (0xb0, 0x7a, 0x12),
    work: (0x5b, 0x50, 0x44),
    ok: (0x2d, 0x80, 0x48),
    bad: (0xc4, 0x36, 0x2a),
};

/// The nearest xterm 256-colour index: the 6x6x6 cube or the grey ramp.
pub fn ansi256((r, g, b): Rgb) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let near = |v: u8| {
        (0..6)
            .min_by_key(|&i| (LEVELS[i] as i32 - v as i32).abs())
            .unwrap()
    };
    let (ri, gi, bi) = (near(r), near(g), near(b));
    let cube = (LEVELS[ri], LEVELS[gi], LEVELS[bi]);
    let avg = (r as u32 + g as u32 + b as u32) / 3;
    let gi_ramp = ((avg.saturating_sub(8)) / 10).min(23) as u8;
    let grey = 8 + 10 * gi_ramp;
    let dist = |(a, b2, c): Rgb| {
        let d = |x: u8, y: u8| (x as i32 - y as i32).pow(2);
        d(a, r) + d(b2, g) + d(c, b)
    };
    if dist((grey, grey, grey)) < dist(cube) {
        232 + gi_ramp
    } else {
        16 + 36 * ri as u8 + 6 * gi as u8 + bi as u8
    }
}

/// A colour at `depth`: RGB is quantised for 256 colours and dropped without colour.
pub fn at(c: Color, depth: Depth) -> Color {
    match (depth, c) {
        (Depth::None, _) => Color::Reset,
        (Depth::Ansi256, Color::Rgb(r, g, b)) => Color::Indexed(ansi256((r, g, b))),
        _ => c,
    }
}

/// Values older perch versions wrote as defaults: they follow the tokens now.
const OLD_DEFAULTS: &[&str] = &[
    "#7aa2f7", "#3b8eff", "#e0af68", "#9ece6a", "#f7768e", "#565f89", "#3b4261",
];

/// A theme field: empty, "auto" or an old default means the token.
fn pick(field: &str, token: Rgb, depth: Depth) -> Color {
    let f = field.trim();
    let c = if f.is_empty() || f == "auto" || OLD_DEFAULTS.contains(&f) {
        Color::Rgb(token.0, token.1, token.2)
    } else {
        parse_color(f)
    };
    at(c, depth)
}

/// Resolved theme colours, so rendering doesn't parse strings every frame.
#[derive(Clone, Copy)]
pub struct Palette {
    pub depth: Depth,
    /// The amber of the mark, primary buttons and everything that needs you.
    pub accent: Color,
    pub attention: Color,
    pub working: Color,
    pub done: Color,
    pub error: Color,
    pub muted: Color,
    pub border: Color,
    pub sidebar_bg: Color,
    pub status_bg: Color,
    pub canvas: Color,
    pub raised: Color,
    pub inset: Color,
    pub text: Color,
    pub text2: Color,
}

impl Palette {
    pub fn from(t: &Theme) -> Palette {
        Self::with_depth(t, Depth::detect())
    }

    pub fn with_depth(t: &Theme, depth: Depth) -> Palette {
        let k = if t.variant == "light" { &LIGHT } else { &DARK };
        let tok = |c: Rgb| at(Color::Rgb(c.0, c.1, c.2), depth);
        Palette {
            depth,
            accent: pick(&t.accent, k.need, depth),
            attention: pick(&t.attention, k.need, depth),
            working: pick(&t.working, k.work, depth),
            done: pick(&t.done, k.ok, depth),
            error: pick(&t.error, k.bad, depth),
            muted: pick(&t.muted, k.text3, depth),
            border: pick(&t.border, k.line, depth),
            sidebar_bg: pick(&t.sidebar_bg, k.chrome, depth),
            status_bg: pick(&t.status_bg, k.chrome, depth),
            canvas: tok(k.canvas),
            raised: tok(k.raised),
            inset: tok(k.inset),
            text: tok(k.text),
            text2: tok(k.text2),
        }
    }

    pub fn colored(&self) -> bool {
        self.depth != Depth::None
    }

    /// A selected row: the accent behind dark ink, or reverse video without colour.
    pub fn selected(&self) -> Style {
        if self.colored() {
            Style::default()
                .fg(at(Color::Rgb(0x1b, 0x13, 0x00), self.depth))
                .bg(self.accent)
        } else {
            Style::default().add_modifier(Modifier::REVERSED)
        }
    }

    /// The red Bypass badge (white on red; reverse + bold without colour).
    pub fn bypass(&self) -> Style {
        if self.colored() {
            Style::default()
                .fg(at(Color::Rgb(0xff, 0xff, 0xff), self.depth))
                .bg(self.error)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        }
    }

    /// The amber Auto badge.
    pub fn auto(&self) -> Style {
        Style::default()
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_follows_no_color_then_colorterm() {
        use std::ffi::OsStr;
        assert_eq!(
            Depth::from_env(Some(OsStr::new("1")), Some("truecolor")),
            Depth::None
        );
        assert_eq!(
            Depth::from_env(Some(OsStr::new("")), Some("24bit")),
            Depth::True
        );
        assert_eq!(Depth::from_env(None, Some("truecolor")), Depth::True);
        assert_eq!(Depth::from_env(None, None), Depth::Ansi256);
    }

    #[test]
    fn quantises_to_the_cube_or_the_grey_ramp() {
        assert_eq!(ansi256((0, 0, 0)), 16);
        assert_eq!(ansi256((255, 255, 255)), 231);
        assert_eq!(ansi256((255, 0, 0)), 196);
        // The dark canvas lands on a near-black grey.
        assert_eq!(ansi256(DARK.canvas), 232);
        // Amber stays amber.
        assert_eq!(ansi256(DARK.need), 179);
    }

    #[test]
    fn old_defaults_follow_the_tokens_and_custom_colours_stay() {
        let mut t = Theme {
            accent: "#7aa2f7".into(),
            ..Theme::default()
        };
        let p = Palette::with_depth(&t, Depth::True);
        assert_eq!(p.accent, Color::Rgb(0xe0, 0xb0, 0x56));
        t.accent = "#ff0000".into();
        t.variant = "light".into();
        let p = Palette::with_depth(&t, Depth::True);
        assert_eq!(p.accent, Color::Rgb(255, 0, 0));
        assert_eq!(p.done, Color::Rgb(0x2d, 0x80, 0x48));
        let p = Palette::with_depth(&t, Depth::None);
        assert_eq!(p.accent, Color::Reset);
        assert!(p.selected().add_modifier.contains(Modifier::REVERSED));
    }
}

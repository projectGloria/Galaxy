//! The GALAXY block-letter logo: solid letters in a gradient of the app icon's colors, with a double-line
//! outline shadow one cell down and right.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Icon palette, left to right: aqua, cyan, blue, indigo.
pub const STOPS: [(u8, u8, u8); 4] = [(0x5e, 0xf0, 0xf2), (0x22, 0xc8, 0xe0), (0x2e, 0x8b, 0xe8), (0x3a, 0x56, 0xd8)];

const GLYPH_W: usize = 8;
const GLYPH_H: usize = 6;
const GAP: usize = 1;

const G: [&str; GLYPH_H] = [" ██████ ", "██      ", "██  ████", "██    ██", "██    ██", " ██████ "];
const A: [&str; GLYPH_H] = [" ██████ ", "██    ██", "██    ██", "████████", "██    ██", "██    ██"];
const L: [&str; GLYPH_H] = ["██      ", "██      ", "██      ", "██      ", "██      ", "████████"];
const X: [&str; GLYPH_H] = ["██    ██", " ██  ██ ", "  ████  ", "  ████  ", " ██  ██ ", "██    ██"];
const Y: [&str; GLYPH_H] = ["██    ██", " ██  ██ ", "  ████  ", "   ██   ", "   ██   ", "   ██   "];

pub const WIDTH: usize = 6 * GLYPH_W + 5 * GAP + 1;
pub const HEIGHT: usize = GLYPH_H + 1;

pub fn gradient(t: f32) -> Color {
    let t = t.clamp(0.0, 1.0) * (STOPS.len() - 1) as f32;
    let i = (t.floor() as usize).min(STOPS.len() - 2);
    let f = t - i as f32;
    let (a, b) = (STOPS[i], STOPS[i + 1]);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * f).round() as u8;
    Color::Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn darken(c: Color, k: f32) -> Color {
    match c {
        Color::Rgb(r, g, b) => Color::Rgb((r as f32 * k) as u8, (g as f32 * k) as u8, (b as f32 * k) as u8),
        c => c,
    }
}

pub fn lines() -> Vec<Line<'static>> {
    let (w, h) = (WIDTH, HEIGHT);
    let mut fill = vec![vec![false; w]; h];
    for (i, g) in [G, A, L, A, X, Y].iter().enumerate() {
        for (y, row) in g.iter().enumerate() {
            for (x, c) in row.chars().enumerate() {
                if c == '█' {
                    fill[y][i * (GLYPH_W + GAP) + x] = true;
                }
            }
        }
    }
    let shadow = |x: isize, y: isize| -> bool {
        x >= 1 && y >= 1 && (x as usize) < w && (y as usize) < h && fill[y as usize - 1][x as usize - 1]
    };
    let mut out = Vec::with_capacity(h);
    for (y, row) in fill.iter().enumerate() {
        let mut spans = Vec::with_capacity(w);
        for (x, &filled) in row.iter().enumerate() {
            let color = gradient(x as f32 / (w - 1) as f32);
            if filled {
                spans.push(Span::styled("█", Style::new().fg(color)));
                continue;
            }
            let (xi, yi) = (x as isize, y as isize);
            if !shadow(xi, yi) {
                spans.push(Span::raw(" "));
                continue;
            }
            let (u, d, l, r) = (!shadow(xi, yi - 1), !shadow(xi, yi + 1), !shadow(xi - 1, yi), !shadow(xi + 1, yi));
            let ch = match (u, d, l, r) {
                (true, false, true, false) => "╔",
                (true, false, false, true) => "╗",
                (false, true, true, false) => "╚",
                (false, true, false, true) => "╝",
                (false, false, false, false) => " ",
                (true, _, _, _) | (_, true, _, _) if !(l && r) => "═",
                _ => "║",
            };
            spans.push(Span::styled(ch, Style::new().fg(darken(color, 0.55))));
        }
        out.push(Line::from(spans));
    }
    out
}

//! The welcome banner: the script f plotted in braille cells with the sunset spectrum along
//! the stroke, the name, the slogan, and what this session is — ported from brand.py.

use super::palette::{self, Palette};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub const MARK: [&str; 6] = ["   ⢰⠋⢳", "   ⢸ ⡼", "   ⣼⠞⠁", "⣠⠴⠚⣇⣠⠤⠖⠒⠂", " ⡴⢋⡇", " ⢧⡼"];
// how far along the stroke each cell is: 0 the left tip, z the right one
pub const ALONG: [&str; 6] = ["   eca", "   g 7", "   i55", "123wwxyzz", " tvv", " ro"];
pub const WIDTH: usize = 13;
pub const NAME: &str = "Freehand";
pub const SLOGAN: &str = "Give the model a freehand!";
const SCALE: &str = "0123456789abcdefghijklmnopqrstuvwxyz";

fn mark(p: &Palette) -> Vec<Vec<Span<'static>>> {
    let stops = p.spectrum();
    let mut rows = Vec::new();
    for (cells, along) in MARK.iter().zip(ALONG.iter()) {
        let mut spans = Vec::new();
        for (ch, at) in cells.chars().zip(along.chars()) {
            if ch == ' ' {
                spans.push(Span::raw(" "));
            } else {
                let t = SCALE.find(at).unwrap_or(0) as f64 / (SCALE.len() - 1) as f64;
                let color = palette::ramp(&stops, t);
                spans.push(Span::styled(
                    ch.to_string(),
                    Style::default().fg(palette_color(&color)),
                ));
            }
        }
        // pad to WIDTH
        let used: usize = cells.chars().count();
        if used < WIDTH {
            spans.push(Span::raw(" ".repeat(WIDTH - used)));
        }
        rows.push(spans);
    }
    rows
}

fn palette_color(hex: &str) -> ratatui::style::Color {
    let r = u8::from_str_radix(&hex[1..3], 16).unwrap_or(0);
    let g = u8::from_str_radix(&hex[3..5], 16).unwrap_or(0);
    let b = u8::from_str_radix(&hex[5..7], 16).unwrap_or(0);
    ratatui::style::Color::Rgb(r, g, b)
}

/// The welcome, one Line per terminal row: the mark beside the name, the slogan and `lines`.
/// Without enough width the same text stands alone, un-drawn.
pub fn banner(
    p: &Palette,
    version: &str,
    lines: Vec<Vec<Span<'static>>>,
    width: u16,
) -> Vec<Line<'static>> {
    let drawn = width as usize >= WIDTH + 24;
    let dim = Style::default().fg(p.color("dim"));
    let mut head = vec![
        Span::styled(NAME, Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("  v{version}"), dim),
    ];
    head.truncate(2);
    let slogan = vec![Span::styled(
        SLOGAN,
        Style::default()
            .fg(p.color("dim"))
            .add_modifier(Modifier::ITALIC),
    )];
    let mut beside: Vec<Vec<Span<'static>>> = vec![vec![], head, slogan, vec![]];
    beside.extend(lines);
    if !drawn {
        return beside[1..]
            .iter()
            .map(|spans| {
                let mut row = vec![Span::raw("  ")];
                row.extend(spans.clone());
                Line::from(row)
            })
            .collect();
    }
    let drawing = mark(p);
    let mut rows = Vec::new();
    let total = drawing.len().max(beside.len());
    for i in 0..total {
        let mut spans = vec![Span::raw("  ")];
        if i < drawing.len() {
            spans.extend(drawing[i].clone());
        } else {
            spans.push(Span::raw(" ".repeat(WIDTH)));
        }
        if i < beside.len() && !beside[i].is_empty() {
            spans.push(Span::raw("   "));
            spans.extend(beside[i].clone());
        }
        rows.push(Line::from(spans));
    }
    rows
}

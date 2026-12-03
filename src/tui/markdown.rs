use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::ThemeSet;
use syntect::parsing::SyntaxSet;
use unicode_width::UnicodeWidthStr;

static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
static THEMES: OnceLock<ThemeSet> = OnceLock::new();

#[derive(Default)]
struct Renderer {
    out: Vec<Line<'static>>,
    cur: Vec<Span<'static>>,
    bold: bool,
    italic: bool,
    code: bool,
    link: bool,
    list_depth: usize,
    item_open: bool,
    quote_depth: usize,
    in_code_block: bool,
    code_lang: String,
    code_text: String,
    table_rows: Vec<Vec<String>>,
    table_row: Vec<String>,
    table_cell: String,
    in_table_cell: bool,
}

impl Renderer {
    fn style(&self) -> Style {
        let mut style = Style::default();
        if self.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.italic {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.link {
            style = style.add_modifier(Modifier::UNDERLINED).fg(Color::Cyan);
        }
        if self.code {
            style = style.fg(Color::Yellow);
        }
        style
    }

    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.in_code_block {
            self.code_text.push_str(text);
        } else if self.in_table_cell {
            self.table_cell.push_str(text);
        } else {
            self.cur.push(Span::styled(text.to_string(), self.style()));
        }
    }

    fn start_line_prefix(&mut self) {
        if !self.cur.is_empty() {
            return;
        }
        let mut prefix = String::new();
        prefix.push_str(&"> ".repeat(self.quote_depth));
        if self.item_open {
            prefix.push_str(&"  ".repeat(self.list_depth));
        }
        if !prefix.is_empty() {
            self.cur.push(Span::raw(prefix));
        }
    }

    fn finish_line(&mut self) {
        if !self.cur.is_empty() {
            self.out.push(Line::from(std::mem::take(&mut self.cur)));
        }
    }

    fn blank(&mut self) {
        self.finish_line();
        if !matches!(self.out.last(), Some(l) if l.spans.is_empty()) {
            self.out.push(Line::default());
        }
    }

    fn finish_table(&mut self) {
        if self.table_rows.is_empty() {
            return;
        }
        let cols = self.table_rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0; cols];
        for row in &self.table_rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(UnicodeWidthStr::width(cell.as_str()));
            }
        }
        for (row_n, row) in self.table_rows.iter().enumerate() {
            let mut text = String::new();
            for (i, width_cell) in widths.iter().enumerate() {
                if i > 0 {
                    text.push_str(" | ");
                }
                let cell = row.get(i).map(String::as_str).unwrap_or("");
                text.push_str(cell);
                let pad = width_cell.saturating_sub(UnicodeWidthStr::width(cell));
                text.push_str(&" ".repeat(pad));
            }
            self.out.push(Line::from(text));
            if row_n == 0 {
                let sep = widths
                    .iter()
                    .map(|w| "-".repeat((*w).max(3)))
                    .collect::<Vec<_>>()
                    .join("-+-");
                self.out.push(Line::from(sep));
            }
        }
        self.table_rows.clear();
        self.blank();
    }
}

use std::sync::RwLock;

/// The active palette's syntax roles, installed by the TUI on startup and on /theme changes.
/// Keys are the base16-ocean semantic colors syntect emits; values are our palette hexes.
type RoleEntry = ((u8, u8, u8), (u8, u8, u8), bool);
type RoleMap = Vec<RoleEntry>;
static ROLES: RwLock<Option<RoleMap>> = RwLock::new(None);

fn hex_rgb(hex: &str) -> (u8, u8, u8) {
    let h = hex.trim_start_matches('#');
    (
        u8::from_str_radix(h.get(0..2).unwrap_or("00"), 16).unwrap_or(0),
        u8::from_str_radix(h.get(2..4).unwrap_or("00"), 16).unwrap_or(0),
        u8::from_str_radix(h.get(4..6).unwrap_or("00"), 16).unwrap_or(0),
    )
}

/// Map base16-ocean's semantic colors onto the active palette roles (style.py syntax_theme):
/// comments -> dim italic, keywords -> accent, strings -> str, numbers -> num,
/// functions/types -> code, errors -> err. Italic flags mark comment-mapped spans.
pub fn set_palette(pal: &super::palette::Palette) {
    let pairs: Vec<(&str, &str, bool)> = vec![
        ("#65737e", &pal.dim, true),     // comments (base03)
        ("#b48ead", &pal.accent, false), // keywords (base0E)
        ("#a3be8c", &pal.str_, false),   // strings (base0B)
        ("#d08770", &pal.num, false),    // numbers/constants (base09)
        ("#8fa1b3", &pal.code, false),   // functions/types (base0D)
        ("#bf616a", &pal.err, false),    // errors/deletions (base08)
        ("#ebcb8b", &pal.num, false),    // yellow constants (base0A)
        ("#96b5b4", &pal.code, false),   // cyan operators/types (base0C)
        ("#4f5b66", &pal.dim, true),     // secondary comment gray (base02)
        ("#c0c5ce", &pal.text, false),   // plain foreground (base05)
        ("#a7adba", &pal.text, false),   // secondary foreground (base04)
        ("#ab7967", &pal.num, false),    // brown constants (base0F)
    ];
    let mapped = pairs
        .iter()
        .map(|(from, to, italic)| (hex_rgb(from), hex_rgb(to), *italic))
        .collect();
    if let Ok(mut slot) = ROLES.write() {
        *slot = Some(mapped);
    }
}

fn remap(r: u8, g: u8, b: u8) -> ((u8, u8, u8), bool) {
    if let Ok(slot) = ROLES.read()
        && let Some(map) = slot.as_ref()
    {
        // nearest-entry match tolerates syntect's slight theme variations
        let mut best: Option<&RoleEntry> = None;
        let mut best_d = i64::MAX;
        for entry in map.iter() {
            let (fr, fg, fb) = entry.0;
            let d = (r as i64 - fr as i64).pow(2)
                + (g as i64 - fg as i64).pow(2)
                + (b as i64 - fb as i64).pow(2);
            if d < best_d {
                best_d = d;
                best = Some(entry);
            }
        }
        if let Some(entry) = best
            && best_d < 1600
        {
            return (entry.1, entry.2);
        }
    }
    ((r, g, b), false)
}

fn highlight_code(code: &str, lang: &str) -> Vec<Line<'static>> {
    let syntaxes = SYNTAXES.get_or_init(SyntaxSet::load_defaults_newlines);
    let themes = THEMES.get_or_init(ThemeSet::load_defaults);
    let theme = themes
        .themes
        .get("base16-ocean.dark")
        .or_else(|| themes.themes.values().next());
    let Some(theme) = theme else {
        return code.lines().map(|l| Line::from(l.to_string())).collect();
    };
    let syntax = if lang.is_empty() {
        syntaxes.find_syntax_plain_text()
    } else {
        syntaxes
            .find_syntax_by_token(lang)
            .unwrap_or_else(|| syntaxes.find_syntax_plain_text())
    };
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut out = Vec::new();
    for line in code.lines() {
        match highlighter.highlight_line(line, syntaxes) {
            Ok(parts) => out.push(Line::from(
                parts
                    .into_iter()
                    .map(|(style, text)| {
                        let ((r, g, b), italic) =
                            remap(style.foreground.r, style.foreground.g, style.foreground.b);
                        let mut st = Style::default().fg(Color::Rgb(r, g, b));
                        if italic {
                            st = st.add_modifier(Modifier::ITALIC);
                        }
                        Span::styled(text.to_string(), st)
                    })
                    .collect::<Vec<_>>(),
            )),
            Err(_) => out.push(Line::from(line.to_string())),
        }
    }
    if code.ends_with('\n') {
        out.push(Line::default());
    }
    out
}

fn wrap_spans(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let total: usize = line
        .spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    if total <= width {
        return vec![line];
    }
    let mut out = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for span in line.spans {
        let style = span.style;
        let mut piece = String::new();
        for c in span.content.chars() {
            let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if used + w > width && used > 0 {
                if !piece.is_empty() {
                    cur.push(Span::styled(std::mem::take(&mut piece), style));
                }
                out.push(Line::from(std::mem::take(&mut cur)));
                used = 0;
            }
            piece.push(c);
            used += w;
        }
        if !piece.is_empty() {
            cur.push(Span::styled(piece, style));
        }
    }
    if !cur.is_empty() {
        out.push(Line::from(cur));
    }
    out
}

fn wrap_lines(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return lines;
    }
    lines
        .into_iter()
        .flat_map(|line| wrap_spans(line, width))
        .collect()
}

pub fn render_markdown(text: &str, width: usize) -> Vec<Line<'static>> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_SMART_PUNCTUATION;
    let parser = Parser::new_ext(text, options);
    let mut r = Renderer::default();
    for ev in parser {
        match ev {
            Event::Start(Tag::Paragraph) => r.start_line_prefix(),
            Event::End(TagEnd::Paragraph) => {
                if r.item_open {
                    r.finish_line();
                } else {
                    r.blank();
                }
            }
            Event::Start(Tag::Heading { .. }) => {
                r.bold = true;
                r.start_line_prefix();
            }
            Event::End(TagEnd::Heading(_)) => {
                r.bold = false;
                r.blank();
            }
            Event::Start(Tag::BlockQuote(_)) => {
                r.finish_line();
                r.quote_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                r.quote_depth = r.quote_depth.saturating_sub(1);
                r.blank();
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                r.finish_line();
                r.in_code_block = true;
                r.code_lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                r.code_text.clear();
            }
            Event::End(TagEnd::CodeBlock) => {
                r.in_code_block = false;
                let code = std::mem::take(&mut r.code_text);
                let lang = std::mem::take(&mut r.code_lang);
                r.out.extend(highlight_code(&code, &lang));
                r.blank();
            }
            Event::Start(Tag::List(_)) => {
                r.finish_line();
                r.list_depth += 1;
            }
            Event::End(TagEnd::List(_)) => {
                r.list_depth = r.list_depth.saturating_sub(1);
                if r.list_depth == 0 {
                    r.blank();
                }
            }
            Event::Start(Tag::Item) => {
                r.finish_line();
                r.item_open = true;
                let mut prefix = "> ".repeat(r.quote_depth);
                prefix.push_str(&"  ".repeat(r.list_depth.saturating_sub(1)));
                if !prefix.is_empty() {
                    r.cur.push(Span::raw(prefix));
                }
                r.cur.push(Span::raw("• "));
            }
            Event::End(TagEnd::Item) => {
                r.finish_line();
                r.item_open = false;
            }
            Event::Start(Tag::Table(_)) => {
                r.finish_line();
                r.table_rows.clear();
            }
            Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => r.table_row.clear(),
            Event::Start(Tag::TableCell) => {
                r.table_cell.clear();
                r.in_table_cell = true;
            }
            Event::End(TagEnd::TableCell) => {
                r.in_table_cell = false;
                r.table_row.push(std::mem::take(&mut r.table_cell));
            }
            Event::End(TagEnd::TableHead) | Event::End(TagEnd::TableRow) => {
                if !r.table_row.is_empty() {
                    r.table_rows.push(std::mem::take(&mut r.table_row));
                }
            }
            Event::End(TagEnd::Table) => r.finish_table(),
            Event::Start(Tag::Strong) => r.bold = true,
            Event::End(TagEnd::Strong) => r.bold = false,
            Event::Start(Tag::Emphasis) => r.italic = true,
            Event::End(TagEnd::Emphasis) => r.italic = false,
            Event::Start(Tag::Link { .. }) => r.link = true,
            Event::End(TagEnd::Link) => r.link = false,
            Event::InlineHtml(t) | Event::Text(t) => r.push_text(&t),
            Event::Code(t) => {
                r.code = true;
                r.push_text(&t);
                r.code = false;
            }
            Event::SoftBreak | Event::HardBreak => {
                if r.in_code_block {
                    r.code_text.push('\n');
                } else if r.in_table_cell {
                    r.table_cell.push(' ');
                } else {
                    r.finish_line();
                }
            }
            Event::Rule => {
                r.blank();
                r.out.push(Line::from("─".repeat(width.clamp(8, 80))));
                r.blank();
            }
            Event::Html(t) | Event::InlineMath(t) | Event::DisplayMath(t) => r.push_text(&t),
            _ => {}
        }
    }
    r.finish_table();
    r.finish_line();
    wrap_lines(r.out, width)
}

pub fn syntect_available() -> bool {
    SYNTAXES.get_or_init(SyntaxSet::load_defaults_newlines);
    true
}

pub fn strip_markup_styles(lines: &mut [Line<'static>]) {
    for l in lines {
        for s in &mut l.spans {
            s.style = Style::default().add_modifier(Modifier::empty())
        }
    }
}

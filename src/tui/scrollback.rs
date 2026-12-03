use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub struct Scrollback {
    pub lines: Vec<Line<'static>>,
    pub scroll: usize,
    pub max_lines: usize,
}

impl Scrollback {
    pub fn new(max_lines: usize) -> Self {
        Self {
            lines: Vec::new(),
            scroll: 0,
            max_lines,
        }
    }
    pub fn push(&mut self, line: Line<'static>) {
        self.lines.push(line);
        if self.lines.len() > self.max_lines {
            let extra = self.lines.len() - self.max_lines;
            self.lines.drain(..extra);
            self.scroll = self.scroll.saturating_sub(extra)
        }
    }
    pub fn extend(&mut self, lines: impl IntoIterator<Item = Line<'static>>) {
        for l in lines {
            self.push(l)
        }
    }
    pub fn page(&mut self, delta: isize) {
        self.scroll = (self.scroll as isize + delta).max(0) as usize
    }
    pub fn bottom(&mut self, height: usize) {
        self.scroll = 0;
        let _ = height;
    }
    pub fn copy_text(&self) -> String {
        // Preserve indentation exactly; do not trim leading spaces while copying.
        self.lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    pub fn width_of(line: &Line) -> usize {
        line.spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
            .sum()
    }
}

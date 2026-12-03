use ratatui::text::Line;
use std::collections::{HashMap, VecDeque};
use unicode_width::UnicodeWidthStr;

#[derive(Clone)]
struct ScrollBlock {
    id: u64,
    text: String,
    markdown: bool,
    stream: bool,
}

/// Bounded, virtualized scrollback. Logical blocks retain their source text; terminal-width wrapping is cached per
/// block and width. Rendering a viewport therefore touches only the blocks needed for that viewport (plus newly
/// exposed blocks while scrolling), rather than reflowing the whole session on every SIGWINCH.
pub struct Scrollback {
    blocks: VecDeque<ScrollBlock>,
    cache: HashMap<(u64, usize), Vec<Line<'static>>>,
    cache_order: VecDeque<(u64, usize)>,
    pub scroll: usize,
    pub max_lines: usize,
    max_bytes: usize,
    bytes: usize,
    next_id: u64,
    render_computations: usize,
}

impl Scrollback {
    pub fn new(max_lines: usize) -> Self {
        Self {
            blocks: VecDeque::new(),
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            scroll: 0,
            max_lines,
            max_bytes: 16 * 1024 * 1024,
            bytes: 0,
            next_id: 1,
            render_computations: 0,
        }
    }

    pub fn push(&mut self, line: Line<'static>) {
        let text = line
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>();
        self.push_text(text);
    }

    pub fn push_text(&mut self, text: impl Into<String>) {
        self.push_block(text.into(), false);
    }

    pub fn push_markdown(&mut self, text: impl Into<String>) {
        self.push_block(text.into(), true);
    }

    /// Append into the active streaming block instead of fragmenting scrollback with one
    /// markdown block per token. The wrapped cache for the block is invalidated per update.
    pub fn set_stream(&mut self, text: &str, markdown: bool) {
        if let Some(back) = self.blocks.back_mut()
            && back.stream
        {
            self.bytes = self.bytes.saturating_sub(back.text.len());
            back.text = text.to_string();
            self.bytes += back.text.len();
            let id = back.id;
            self.cache.retain(|(k, _), _| *k != id);
            return;
        }
        let bytes = text.len();
        let id = self.next_id;
        self.next_id += 1;
        self.blocks.push_back(ScrollBlock {
            id,
            text: text.to_string(),
            markdown,
            stream: true,
        });
        self.bytes += bytes;
        self.prune();
    }

    pub fn end_stream(&mut self) {
        if let Some(back) = self.blocks.back_mut()
            && back.stream
        {
            back.stream = false;
        }
    }

    pub fn streaming(&self) -> bool {
        self.blocks.back().is_some_and(|b| b.stream)
    }

    fn push_block(&mut self, mut text: String, markdown: bool) {
        if text.len() > self.max_bytes / 4 {
            let keep = self.max_bytes / 4;
            let mut boundary = text.len().saturating_sub(keep);
            while !text.is_char_boundary(boundary) {
                boundary += 1;
            }
            text = format!("…[older output omitted]\n{}", &text[boundary..]);
        }
        let bytes = text.len();
        let id = self.next_id;
        self.next_id += 1;
        self.blocks.push_back(ScrollBlock {
            id,
            text,
            markdown,
            stream: false,
        });
        self.bytes += bytes;
        self.prune();
    }

    fn prune(&mut self) {
        while self.blocks.len() > self.max_lines || self.bytes > self.max_bytes {
            let Some(old) = self.blocks.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(old.text.len());
            self.cache.retain(|(id, _), _| *id != old.id);
            self.cache_order.retain(|(id, _)| *id != old.id);
            self.scroll = self.scroll.saturating_sub(1);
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

    fn render_block(&mut self, block: &ScrollBlock, width: usize) -> Vec<Line<'static>> {
        let key = (block.id, width);
        if let Some(lines) = self.cache.get(&key) {
            return lines.clone();
        }
        let lines = if block.markdown {
            super::markdown::render_markdown(&block.text, width)
        } else {
            wrap_plain(&block.text, width)
        };
        self.render_computations += 1;
        self.cache.insert(key, lines.clone());
        self.cache_order.push_back(key);
        while self.cache_order.len() > 768 {
            if let Some(old) = self.cache_order.pop_front() {
                self.cache.remove(&old);
            }
        }
        lines
    }

    /// Render only the currently visible wrapped lines. `scroll` is a count of wrapped lines hidden below the
    /// viewport. Blocks outside the viewport are not rendered until scrolling exposes them.
    pub fn visible_lines(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        if height == 0 {
            return Vec::new();
        }
        let width = width.max(1);
        let mut remaining_skip = self.scroll;
        let mut needed = height;
        let mut pieces: Vec<(usize, usize, usize, Vec<Line<'static>>)> = Vec::new();
        for index in (0..self.blocks.len()).rev() {
            let block = self.blocks[index].clone();
            let lines = self.render_block(&block, width);
            let len = lines.len();
            if remaining_skip >= len {
                remaining_skip -= len;
                continue;
            }
            let end = len - remaining_skip;
            remaining_skip = 0;
            let take = needed.min(end);
            pieces.push((index, end, take, lines));
            needed -= take;
            if needed == 0 {
                break;
            }
        }
        self.scroll = self.scroll.saturating_sub(remaining_skip);
        let mut out = Vec::new();
        for (_, end, take, lines) in pieces.into_iter().rev() {
            out.extend(lines[end - take..end].iter().cloned());
        }
        out.truncate(height);
        out
    }

    /// Explicit searches may scan the whole bounded buffer; ordinary redraws never do.
    pub fn plain_lines(&mut self, width: usize) -> Vec<String> {
        let blocks: Vec<ScrollBlock> = self.blocks.iter().cloned().collect();
        let mut out = Vec::new();
        for block in blocks {
            for line in self.render_block(&block, width) {
                out.push(
                    line.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>(),
                );
            }
        }
        out
    }

    /// Copy source text exactly as it was written, including leading indentation. No dedent or trimming is applied.
    pub fn copy_text(&self) -> String {
        self.blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn last_text(&self) -> String {
        self.blocks
            .back()
            .map(|b| b.text.clone())
            .unwrap_or_default()
    }

    pub fn width_of(line: &Line) -> usize {
        line.spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
            .sum()
    }

    pub fn cache_entries(&self) -> usize {
        self.cache.len()
    }

    pub fn render_computations(&self) -> usize {
        self.render_computations
    }

    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    pub fn memory_bytes(&self) -> usize {
        self.bytes
    }
}

fn wrap_plain(text: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut out = Vec::new();
    for source in text.split('\n') {
        if UnicodeWidthStr::width(source) <= width {
            out.push(Line::from(source.to_string()));
            continue;
        }
        let mut rest = source;
        while !rest.is_empty() {
            let mut used = 0;
            let mut end = 0;
            for (i, c) in rest.char_indices() {
                let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                if used + w > width && i > 0 {
                    break;
                }
                used += w;
                end = i + c.len_utf8();
                if used >= width {
                    break;
                }
            }
            if end == 0 {
                end = rest.len();
            }
            out.push(Line::from(rest[..end].to_string()));
            rest = &rest[end..];
        }
    }
    if text.ends_with('\n') {
        out.push(Line::default());
    }
    out
}

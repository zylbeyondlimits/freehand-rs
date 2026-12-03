use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

pub fn render_markdown(text: &str, width: usize) -> Vec<Line<'static>> {
    let parser = Parser::new(text);
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut bold = false;
    let code = false;
    for ev in parser {
        match ev {
            Event::Start(Tag::Strong) => bold = true,
            Event::End(TagEnd::Strong) => bold = false,
            Event::Start(Tag::CodeBlock(_)) => push(&mut lines, &mut cur),
            Event::End(TagEnd::CodeBlock) => push(&mut lines, &mut cur),
            Event::Start(Tag::Item) => cur.push_str("• "),
            Event::Text(t) | Event::Code(t) => {
                let s = t.to_string();
                cur.push_str(&s);
                let _ = (bold, code);
            }
            Event::SoftBreak | Event::HardBreak => push(&mut lines, &mut cur),
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => {
                push(&mut lines, &mut cur);
                lines.push(Line::default())
            }
            _ => {}
        }
    }
    push(&mut lines, &mut cur);
    let mut out = Vec::new();
    for line in lines {
        let text: String = line.spans.iter().map(|s| s.content.clone()).collect();
        if width == 0 || UnicodeWidthStr::width(text.as_str()) <= width {
            out.push(line)
        } else {
            let mut rest = text.as_str();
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
                    end = rest.len()
                }
                out.push(Line::from(rest[..end].to_string()));
                rest = &rest[end..];
            }
        }
    }
    out
}

fn push(lines: &mut Vec<Line<'static>>, cur: &mut String) {
    if !cur.is_empty() {
        lines.push(Line::from(Span::styled(cur.clone(), Style::default())));
        cur.clear()
    }
}

pub fn syntect_available() -> bool {
    true
}

pub fn strip_markup_styles(lines: &mut [Line<'static>]) {
    for l in lines {
        for s in &mut l.spans {
            s.style = Style::default().add_modifier(Modifier::empty())
        }
    }
}

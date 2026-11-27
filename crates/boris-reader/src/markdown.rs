//! Converts NIP-23 markdown into the reader's block model.

use boris_core::document::normalize_spans;
use boris_core::{Block, Span, Style};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

enum Frame {
    Blocks(Vec<Block>),
    Quote(Vec<Block>),
    List { ordered: bool, start: u64, items: Vec<Vec<Block>> },
    Item(Vec<Block>),
}

enum InlineKind {
    Paragraph,
    Heading(u8),
}

struct Builder {
    stack: Vec<Frame>,
    inline: Option<(InlineKind, Vec<Span>)>,
    styles: Vec<Style>,
    links: Vec<String>,
    code: Option<(Option<String>, String)>,
    image: Option<(String, String)>,
    table: Option<Vec<Vec<Vec<Span>>>>,
    row: Vec<Vec<Span>>,
    cell: Option<Vec<Span>>,
}

pub fn markdown_to_blocks(md: &str) -> Vec<Block> {
    // No smart punctuation: text must match what other clients rendered and highlighted.
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_SUPERSCRIPT
        | Options::ENABLE_SUBSCRIPT;
    let mut b = Builder {
        stack: vec![Frame::Blocks(Vec::new())],
        inline: None,
        styles: vec![Style::NONE],
        links: Vec::new(),
        code: None,
        image: None,
        table: None,
        row: Vec::new(),
        cell: None,
    };
    for ev in Parser::new_ext(md, opts) {
        b.event(ev);
    }
    b.flush();
    match b.stack.into_iter().next() {
        Some(Frame::Blocks(v)) => v,
        _ => Vec::new(),
    }
}

impl Builder {
    fn style(&self) -> Style {
        *self.styles.last().unwrap_or(&Style::NONE)
    }

    fn push_style(&mut self, s: Style) {
        let next = self.style().with(s);
        self.styles.push(next);
    }

    fn push_block(&mut self, block: Block) {
        match self.stack.last_mut() {
            Some(Frame::Blocks(v) | Frame::Quote(v) | Frame::Item(v)) => v.push(block),
            Some(Frame::List { items, .. }) => items.push(vec![block]),
            None => {}
        }
    }

    fn flush(&mut self) {
        if let Some((kind, spans)) = self.inline.take() {
            let spans = normalize_spans(spans);
            if !spans.is_empty() {
                self.push_block(match kind {
                    InlineKind::Paragraph => Block::Paragraph(spans),
                    InlineKind::Heading(level) => Block::Heading { level, spans },
                });
            }
        }
    }

    fn text(&mut self, text: &str, extra: Style) {
        if let Some((_, code)) = &mut self.code {
            code.push_str(text);
            return;
        }
        if let Some((_, alt)) = &mut self.image {
            alt.push_str(text);
            return;
        }
        let span = Span { text: text.to_string(), style: self.style().with(extra), link: self.links.last().cloned() };
        if let Some(cell) = &mut self.cell {
            cell.push(span);
            return;
        }
        self.inline.get_or_insert_with(|| (InlineKind::Paragraph, Vec::new())).1.push(span);
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t, Style::NONE),
            Event::Code(t) => self.text(&t, Style::CODE),
            Event::SoftBreak => self.text(" ", Style::NONE),
            Event::HardBreak => self.text("\u{2028}", Style::NONE),
            Event::Html(h) | Event::InlineHtml(h) => {
                if h.trim_start().starts_with("<br") {
                    self.text("\u{2028}", Style::NONE);
                }
            }
            Event::Rule => {
                self.flush();
                self.push_block(Block::Rule);
            }
            Event::TaskListMarker(done) => self.text(if done { "☑ " } else { "☐ " }, Style::NONE),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => {
                self.flush();
                self.inline = Some((InlineKind::Paragraph, Vec::new()));
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.inline = Some((InlineKind::Heading(level as u8), Vec::new()));
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.stack.push(Frame::Quote(Vec::new()));
            }
            Tag::List(start) => {
                self.flush();
                self.stack.push(Frame::List { ordered: start.is_some(), start: start.unwrap_or(1), items: Vec::new() });
            }
            Tag::Item => {
                self.flush();
                self.stack.push(Frame::Item(Vec::new()));
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => l.split_whitespace().next().map(str::to_string),
                    CodeBlockKind::Indented => None,
                };
                self.code = Some((lang, String::new()));
            }
            Tag::Emphasis => self.push_style(Style::ITALIC),
            Tag::Strong => self.push_style(Style::BOLD),
            Tag::Strikethrough => self.push_style(Style::STRIKE),
            Tag::Superscript => self.push_style(Style::SUPERSCRIPT),
            Tag::Subscript => self.push_style(Style::SUBSCRIPT),
            Tag::Link { dest_url, .. } => self.links.push(dest_url.to_string()),
            Tag::Image { dest_url, .. } => self.image = Some((dest_url.to_string(), String::new())),
            Tag::Table(_) => {
                self.flush();
                self.table = Some(Vec::new());
            }
            Tag::TableHead | Tag::TableRow => self.row = Vec::new(),
            Tag::TableCell => self.cell = Some(Vec::new()),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Heading(_) => self.flush(),
            TagEnd::BlockQuote(_) => {
                self.flush();
                if let Some(Frame::Quote(v)) = self.stack.pop() {
                    if !v.is_empty() {
                        self.push_block(Block::Quote(v));
                    }
                }
            }
            TagEnd::List(_) => {
                self.flush();
                if let Some(Frame::List { ordered, start, items }) = self.stack.pop() {
                    if !items.is_empty() {
                        self.push_block(Block::List { ordered, start, items });
                    }
                }
            }
            TagEnd::Item => {
                self.flush();
                if let Some(Frame::Item(v)) = self.stack.pop() {
                    if let Some(Frame::List { items, .. }) = self.stack.last_mut() {
                        items.push(v);
                    }
                }
            }
            TagEnd::CodeBlock => {
                if let Some((lang, text)) = self.code.take() {
                    self.push_block(Block::Code { lang, text });
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Superscript | TagEnd::Subscript => {
                if self.styles.len() > 1 {
                    self.styles.pop();
                }
            }
            TagEnd::Link => {
                self.links.pop();
            }
            TagEnd::Image => {
                if let Some((src, alt)) = self.image.take() {
                    if self.cell.is_none() {
                        self.flush();
                        self.push_block(Block::Image { src, alt, caption: Vec::new() });
                    }
                }
            }
            TagEnd::TableCell => {
                let cell = normalize_spans(self.cell.take().unwrap_or_default());
                self.row.push(cell);
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                let row = std::mem::take(&mut self.row);
                if let Some(t) = &mut self.table {
                    t.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(rows) = self.table.take() {
                    self.push_block(Block::Table { rows });
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_markdown() {
        let md = "# Title\n\nHello *there* **friend**, see [link](https://x.com).\n\n\
                  - a\n- b\n  1. c\n\n> quote\n\n```rust\nlet x = 1;\n```\n\n![alt](https://i/p.png)\n\n---\n\n| A | B |\n|---|---|\n| 1 | 2 |\n";
        let blocks = markdown_to_blocks(md);
        assert!(matches!(&blocks[0], Block::Heading { level: 1, .. }));
        let Block::Paragraph(p) = &blocks[1] else { panic!() };
        assert_eq!(p[1].style, Style::ITALIC);
        assert_eq!(p[5].link.as_deref(), Some("https://x.com"));
        let Block::List { items, ordered: false, .. } = &blocks[2] else { panic!("{:?}", blocks[2]) };
        assert_eq!(items.len(), 2);
        assert!(matches!(items[1][1], Block::List { ordered: true, .. }));
        assert!(matches!(&blocks[3], Block::Quote(_)));
        assert_eq!(blocks[4], Block::Code { lang: Some("rust".into()), text: "let x = 1;\n".into() });
        assert!(matches!(&blocks[5], Block::Image { alt, .. } if alt == "alt"));
        assert_eq!(blocks[6], Block::Rule);
        let Block::Table { rows } = &blocks[7] else { panic!() };
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn soft_breaks_are_spaces() {
        let blocks = markdown_to_blocks("one\ntwo");
        assert_eq!(blocks, vec![Block::Paragraph(vec![Span::plain("one two")])]);
    }
}

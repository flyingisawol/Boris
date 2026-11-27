//! The reader's document model.
//!
//! Every article — web page (via Readability) or Nostr long-form (markdown) —
//! is converted into a [`Document`]: metadata plus a tree of [`Block`]s.
//! [`Document::layout`] then produces a [`TextLayout`]: one canonical string
//! and a set of ranges describing block and inline formatting. Renderers only
//! apply attributes to ranges, and highlight anchoring searches the same
//! string, so the two can never disagree about positions.

use std::ops::Range;

use serde::{Deserialize, Serialize};

/// Object replacement character: stands in for images and rules in the text,
/// matching how NSTextView represents attachments.
pub const ATTACHMENT_CHAR: char = '\u{FFFC}';

/// Zero-width marker for an in-document link target (e.g. a footnote). It
/// carries the link `boris-anchor:<id>`; links to it are `boris-jump:<id>`.
pub const ANCHOR_CHAR: char = '\u{2060}';
pub const ANCHOR_PREFIX: &str = "boris-anchor:";
pub const JUMP_PREFIX: &str = "boris-jump:";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub meta: Meta,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub title: String,
    pub byline: Option<String>,
    pub site_name: Option<String>,
    /// Canonical URL for web content.
    pub url: Option<String>,
    pub image: Option<String>,
    pub summary: Option<String>,
    /// Unix seconds.
    pub published_at: Option<i64>,
    pub lang: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Block {
    Heading { level: u8, spans: Vec<Span> },
    Paragraph(Vec<Span>),
    Quote(Vec<Block>),
    List { ordered: bool, start: u64, items: Vec<Vec<Block>> },
    Code { lang: Option<String>, text: String },
    Image { src: String, alt: String, caption: Vec<Span> },
    /// Playable audio (HTML5 `<audio>`, or an audio file linked from a note).
    Audio { src: String },
    Table { rows: Vec<Vec<Vec<Span>>> },
    Rule,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub text: String,
    pub style: Style,
    pub link: Option<String>,
}

impl Span {
    pub fn plain(text: impl Into<String>) -> Self {
        Span { text: text.into(), style: Style::NONE, link: None }
    }
}

/// Inline style flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Style(pub u8);

impl Style {
    pub const NONE: Style = Style(0);
    pub const BOLD: Style = Style(1);
    pub const ITALIC: Style = Style(1 << 1);
    pub const CODE: Style = Style(1 << 2);
    pub const STRIKE: Style = Style(1 << 3);
    pub const SUPERSCRIPT: Style = Style(1 << 4);
    pub const SUBSCRIPT: Style = Style(1 << 5);

    pub fn contains(self, other: Style) -> bool {
        self.0 & other.0 == other.0
    }
    pub fn with(self, other: Style) -> Style {
        Style(self.0 | other.0)
    }
}

/// What a laid-out paragraph is, for paragraph-level styling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BlockKind {
    Heading(u8),
    Paragraph,
    /// One list item's first paragraph; `marker` is already part of the text.
    ListItem { marker: String },
    Code { lang: Option<String> },
    Image { src: String, alt: String },
    Audio { src: String },
    Caption,
    TableRow,
    Rule,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaidBlock {
    /// Byte range in [`TextLayout::text`], excluding the trailing newline.
    pub range: Range<usize>,
    pub kind: BlockKind,
    /// Nesting depth from lists (each level indents).
    pub indent: u8,
    /// Nesting depth from block quotes.
    pub quote: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaidSpan {
    pub range: Range<usize>,
    pub style: Style,
    pub link: Option<String>,
}

/// One canonical string plus formatting ranges (byte offsets).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TextLayout {
    pub text: String,
    pub blocks: Vec<LaidBlock>,
    /// Only spans with a non-default style or a link are recorded.
    pub spans: Vec<LaidSpan>,
}

impl TextLayout {
    /// Converts a byte range into a UTF-16 range (for NSString / NSRange).
    pub fn utf16_range(&self, range: Range<usize>) -> Range<usize> {
        let start = utf16_len(&self.text[..range.start]);
        start..start + utf16_len(&self.text[range])
    }

    /// Converts a UTF-16 offset back into a byte offset (clamped to a char boundary).
    pub fn byte_offset(&self, utf16_offset: usize) -> usize {
        let mut units = 0;
        for (i, c) in self.text.char_indices() {
            if units >= utf16_offset {
                return i;
            }
            units += c.len_utf16();
        }
        self.text.len()
    }

    /// Byte offset of the in-document target `id` (see [`ANCHOR_CHAR`]).
    pub fn anchor_offset(&self, id: &str) -> Option<usize> {
        let link = format!("{ANCHOR_PREFIX}{id}");
        self.spans.iter().find(|s| s.link.as_deref() == Some(link.as_str())).map(|s| s.range.start)
    }

    pub fn word_count(&self) -> usize {
        self.text.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count()
    }

    /// Estimated reading time in minutes at 230 wpm (minimum 1).
    pub fn reading_minutes(&self) -> u32 {
        ((self.word_count() as f64 / 230.0).ceil() as u32).max(1)
    }
}

pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

impl Document {
    pub fn layout(&self) -> TextLayout {
        let mut b = LayoutBuilder::default();
        b.blocks(&self.blocks, 0, 0);
        b.finish()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

#[derive(Default)]
struct LayoutBuilder {
    out: TextLayout,
}

impl LayoutBuilder {
    fn finish(mut self) -> TextLayout {
        if self.out.text.ends_with('\n') {
            self.out.text.pop();
        }
        self.out
    }

    fn start_block(&mut self) -> usize {
        self.out.text.len()
    }

    fn end_block(&mut self, start: usize, kind: BlockKind, indent: u8, quote: u8) {
        let end = self.out.text.len();
        self.out.blocks.push(LaidBlock { range: start..end, kind, indent, quote });
        self.out.text.push('\n');
    }

    fn spans(&mut self, spans: &[Span]) {
        for span in spans {
            let start = self.out.text.len();
            self.out.text.push_str(&span.text);
            let end = self.out.text.len();
            if end > start && (span.style != Style::NONE || span.link.is_some()) {
                // Merge with the previous span when contiguous and identical.
                if let Some(prev) = self.out.spans.last_mut() {
                    if prev.range.end == start && prev.style == span.style && prev.link == span.link {
                        prev.range.end = end;
                        continue;
                    }
                }
                self.out.spans.push(LaidSpan { range: start..end, style: span.style, link: span.link.clone() });
            }
        }
    }

    fn blocks(&mut self, blocks: &[Block], indent: u8, quote: u8) {
        for block in blocks {
            self.block(block, indent, quote, None);
        }
    }

    fn block(&mut self, block: &Block, indent: u8, quote: u8, marker: Option<String>) {
        match block {
            Block::Heading { level, spans } => {
                let s = self.start_block();
                self.spans(spans);
                self.end_block(s, BlockKind::Heading(*level), indent, quote);
            }
            Block::Paragraph(spans) => {
                let s = self.start_block();
                let kind = match marker {
                    Some(m) => {
                        self.out.text.push_str(&m);
                        BlockKind::ListItem { marker: m }
                    }
                    None => BlockKind::Paragraph,
                };
                self.spans(spans);
                self.end_block(s, kind, indent, quote);
            }
            Block::Quote(inner) => {
                if let Some(m) = marker {
                    self.marker_only(m, indent, quote);
                }
                self.blocks(inner, indent, quote.saturating_add(1));
            }
            Block::List { ordered, start, items } => {
                if let Some(m) = marker {
                    self.marker_only(m, indent, quote);
                }
                let depth = indent.saturating_add(1);
                for (i, item) in items.iter().enumerate() {
                    let m = if *ordered {
                        format!("{}.\t", start + i as u64)
                    } else {
                        let bullet = ["•", "◦", "▪"][(depth as usize - 1) % 3];
                        format!("{bullet}\t")
                    };
                    let mut iter = item.iter();
                    match iter.next() {
                        Some(first @ Block::Paragraph(_)) => self.block(first, depth, quote, Some(m)),
                        Some(other) => {
                            self.marker_only(m, depth, quote);
                            self.block(other, depth, quote, None);
                        }
                        None => self.marker_only(m, depth, quote),
                    }
                    for rest in iter {
                        self.block(rest, depth, quote, None);
                    }
                }
            }
            Block::Code { lang, text } => {
                let s = self.start_block();
                self.out.text.push_str(text.trim_end_matches('\n'));
                self.end_block(s, BlockKind::Code { lang: lang.clone() }, indent, quote);
            }
            Block::Image { src, alt, caption } => {
                let s = self.start_block();
                self.out.text.push(ATTACHMENT_CHAR);
                self.end_block(s, BlockKind::Image { src: src.clone(), alt: alt.clone() }, indent, quote);
                if !caption.is_empty() {
                    let s = self.start_block();
                    self.spans(caption);
                    self.end_block(s, BlockKind::Caption, indent, quote);
                }
            }
            Block::Audio { src } => {
                let s = self.start_block();
                self.out.text.push(ATTACHMENT_CHAR);
                self.end_block(s, BlockKind::Audio { src: src.clone() }, indent, quote);
            }
            Block::Table { rows } => {
                for row in rows {
                    let s = self.start_block();
                    for (i, cell) in row.iter().enumerate() {
                        if i > 0 {
                            self.out.text.push('\t');
                        }
                        self.spans(cell);
                    }
                    self.end_block(s, BlockKind::TableRow, indent, quote);
                }
            }
            Block::Rule => {
                let s = self.start_block();
                self.out.text.push(ATTACHMENT_CHAR);
                self.end_block(s, BlockKind::Rule, indent, quote);
            }
        }
    }

    fn marker_only(&mut self, marker: String, indent: u8, quote: u8) {
        let s = self.start_block();
        self.out.text.push_str(&marker);
        self.end_block(s, BlockKind::ListItem { marker }, indent, quote);
    }
}

/// Normalizes a run of inline spans: collapses whitespace (HTML semantics),
/// merges adjacent identical spans and trims the ends. Used by both parsers.
pub fn normalize_spans(spans: Vec<Span>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut last_space = true; // trims leading whitespace
    for span in spans {
        let mut text = String::with_capacity(span.text.len());
        for c in span.text.chars() {
            if c == '\u{2028}' {
                // Hard line breaks (<br>) are U+2028 so they don't split paragraphs.
                if text.ends_with(' ') {
                    text.pop();
                }
                text.push('\u{2028}');
                last_space = true;
            } else if c.is_whitespace() {
                // Includes non-breaking spaces: extractors scatter them around
                // links, and they render wider and double up with real spaces.
                if !last_space {
                    text.push(' ');
                    last_space = true;
                }
            } else {
                text.push(c);
                last_space = false;
            }
        }
        if text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(prev) if prev.style == span.style && prev.link == span.link => prev.text.push_str(&text),
            _ => out.push(Span { text, style: span.style, link: span.link }),
        }
    }
    // Trim trailing whitespace.
    while let Some(last) = out.last_mut() {
        let trimmed = last.text.trim_end_matches([' ', '\u{2028}']).len();
        last.text.truncate(trimmed);
        if last.text.is_empty() {
            out.pop();
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(text: &str) -> Block {
        Block::Paragraph(vec![Span::plain(text)])
    }

    #[test]
    fn layout_produces_one_string_with_block_ranges() {
        let doc = Document {
            meta: Meta::default(),
            blocks: vec![
                Block::Heading { level: 1, spans: vec![Span::plain("Title")] },
                Block::Paragraph(vec![
                    Span::plain("Hello "),
                    Span { text: "bold".into(), style: Style::BOLD, link: None },
                    Span::plain(" world"),
                ]),
            ],
        };
        let l = doc.layout();
        assert_eq!(l.text, "Title\nHello bold world");
        assert_eq!(&l.text[l.blocks[1].range.clone()], "Hello bold world");
        assert_eq!(&l.text[l.spans[0].range.clone()], "bold");
    }

    #[test]
    fn lists_get_markers_and_indent() {
        let doc = Document {
            meta: Meta::default(),
            blocks: vec![Block::List {
                ordered: true,
                start: 3,
                items: vec![vec![p("a")], vec![p("b"), Block::List { ordered: false, start: 1, items: vec![vec![p("c")]] }]],
            }],
        };
        let l = doc.layout();
        assert_eq!(l.text, "3.\ta\n4.\tb\n◦\tc");
        assert_eq!(l.blocks[2].indent, 2);
    }

    #[test]
    fn utf16_ranges() {
        let doc = Document { meta: Meta::default(), blocks: vec![p("😀 é x")] };
        let l = doc.layout();
        let x = l.text.find('x').unwrap();
        assert_eq!(l.utf16_range(x..x + 1), 5..6);
        assert_eq!(l.byte_offset(5), x);
    }

    #[test]
    fn non_breaking_spaces_collapse_like_spaces() {
        let spans = normalize_spans(vec![
            Span::plain("It is\u{a0}"),
            Span { text: "money".into(), style: Style::NONE, link: Some("https://x".into()) },
            Span::plain("\u{a0} of"),
        ]);
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "It is money of");
    }

    #[test]
    fn normalize_collapses_whitespace() {
        let spans = normalize_spans(vec![
            Span::plain("  Hello \n\t"),
            Span { text: " there ".into(), style: Style::ITALIC, link: None },
            Span::plain("  "),
        ]);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].text, "Hello ");
        assert_eq!(spans[1].text, "there");
    }
}

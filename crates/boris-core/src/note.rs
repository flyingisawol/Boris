//! Short text notes (kind 1) → blocks, plus helpers for list titles.
//!
//! Notes are plain text: blank lines separate paragraphs, single newlines are
//! line breaks, URLs become links (or images, for media URLs), and
//! `nostr:` entities are shown through a caller-supplied resolver.

use crate::document::{normalize_spans, Block, Span, Style};

const IMAGE_EXT: &[&str] = &[".jpg", ".jpeg", ".png", ".gif", ".webp", ".avif", ".heic", ".svg"];
const VIDEO_EXT: &[&str] = &[".mp4", ".mov", ".webm", ".m4v", ".mp3", ".m4a", ".ogg", ".wav"];

/// How a `nostr:` entity should be displayed.
pub struct Mention {
    pub text: String,
    pub link: Option<String>,
}

enum Token<'a> {
    Text(&'a str),
    Url(&'a str),
    Nostr(&'a str),
}

pub fn is_image_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    IMAGE_EXT.iter().any(|e| path.ends_with(e))
}

pub fn is_audio_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    [".mp3", ".m4a", ".ogg", ".oga", ".opus", ".wav", ".flac", ".aac"].iter().any(|e| path.ends_with(e))
}

pub fn is_media_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    is_image_url(url) || VIDEO_EXT.iter().any(|e| path.ends_with(e))
}

/// Characters allowed in a URL (matches web Boris's extractor).
fn url_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(c)
}

fn tokenize(line: &str) -> Vec<Token<'_>> {
    let mut out = Vec::new();
    let mut rest = line;
    loop {
        let next_url = ["https://", "http://"].iter().filter_map(|p| rest.find(p)).min();
        let next_nostr = rest.find("nostr:");
        let start = match (next_url, next_nostr) {
            (None, None) => break,
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
        };
        if start > 0 {
            out.push(Token::Text(&rest[..start]));
        }
        let tail = &rest[start..];
        let is_nostr = Some(start) == next_nostr && next_url != Some(start);
        let len = if is_nostr {
            6 + tail[6..].find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(tail.len() - 6)
        } else {
            let raw = tail.find(|c: char| !url_char(c)).unwrap_or(tail.len());
            // Trim trailing punctuation, like web Boris.
            tail[..raw].trim_end_matches([')', ',', '.', ';', ':', '!', '?', '\'']).len()
        };
        let token = &tail[..len.max(1)];
        if is_nostr && len > 6 {
            out.push(Token::Nostr(&token[6..]));
        } else if !is_nostr && len > 8 {
            out.push(Token::Url(token));
        } else {
            out.push(Token::Text(token));
        }
        rest = &tail[len.max(1)..];
    }
    if !rest.is_empty() {
        out.push(Token::Text(rest));
    }
    out
}

/// All http(s) URLs in a note, in order, deduplicated.
pub fn urls(content: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in content.lines() {
        for t in tokenize(line) {
            if let Token::Url(u) = t {
                if !out.iter().any(|x| x == u) {
                    out.push(u.to_string());
                }
            }
        }
    }
    out
}

/// All `nostr:` entities (bech32, without the prefix) in a note.
pub fn nostr_entities(content: &str) -> Vec<String> {
    content
        .lines()
        .flat_map(|l| tokenize(l).into_iter().filter_map(|t| if let Token::Nostr(e) = t { Some(e.to_string()) } else { None }).collect::<Vec<_>>())
        .collect()
}

/// The first link that's likely an article (not an image or video).
pub fn article_url(content: &str) -> Option<String> {
    urls(content).into_iter().find(|u| !is_media_url(u))
}

/// A one-line title for the reading list: the note's first meaningful line,
/// without URLs, cut at a word boundary. `name` maps a `nostr:` entity to a
/// display name (people show as `@name`; other entities are dropped).
pub fn note_title(content: &str, max_chars: usize, name: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    for line in content.lines() {
        let text: String = tokenize(line)
            .into_iter()
            .filter_map(|t| match t {
                Token::Text(s) => Some(s.to_string()),
                Token::Nostr(e) => name(e).map(|n| format!("@{n}")),
                Token::Url(_) => None,
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.chars().filter(|c| c.is_alphanumeric()).count() < 3 {
            continue;
        }
        if text.chars().count() <= max_chars {
            return Some(text);
        }
        let cut: String = text.chars().take(max_chars).collect();
        let cut = cut.rsplit_once(' ').map(|(a, _)| a).unwrap_or(&cut);
        return Some(format!("{}\u{2026}", cut.trim_end_matches([',', '.', ';', ':', '-'])));
    }
    None
}

/// Converts note text to blocks. `resolve` maps a bech32 entity
/// (`npub1…`, `nevent1…`, …) to its display form.
pub fn note_to_blocks(content: &str, resolve: &dyn Fn(&str) -> Mention) -> Vec<Block> {
    let mut blocks = Vec::new();
    for para in content.replace("\r\n", "\n").split("\n\n") {
        let mut spans: Vec<Span> = Vec::new();
        let flush = |spans: &mut Vec<Span>, blocks: &mut Vec<Block>| {
            let s = normalize_spans(std::mem::take(spans));
            if !s.is_empty() {
                blocks.push(Block::Paragraph(s));
            }
        };
        for (i, line) in para.lines().enumerate() {
            if i > 0 {
                spans.push(Span::plain("\u{2028}"));
            }
            for t in tokenize(line) {
                match t {
                    Token::Text(s) => spans.push(Span::plain(s)),
                    Token::Url(u) if is_image_url(u) => {
                        flush(&mut spans, &mut blocks);
                        blocks.push(Block::Image { src: u.to_string(), alt: String::new(), caption: vec![] });
                    }
                    Token::Url(u) if is_audio_url(u) => {
                        flush(&mut spans, &mut blocks);
                        blocks.push(Block::Audio { src: u.to_string() });
                    }
                    Token::Url(u) => spans.push(Span { text: display_url(u), style: Style::NONE, link: Some(u.to_string()) }),
                    Token::Nostr(entity) => {
                        let m = resolve(entity);
                        spans.push(Span { text: m.text, style: Style::NONE, link: m.link });
                    }
                }
            }
        }
        flush(&mut spans, &mut blocks);
    }
    blocks
}

/// Shortens a URL for display: no scheme, no `www.`, long paths elided.
fn display_url(u: &str) -> String {
    let s = u.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.");
    if s.chars().count() <= 48 {
        return s.trim_end_matches('/').to_string();
    }
    let head: String = s.chars().take(45).collect();
    format!("{head}\u{2026}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver(e: &str) -> Mention {
        Mention { text: format!("@{}", &e[..8]), link: Some(format!("https://njump.me/{e}")) }
    }

    #[test]
    fn urls_and_article_url() {
        let c = "Great read: https://blog.example/post?id=1. Also https://i.nostr.build/x.jpg";
        assert_eq!(urls(c), vec!["https://blog.example/post?id=1", "https://i.nostr.build/x.jpg"]);
        assert_eq!(article_url(c).as_deref(), Some("https://blog.example/post?id=1"));
        assert_eq!(article_url("just a pic https://a.com/p.png"), None);
    }

    #[test]
    fn title_skips_urls_and_cuts_on_words() {
        let none = |_: &str| None;
        assert_eq!(note_title("https://a.com\n\nThis is the actual point of the note", 100, &none).as_deref(), Some("This is the actual point of the note"));
        assert_eq!(note_title("one two three four five six", 15, &none).as_deref(), Some("one two three\u{2026}"));
        assert_eq!(note_title("https://only.link", 50, &none), None);
        let named = |e: &str| e.starts_with("npub").then(|| "gigi".to_string());
        assert_eq!(note_title("In for Vietnam nostr:npub1abc - nostr:nevent1xyz", 50, &named).as_deref(), Some("In for Vietnam @gigi -"));
    }

    #[test]
    fn blocks_have_links_images_mentions_and_breaks() {
        let c = "Hey nostr:npub1abcdefghij look\nat https://example.com/a\n\nhttps://img.example/p.png\n\nbye";
        let b = note_to_blocks(c, &resolver);
        assert_eq!(b.len(), 3, "{b:?}");
        let Block::Paragraph(p) = &b[0] else { panic!() };
        assert_eq!(p[1].text, "@npub1abc");
        assert!(p.iter().any(|s| s.text.contains('\u{2028}')));
        assert_eq!(p.last().unwrap().link.as_deref(), Some("https://example.com/a"));
        assert_eq!(p.last().unwrap().text, "example.com/a");
        assert!(matches!(&b[1], Block::Image { src, .. } if src == "https://img.example/p.png"));
    }
}

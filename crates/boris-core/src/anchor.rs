//! Finds where a highlight's quoted text sits in a laid-out article.
//!
//! Matching is tolerant of the differences that creep in between whatever
//! client created a highlight and our rendering: whitespace and line breaks,
//! curly vs straight quotes, dash variants, and letter case. When the quote
//! occurs more than once, the highlight's `context` tag picks the right one.

use std::ops::Range;

use crate::document::ATTACHMENT_CHAR;

/// Normalized text plus, for each normalized byte, the original byte range it came from.
struct Normalized {
    text: String,
    /// `origin[i]` = original byte range of the char starting at normalized byte `i`
    /// (only valid at char boundaries of `text`).
    origin: Vec<Range<usize>>,
}

fn fold(c: char) -> Option<char> {
    Some(match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{2032}' | '`' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{2033}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00AD}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' | '\u{2060}' => return None,
        c if c.is_whitespace() || c == ATTACHMENT_CHAR => ' ',
        c => c,
    })
}

fn normalize(input: &str) -> Normalized {
    let mut text = String::with_capacity(input.len());
    let mut origin = Vec::with_capacity(input.len());
    let mut last_space = true;
    for (i, c) in input.char_indices() {
        let Some(f) = fold(c) else { continue };
        let range = i..i + c.len_utf8();
        if f == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
            push(&mut text, &mut origin, ' ', range);
        } else {
            last_space = false;
            for lc in f.to_lowercase() {
                push(&mut text, &mut origin, lc, range.clone());
            }
        }
    }
    Normalized { text, origin }
}

fn push(text: &mut String, origin: &mut Vec<Range<usize>>, c: char, range: Range<usize>) {
    for _ in 0..c.len_utf8() {
        origin.push(range.clone());
    }
    text.push(c);
}

/// Locates `quote` in `text`, returning a byte range into `text`.
pub fn find_quote(text: &str, quote: &str, context: Option<&str>) -> Option<Range<usize>> {
    let hay = normalize(text);
    let needle = normalize(quote);
    let needle = needle.text.trim();
    if needle.is_empty() {
        return None;
    }
    let hits: Vec<usize> = hay.text.match_indices(needle).map(|(i, _)| i).collect();
    let start = match hits.as_slice() {
        [] => return None,
        [only] => *only,
        [first, ..] => context
            .and_then(|ctx| {
                let ctx = normalize(ctx);
                let ctx = ctx.text.trim();
                if ctx.is_empty() {
                    return None;
                }
                let c = hay.text.find(ctx)?;
                hits.iter().copied().find(|&h| h >= c && h + needle.len() <= c + ctx.len())
            })
            .unwrap_or(*first),
    };
    let end = start + needle.len();
    Some(hay.origin[start].start..hay.origin[end - 1].end)
}

/// The context for a new highlight: the sentence(s) the selection falls in,
/// within its paragraph — no neighbouring sentences (clients show the
/// context around the highlight, so extra sentences read as part of it).
/// `paragraph` is the paragraph's text and `selected` its byte range in it.
/// Callers drop the context when it adds nothing beyond the selection.
pub fn context_around(paragraph: &str, selected: Range<usize>) -> Option<String> {
    // Sentence boundaries: after . ! ? (plus closing quotes) followed by whitespace.
    let mut bounds = vec![0];
    let chars: Vec<(usize, char)> = paragraph.char_indices().collect();
    for (i, &(_, c)) in chars.iter().enumerate() {
        if matches!(c, '.' | '!' | '?') {
            let mut j = i + 1;
            while j < chars.len() && matches!(chars[j].1, '.' | '!' | '?' | '"' | '\'' | '\u{201D}' | '\u{2019}' | ')') {
                j += 1;
            }
            if j < chars.len() && chars[j].1.is_whitespace() {
                bounds.push(chars[j].0);
            }
        }
    }
    bounds.push(paragraph.len());
    bounds.dedup();
    let sentence_of = |pos: usize| bounds.windows(2).position(|w| pos >= w[0] && pos < w[1]).unwrap_or(bounds.len().saturating_sub(2));
    let first = sentence_of(selected.start);
    let last = sentence_of(selected.end.saturating_sub(1).max(selected.start)).max(first);
    let context = paragraph[bounds[first]..bounds[last + 1]].split_whitespace().collect::<Vec<_>>().join(" ");
    (!context.is_empty()).then_some(context)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact() {
        let t = "The quick brown fox.";
        assert_eq!(&t[find_quote(t, "quick brown", None).unwrap()], "quick brown");
    }

    #[test]
    fn tolerant_of_whitespace_quotes_and_case() {
        let t = "He said \u{201C}don\u{2019}t\u{201D}\nand  then\u{2014}left.";
        let r = find_quote(t, "said \"Don't\" and then-left", None).unwrap();
        assert_eq!(&t[r], "said \u{201C}don\u{2019}t\u{201D}\nand  then\u{2014}left");
    }

    #[test]
    fn context_disambiguates_repeats() {
        let t = "Bitcoin is money. Later, we learn that bitcoin is money for everyone.";
        let r = find_quote(t, "bitcoin is money", Some("we learn that bitcoin is money for everyone")).unwrap();
        assert_eq!(r.start, t.rfind("bitcoin").unwrap());
    }

    #[test]
    fn missing_quote() {
        assert!(find_quote("abc", "xyz", None).is_none());
        assert!(find_quote("abc", "   ", None).is_none());
    }

    #[test]
    fn context_is_the_containing_sentences() {
        let p = "One is first. Two has the quote here. Three follows. Four is out.";
        let at = p.find("quote").unwrap();
        assert_eq!(context_around(p, at..at + 5).as_deref(), Some("Two has the quote here."), "only the containing sentence");
        let at = p.find("One").unwrap();
        assert_eq!(context_around(p, at..at + 3).as_deref(), Some("One is first."));
        let (a, b) = (p.find("here").unwrap(), p.find("Three").unwrap() + 5);
        assert_eq!(context_around(p, a..b).as_deref(), Some("Two has the quote here. Three follows."), "spans the sentences selected across");
        assert_eq!(context_around("No punctuation at all", 3..8).as_deref(), Some("No punctuation at all"));
    }

    #[test]
    fn spans_across_blocks() {
        let t = "end of one.\nStart of two";
        assert_eq!(&t[find_quote(t, "one. Start", None).unwrap()], "one.\nStart");
    }
}

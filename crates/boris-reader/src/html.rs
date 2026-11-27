//! Converts (Readability-cleaned) HTML into the reader's block model.

use boris_core::document::normalize_spans;
use boris_core::{Block, Span, Style};
use ego_tree::NodeRef;
use scraper::node::Element;
use scraper::{Html, Node};
use url::Url;

pub fn html_to_blocks(html: &str, base: Option<&Url>) -> Vec<Block> {
    let doc = Html::parse_fragment(html);
    // In-page link targets (footnotes etc.): only ids something links to
    // become anchors — pages put ids on nearly every element.
    let targets: std::collections::HashSet<String> = doc
        .tree
        .root()
        .descendants()
        .filter_map(|n| n.value().as_element()?.attr("href").map(str::to_string))
        .filter_map(|href| same_page_fragment(&href, base))
        .collect();
    let conv = Converter { base, targets, pending: Default::default() };
    let mut out = Vec::new();
    conv.container(doc.tree.root(), &mut out);
    drop_media_fallbacks(out)
}

/// Removes "your browser doesn't support audio" fallbacks. Pages often nest
/// them so that HTML parsing moves them out of the `<audio>` element (a `<p>`
/// inside a `<p>`), leaving them as ordinary paragraphs after the player.
fn drop_media_fallbacks(blocks: Vec<Block>) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::with_capacity(blocks.len());
    for block in blocks {
        if let Block::Paragraph(spans) = &block {
            let text: String = spans.iter().map(|s| s.text.as_str()).collect::<String>().to_lowercase();
            let generic = text.contains("browser") && text.contains("support") && (text.contains("audio") || text.contains("video"));
            let links_to_player = match out.last() {
                Some(Block::Audio { src }) => spans.iter().any(|s| s.link.as_deref() == Some(src.as_str())),
                _ => false,
            };
            if generic || links_to_player {
                continue;
            }
        }
        out.push(block);
    }
    out
}

struct Converter<'a> {
    base: Option<&'a Url>,
    /// Ids that in-page links point to.
    targets: std::collections::HashSet<String>,
    /// Target ids seen but not yet placed: they attach to the next text.
    pending: std::cell::RefCell<Vec<String>>,
}

/// The fragment of a link that points within this same page, if it does.
fn same_page_fragment(href: &str, base: Option<&Url>) -> Option<String> {
    let href = href.trim();
    if let Some(frag) = href.strip_prefix('#') {
        return (!frag.is_empty()).then(|| frag.to_string());
    }
    let base = base?;
    let target = base.join(href).ok()?;
    let frag = target.fragment()?.to_string();
    let (mut a, mut b) = (target.clone(), base.clone());
    a.set_fragment(None);
    b.set_fragment(None);
    (a == b && !frag.is_empty()).then_some(frag)
}

const SKIP: &[&str] = &[
    "script", "style", "noscript", "template", "svg", "math", "button", "form", "input", "select", "textarea",
    "nav", "iframe", "video", "object", "embed", "canvas", "head", "title", "meta", "link",
];
const CONTAINERS: &[&str] = &[
    "p", "div", "section", "article", "main", "header", "footer", "aside", "details", "summary", "center",
    "dl", "dt", "dd", "address", "hgroup", "body", "html", "li", "figcaption",
];

type Inline = Vec<Span>;

impl Converter<'_> {
    /// Converts the children of `node` into blocks, grouping loose inline content into paragraphs.
    fn container(&self, node: NodeRef<Node>, out: &mut Vec<Block>) {
        let mut inline = Inline::new();
        for child in node.children() {
            self.node(child, out, &mut inline, Style::NONE, None);
        }
        flush(out, &mut inline);
    }

    fn node(&self, n: NodeRef<Node>, out: &mut Vec<Block>, inline: &mut Inline, style: Style, link: Option<&str>) {
        let el = match n.value() {
            Node::Text(t) => {
                if !t.trim().is_empty() {
                    // Place pending link targets at the first text that follows them.
                    for id in self.pending.borrow_mut().drain(..) {
                        inline.push(Span { text: boris_core::document::ANCHOR_CHAR.to_string(), style: Style::NONE, link: Some(format!("{}{id}", boris_core::document::ANCHOR_PREFIX)) });
                    }
                }
                inline.push(Span { text: t.to_string(), style, link: link.map(str::to_string) });
                return;
            }
            Node::Element(el) => el,
            _ => return,
        };
        let name = el.name();
        if SKIP.contains(&name) || el.attr("hidden").is_some() || el.attr("aria-hidden") == Some("true") {
            return;
        }
        if let Some(id) = el.attr("id").filter(|id| self.targets.contains(*id)) {
            self.pending.borrow_mut().push(id.to_string());
        }
        let children = |s: Style, l: Option<&str>, out: &mut Vec<Block>, inline: &mut Inline| {
            for c in n.children() {
                self.node(c, out, inline, s, l);
            }
        };
        match name {
            "br" => inline.push(Span { text: "\u{2028}".into(), style, link: link.map(str::to_string) }),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                flush(out, inline);
                let spans = self.inline_of(n);
                if !spans.is_empty() {
                    out.push(Block::Heading { level: name.as_bytes()[1] - b'0', spans });
                }
            }
            "blockquote" => {
                flush(out, inline);
                let mut inner = Vec::new();
                self.container(n, &mut inner);
                if !inner.is_empty() {
                    out.push(Block::Quote(inner));
                }
            }
            "ul" | "ol" | "menu" => {
                flush(out, inline);
                let items: Vec<Vec<Block>> = n
                    .children()
                    .filter(|c| matches!(c.value(), Node::Element(e) if e.name() == "li"))
                    .map(|li| {
                        // List items are converted directly: register their ids here
                        // (footnotes are usually <li id="cite_note-…">).
                        if let Some(id) = li.value().as_element().and_then(|e| e.attr("id")).filter(|id| self.targets.contains(*id)) {
                            self.pending.borrow_mut().push(id.to_string());
                        }
                        let mut item = Vec::new();
                        self.container(li, &mut item);
                        item
                    })
                    .filter(|item| !item.is_empty())
                    .collect();
                if !items.is_empty() {
                    let start = el.attr("start").and_then(|s| s.parse().ok()).unwrap_or(1);
                    out.push(Block::List { ordered: name == "ol", start, items });
                }
            }
            "pre" => {
                flush(out, inline);
                let text = text_of(n);
                if !text.trim().is_empty() {
                    let lang = code_lang(el).or_else(|| {
                        n.children().find_map(|c| match c.value() {
                            Node::Element(e) if e.name() == "code" => code_lang(e),
                            _ => None,
                        })
                    });
                    out.push(Block::Code { lang, text });
                }
            }
            "hr" => {
                flush(out, inline);
                out.push(Block::Rule);
            }
            "audio" => {
                // The player replaces the element; its fallback text is dropped.
                let src = el.attr("src").or_else(|| {
                    n.children().find_map(|c| match c.value() {
                        Node::Element(e) if e.name() == "source" => e.attr("src"),
                        _ => None,
                    })
                });
                if let Some(src) = src.and_then(|s| self.resolve(s)) {
                    flush(out, inline);
                    out.push(Block::Audio { src });
                }
            }
            "img" => {
                if let Some(img) = self.image(el, Vec::new()) {
                    flush(out, inline);
                    out.push(img);
                }
            }
            "picture" => {
                if let Some(img) = descendant(n, "img").and_then(|e| self.image(e, Vec::new())) {
                    flush(out, inline);
                    out.push(img);
                }
            }
            "figure" => {
                flush(out, inline);
                let caption = descendant_node(n, "figcaption").map(|c| self.inline_of(c)).unwrap_or_default();
                match descendant(n, "img").and_then(|e| self.image(e, caption)) {
                    Some(img) => out.push(img),
                    None => self.container(n, out),
                }
            }
            "table" => {
                flush(out, inline);
                let rows: Vec<Vec<Vec<Span>>> = n
                    .descendants()
                    .filter(|d| matches!(d.value(), Node::Element(e) if e.name() == "tr"))
                    .map(|tr| {
                        tr.children()
                            .filter(|c| matches!(c.value(), Node::Element(e) if e.name() == "td" || e.name() == "th"))
                            .map(|cell| self.inline_of(cell))
                            .collect::<Vec<_>>()
                    })
                    .filter(|row: &Vec<Vec<Span>>| row.iter().any(|c| !c.is_empty()))
                    .collect();
                if !rows.is_empty() {
                    out.push(Block::Table { rows });
                }
            }
            _ if CONTAINERS.contains(&name) => {
                flush(out, inline);
                self.container(n, out);
            }
            "a" => {
                // Links within the page jump inside Boris; others open in the browser.
                let href = el.attr("href").and_then(|h| match same_page_fragment(h, self.base) {
                    Some(frag) => Some(format!("{}{frag}", boris_core::document::JUMP_PREFIX)),
                    None => self.resolve(h),
                });
                children(style, href.as_deref().or(link), out, inline);
            }
            "strong" | "b" => children(style.with(Style::BOLD), link, out, inline),
            "em" | "i" | "cite" | "dfn" => children(style.with(Style::ITALIC), link, out, inline),
            "code" | "kbd" | "samp" | "tt" => children(style.with(Style::CODE), link, out, inline),
            "s" | "del" | "strike" => children(style.with(Style::STRIKE), link, out, inline),
            "sup" => children(style.with(Style::SUPERSCRIPT), link, out, inline),
            "sub" => children(style.with(Style::SUBSCRIPT), link, out, inline),
            "q" => {
                inline.push(Span { text: "\u{201C}".into(), style, link: None });
                children(style, link, out, inline);
                inline.push(Span { text: "\u{201D}".into(), style, link: None });
            }
            // span, mark, u, small, abbr, time, font, label, … — transparent.
            _ => children(style, link, out, inline),
        }
    }

    /// Inline content of an element, with any nested blocks flattened into text.
    fn inline_of(&self, n: NodeRef<Node>) -> Vec<Span> {
        let mut blocks = Vec::new();
        let mut inline = Inline::new();
        for c in n.children() {
            self.node(c, &mut blocks, &mut inline, Style::NONE, None);
        }
        let mut spans = Vec::new();
        for b in blocks {
            if let Block::Paragraph(s) | Block::Heading { spans: s, .. } = b {
                spans.extend(s);
                spans.push(Span::plain(" "));
            }
        }
        spans.extend(inline);
        normalize_spans(spans)
    }

    fn image(&self, el: &Element, caption: Vec<Span>) -> Option<Block> {
        let raw = el
            .attr("src")
            .filter(|s| !s.starts_with("data:"))
            .or_else(|| el.attr("data-src"))
            .or_else(|| el.attr("srcset").and_then(|s| s.split(',').next()).and_then(|s| s.split_whitespace().next()))?;
        // Skip tracking pixels.
        if el.attr("width") == Some("1") || el.attr("height") == Some("1") {
            return None;
        }
        let src = self.resolve(raw)?;
        Some(Block::Image { src, alt: el.attr("alt").unwrap_or_default().trim().to_string(), caption })
    }

    fn resolve(&self, href: &str) -> Option<String> {
        let href = href.trim();
        if href.is_empty() || href.starts_with("javascript:") {
            return None;
        }
        match self.base {
            Some(base) => base.join(href).ok().map(String::from),
            None => Url::parse(href).ok().map(String::from),
        }
    }
}

fn flush(out: &mut Vec<Block>, inline: &mut Inline) {
    if inline.is_empty() {
        return;
    }
    let spans = normalize_spans(std::mem::take(inline));
    if !spans.is_empty() {
        out.push(Block::Paragraph(spans));
    }
}

fn text_of(n: NodeRef<Node>) -> String {
    let mut s = String::new();
    for d in n.descendants() {
        match d.value() {
            Node::Text(t) => s.push_str(t),
            Node::Element(e) if e.name() == "br" => s.push('\n'),
            _ => {}
        }
    }
    s
}

fn code_lang(el: &Element) -> Option<String> {
    el.classes().find_map(|c| c.strip_prefix("language-").or_else(|| c.strip_prefix("lang-")).map(str::to_string))
}

fn descendant_node<'a>(n: NodeRef<'a, Node>, name: &str) -> Option<NodeRef<'a, Node>> {
    n.descendants().find(|d| matches!(d.value(), Node::Element(e) if e.name() == name))
}

fn descendant<'a>(n: NodeRef<'a, Node>, name: &str) -> Option<&'a Element> {
    descendant_node(n, name).and_then(|d| d.value().as_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_common_structures() {
        let base = Url::parse("https://ex.com/post/").unwrap();
        let html = r#"
          <div><h2>Intro</h2>
          <p>Some <strong>bold</strong> and <a href="/x">a link</a>.<br>Next line.</p>
          <figure><img src="pic.jpg" alt="A pic"><figcaption>The <em>caption</em></figcaption></figure>
          <ul><li>one</li><li><p>two</p><ol start="5"><li>nested</li></ol></li></ul>
          <blockquote><p>quoted</p></blockquote>
          <pre><code class="language-rust">fn main() {}
</code></pre>
          <table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>
          <script>alert(1)</script></div>"#;
        let blocks = html_to_blocks(html, Some(&base));
        assert!(matches!(&blocks[0], Block::Heading { level: 2, .. }));
        let Block::Paragraph(p) = &blocks[1] else { panic!("{:?}", blocks[1]) };
        assert_eq!(p[1], Span { text: "bold".into(), style: Style::BOLD, link: None });
        assert_eq!(p[3].link.as_deref(), Some("https://ex.com/x"));
        assert!(p[4].text.contains('\u{2028}'));
        let Block::Image { src, alt, caption } = &blocks[2] else { panic!() };
        assert_eq!((src.as_str(), alt.as_str()), ("https://ex.com/post/pic.jpg", "A pic"));
        assert_eq!(caption[1].style, Style::ITALIC);
        let Block::List { items, .. } = &blocks[3] else { panic!() };
        assert!(matches!(items[1][1], Block::List { ordered: true, start: 5, .. }));
        assert!(matches!(&blocks[4], Block::Quote(_)));
        assert_eq!(blocks[5], Block::Code { lang: Some("rust".into()), text: "fn main() {}\n".into() });
        let Block::Table { rows } = &blocks[6] else { panic!() };
        assert_eq!(rows.len(), 2);
        assert_eq!(blocks.len(), 7, "script must be dropped");
    }

    #[test]
    fn footnotes_jump_within_the_document() {
        let base = Url::parse("https://en.wikipedia.org/wiki/Pine_Gap").unwrap();
        let html = r##"<p>Claim.<sup id="cite_ref-1"><a href="#cite_note-1">[1]</a></sup> More.</p>
            <ol><li id="cite_note-1"><a href="#cite_ref-1">↑</a> <span>The source.</span></li></ol>
            <p id="unused">Not a target.</p>"##;
        let doc = boris_core::Document { meta: Default::default(), blocks: html_to_blocks(html, Some(&base)) };
        let layout = doc.layout();
        let jump = layout.spans.iter().find(|s| s.link.as_deref() == Some("boris-jump:cite_note-1")).expect("jump link");
        assert_eq!(&layout.text[jump.range.clone()], "[1]");
        let note = layout.anchor_offset("cite_note-1").expect("footnote anchor");
        assert!(layout.text[note..].trim_start_matches('\u{2060}').starts_with("↑"));
        assert!(layout.anchor_offset("cite_ref-1").is_some(), "back-link target");
        assert!(layout.anchor_offset("unused").is_none(), "ids nothing links to are not anchors");
        // Absolute links to the same page count too.
        assert_eq!(same_page_fragment("https://en.wikipedia.org/wiki/Pine_Gap#History", Some(&base)).as_deref(), Some("History"));
        assert_eq!(same_page_fragment("https://en.wikipedia.org/wiki/Other#x", Some(&base)), None);
    }

    #[test]
    fn fallback_moved_out_of_audio_by_parsing_is_dropped() {
        // The real dergigi.com markup: <p> around <audio>, fallback <p> inside it.
        let html = r#"<p> <audio controls=""> <source src="https://d.com/a.ogg" type="audio/mp4"><p>Your browser doesn't support HTML5 audio. Here is a <a href="https://d.com/a.ogg">link to the audio</a> instead.</p></audio> <span>Read by <a href="https://x.com/g">Guy</a>.</span></p><p>Body.</p>"#;
        let blocks = html_to_blocks(html, None);
        assert_eq!(blocks[0], Block::Audio { src: "https://d.com/a.ogg".into() });
        let texts: Vec<String> = blocks.iter().filter_map(|b| match b {
            Block::Paragraph(s) => Some(s.iter().map(|x| x.text.as_str()).collect()),
            _ => None,
        }).collect();
        assert!(texts.iter().all(|t| !t.contains("support")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("Read by")));
    }

    #[test]
    fn audio_becomes_a_player_without_fallback_text() {
        let base = Url::parse("https://ex.com/post/").unwrap();
        let html = r#"<audio controls> <source src="/a/talk.ogg" type="audio/mp4"/><p>Your browser doesn't support HTML5 audio.</p></audio><p>After.</p>"#;
        let blocks = html_to_blocks(html, Some(&base));
        assert_eq!(blocks[0], Block::Audio { src: "https://ex.com/a/talk.ogg".into() });
        assert_eq!(blocks.len(), 2, "fallback text dropped: {blocks:?}");
    }

    #[test]
    fn images_inside_paragraphs_split_them() {
        let blocks = html_to_blocks(r#"<p>before <img src="https://a/b.png"> after</p>"#, None);
        assert_eq!(blocks.len(), 3);
        assert!(matches!(blocks[1], Block::Image { .. }));
    }
}

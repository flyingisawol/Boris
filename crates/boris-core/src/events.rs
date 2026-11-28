//! Nostr event types Boris reads and writes, kept independent of any Nostr
//! library so they are trivially testable. Event shapes match web Boris
//! (read.withboris.com) exactly, so both clients interoperate.

use serde::{Deserialize, Serialize};
use url::Url;

pub mod kind {
    pub const METADATA: u16 = 0;
    pub const CONTACTS: u16 = 3;
    pub const DELETION: u16 = 5;
    pub const REACTION: u16 = 7;
    pub const WEBSITE_REACTION: u16 = 17;
    pub const HIGHLIGHT: u16 = 9802;
    pub const RELAY_LIST: u16 = 10002;
    pub const BOOKMARK_LIST: u16 = 10003;
    pub const LEGACY_BOOKMARK_SET: u16 = 30001;
    pub const BOOKMARK_SET: u16 = 30003;
    pub const LONG_FORM: u16 = 30023;
    pub const APP_DATA: u16 = 30078;
    pub const WEB_BOOKMARK: u16 = 39701;
    pub const READING_PROGRESS: u16 = 39802;
}

/// A signed event in its wire form (NIP-01 JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawEvent {
    pub id: String,
    pub pubkey: String,
    pub created_at: i64,
    pub kind: u16,
    pub tags: Vec<Vec<String>>,
    pub content: String,
    #[serde(default)]
    pub sig: String,
}

impl RawEvent {
    pub fn tag(&self, name: &str) -> Option<&str> {
        self.tags.iter().find(|t| t.first().map(String::as_str) == Some(name)).and_then(|t| t.get(1)).map(String::as_str)
    }

    pub fn tags_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [String]> + 'a {
        self.tags.iter().filter(move |t| t.first().map(String::as_str) == Some(name)).map(|t| &t[1..])
    }
}

/// An event to be signed (no id/pubkey/sig yet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventTemplate {
    pub kind: u16,
    pub created_at: i64,
    pub tags: Vec<Vec<String>>,
    pub content: String,
}

fn tag(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Web bookmarks (NIP-B0, kind 39701) — the primary way links enter the list.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebBookmark {
    /// Full URL (https:// + d tag unless the d tag carried a scheme).
    pub url: String,
    /// The d tag: URL without scheme.
    pub identifier: String,
    pub title: Option<String>,
    pub description: String,
    pub tags: Vec<String>,
    pub published_at: Option<i64>,
    pub created_at: i64,
    pub event_id: String,
    pub pubkey: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookmarkError {
    InvalidUrl,
}

impl std::error::Error for BookmarkError {}

impl std::fmt::Display for BookmarkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BookmarkError::InvalidUrl => write!(f, "not a valid http(s) URL"),
        }
    }
}

/// The NIP-B0 identifier for a URL: everything after `scheme://`, matching
/// web Boris (`host + pathname + search + hash` from the WHATWG URL API).
pub fn web_bookmark_identifier(url: &str) -> Result<(Url, String), BookmarkError> {
    let parsed = Url::parse(url.trim()).map_err(|_| BookmarkError::InvalidUrl)?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(BookmarkError::InvalidUrl);
    }
    let mut d = String::new();
    d.push_str(parsed.host_str().unwrap_or_default());
    if let Some(port) = parsed.port() {
        d.push(':');
        d.push_str(&port.to_string());
    }
    d.push_str(parsed.path());
    if let Some(q) = parsed.query().filter(|q| !q.is_empty()) {
        d.push('?');
        d.push_str(q);
    }
    if let Some(f) = parsed.fragment().filter(|f| !f.is_empty()) {
        d.push('#');
        d.push_str(f);
    }
    Ok((parsed, d))
}

impl WebBookmark {
    pub fn template(url: &str, title: Option<&str>, description: Option<&str>, tags: &[String], now: i64) -> Result<EventTemplate, BookmarkError> {
        let (_, d) = web_bookmark_identifier(url)?;
        let mut out = vec![tag(&["d", &d]), tag(&["published_at", &now.to_string()])];
        if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
            out.push(tag(&["title", t]));
        }
        for t in tags.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
            out.push(tag(&["t", t]));
        }
        Ok(EventTemplate {
            kind: kind::WEB_BOOKMARK,
            created_at: now,
            tags: out,
            content: description.unwrap_or_default().trim().to_string(),
        })
    }

    pub fn from_event(ev: &RawEvent) -> Option<Self> {
        if ev.kind != kind::WEB_BOOKMARK {
            return None;
        }
        let identifier = ev.tag("d")?.trim().to_string();
        if identifier.is_empty() {
            return None;
        }
        let url = if identifier.starts_with("http://") || identifier.starts_with("https://") {
            identifier.clone()
        } else {
            format!("https://{identifier}")
        };
        Some(WebBookmark {
            url,
            identifier,
            title: ev.tag("title").map(str::to_string).filter(|t| !t.trim().is_empty()),
            description: ev.content.clone(),
            tags: ev.tags_named("t").filter_map(|t| t.first().cloned()).collect(),
            published_at: ev.tag("published_at").and_then(|s| s.parse().ok()),
            created_at: ev.created_at,
            event_id: ev.id.clone(),
            pubkey: ev.pubkey.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// Long-form articles (NIP-23, kind 30023)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LongForm {
    pub identifier: String,
    pub pubkey: String,
    pub title: String,
    pub summary: Option<String>,
    pub image: Option<String>,
    pub published_at: Option<i64>,
    pub markdown: String,
    pub hashtags: Vec<String>,
    pub created_at: i64,
    pub event_id: String,
}

impl LongForm {
    pub fn from_event(ev: &RawEvent) -> Option<Self> {
        if ev.kind != kind::LONG_FORM {
            return None;
        }
        Some(LongForm {
            identifier: ev.tag("d").unwrap_or_default().to_string(),
            pubkey: ev.pubkey.clone(),
            title: ev.tag("title").unwrap_or("Untitled").to_string(),
            summary: ev.tag("summary").map(str::to_string),
            image: ev.tag("image").map(str::to_string),
            published_at: ev.tag("published_at").and_then(|s| s.parse().ok()),
            markdown: ev.content.clone(),
            hashtags: ev.tags_named("t").filter_map(|t| t.first().cloned()).collect(),
            created_at: ev.created_at,
            event_id: ev.id.clone(),
        })
    }

    /// `kind:pubkey:d` coordinate used by `a` tags.
    pub fn coordinate(&self) -> String {
        format!("{}:{}:{}", kind::LONG_FORM, self.pubkey, self.identifier)
    }
}

// ---------------------------------------------------------------------------
// Highlights (NIP-84, kind 9802)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HighlightSource {
    Url(String),
    /// `kind:pubkey:d` coordinate.
    Address(String),
    Event(String),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Highlight {
    pub event_id: String,
    pub pubkey: String,
    pub created_at: i64,
    pub text: String,
    pub context: Option<String>,
    pub comment: Option<String>,
    pub source: HighlightSource,
    pub authors: Vec<String>,
    /// Relay hint on the source's `a`/`e` tag, if the highlighter gave one.
    #[serde(default)]
    pub source_hint: Option<String>,
}

impl Highlight {
    pub fn from_event(ev: &RawEvent) -> Option<Self> {
        if ev.kind != kind::HIGHLIGHT || ev.content.trim().is_empty() {
            return None;
        }
        let source = if let Some(a) = ev.tag("a") {
            HighlightSource::Address(a.to_string())
        } else if let Some(e) = ev.tag("e") {
            HighlightSource::Event(e.to_string())
        } else if let Some(r) = ev
            .tags_named("r")
            .find(|t| t.get(2).map(String::as_str) != Some("mention"))
            .and_then(|t| t.first())
        {
            HighlightSource::Url(r.clone())
        } else {
            HighlightSource::Unknown
        };
        Some(Highlight {
            event_id: ev.id.clone(),
            pubkey: ev.pubkey.clone(),
            created_at: ev.created_at,
            text: ev.content.clone(),
            context: ev.tag("context").map(str::to_string).filter(|c| !c.trim().is_empty()),
            comment: ev.tag("comment").map(str::to_string).filter(|c| !c.trim().is_empty()),
            source_hint: ev
                .tags_named(match source {
                    HighlightSource::Address(_) => "a",
                    _ => "e",
                })
                .next()
                .and_then(|t| t.get(1))
                .filter(|h| h.starts_with("wss://") || h.starts_with("ws://"))
                .cloned(),
            source,
            authors: ev.tags_named("p").filter_map(|t| t.first().cloned()).collect(),
        })
    }
}

// ---------------------------------------------------------------------------
// The reading list: everything bookmarked, merged and deduplicated.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ItemTarget {
    Web { url: String },
    /// A long-form article by coordinate (`30023:pubkey:d`).
    Article { coordinate: String },
    /// A plain note or other event referenced by id.
    Event { id: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadingItem {
    pub target: ItemTarget,
    pub title: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    /// When it was saved (unix seconds), for newest-first ordering.
    pub saved_at: i64,
    /// Web bookmark event backing this item, if any (needed to delete it).
    pub web_bookmark: Option<WebBookmark>,
    /// Relay hint from the bookmark tag (`["e", id, "wss://…"]`), if any.
    #[serde(default)]
    pub relay_hint: Option<String>,
    /// Set when a lookup on relays found nothing for this item.
    #[serde(default)]
    pub missing: bool,
    /// Position within its NIP-51 list. Lists append new entries at the end,
    /// so for items saved in the same list version, higher = more recent.
    #[serde(default)]
    pub position: u32,
    /// Display name of the note's or article's author, once known.
    #[serde(default)]
    pub author: Option<String>,
    /// Kind of the referenced event, once fetched (e.g. 1 note, 30023 article).
    #[serde(default)]
    pub event_kind: Option<u16>,
    /// Archived (finished reading): a 📚 reaction by the user, like web Boris.
    #[serde(default)]
    pub archived: bool,
    /// Ids of the archive reactions (deleted to un-archive).
    #[serde(default)]
    pub archive_reactions: Vec<String>,
}

/// What a reading-list item is, for filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Category {
    /// A web page you saved (NIP-B0 web bookmark or a URL in a list).
    Link,
    /// A Nostr long-form article (NIP-23).
    Article,
    /// A Nostr note (including notes that link out).
    Note,
    /// Anything whose link is a video.
    Video,
}

impl Category {
    pub const ALL: [Category; 4] = [Category::Link, Category::Article, Category::Note, Category::Video];

    pub fn label(self) -> &'static str {
        match self {
            Category::Link => "Links",
            Category::Article => "Articles",
            Category::Note => "Notes",
            Category::Video => "Videos",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Category::Link => "link",
            Category::Article => "article",
            Category::Note => "note",
            Category::Video => "video",
        }
    }

    pub fn from_key(key: &str) -> Option<Category> {
        Category::ALL.into_iter().find(|c| c.key() == key)
    }
}

/// Video hosts and files (web Boris's list, plus Rumble).
pub fn is_video_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let host = Url::parse(&lower).ok().and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").trim_start_matches("m.").to_string()));
    const HOSTS: &[&str] = &["youtube.com", "youtu.be", "vimeo.com", "dailymotion.com", "dai.ly", "video.twimg.com", "rumble.com"];
    if host.as_deref().is_some_and(|h| HOSTS.iter().any(|v| h == *v || h.ends_with(&format!(".{v}")))) {
        return true;
    }
    let path = lower.split(['?', '#']).next().unwrap_or(&lower);
    [".mp4", ".webm", ".mov", ".m4v", ".mkv", ".avi"].iter().any(|e| path.ends_with(e))
}

impl ReadingItem {
    pub fn key(&self) -> String {
        match &self.target {
            ItemTarget::Web { url } => normalize_url_key(url),
            ItemTarget::Article { coordinate } => coordinate.clone(),
            ItemTarget::Event { id } => id.clone(),
        }
    }

    pub fn display_title(&self) -> String {
        if let Some(t) = self.title.as_deref().filter(|t| !t.trim().is_empty()) {
            return decode_entities(t.trim());
        }
        match &self.target {
            ItemTarget::Web { url } => url.trim_start_matches("https://").trim_start_matches("http://").to_string(),
            ItemTarget::Article { .. } => "Article".into(),
            ItemTarget::Event { .. } => "Note".into(),
        }
    }

    pub fn category(&self) -> Category {
        match &self.target {
            ItemTarget::Web { url } if is_video_url(url) => Category::Video,
            ItemTarget::Web { .. } => Category::Link,
            ItemTarget::Article { .. } => Category::Article,
            ItemTarget::Event { .. } if self.event_kind == Some(kind::LONG_FORM) => Category::Article,
            ItemTarget::Event { .. } if self.description.as_deref().is_some_and(is_video_url) => Category::Video,
            ItemTarget::Event { .. } => Category::Note,
        }
    }

    pub fn domain(&self) -> Option<String> {
        match &self.target {
            ItemTarget::Web { url } => Url::parse(url).ok()?.host_str().map(|h| h.trim_start_matches("www.").to_string()),
            _ => None,
        }
    }
}

/// Decodes the HTML entities that commonly leak into saved titles.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let decoded = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            "mdash" => Some('\u{2014}'),
            "ndash" => Some('\u{2013}'),
            "hellip" => Some('\u{2026}'),
            "lsquo" => Some('\u{2018}'),
            "rsquo" => Some('\u{2019}'),
            "ldquo" => Some('\u{201C}'),
            "rdquo" => Some('\u{201D}'),
            n if n.starts_with("#x") || n.starts_with("#X") => u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32),
            n if n.starts_with('#') => n[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Key used to deduplicate URLs saved from different places.
pub fn normalize_url_key(url: &str) -> String {
    match web_bookmark_identifier(url) {
        Ok((_, d)) => {
            let d = d.trim_start_matches("www.");
            d.strip_suffix('/').unwrap_or(d).to_string()
        }
        Err(_) => url.to_string(),
    }
}

/// Builds the reading list from web bookmarks and NIP-51 list events.
/// Newest-saved first; a URL appears once (the most recent save wins).
pub fn build_reading_list(events: &[RawEvent]) -> Vec<ReadingItem> {
    use std::collections::HashMap;
    let mut items: HashMap<String, ReadingItem> = HashMap::new();
    let mut add = |item: ReadingItem| {
        let key = item.key();
        match items.get(&key) {
            Some(existing) if existing.saved_at >= item.saved_at => {}
            _ => {
                items.insert(key, item);
            }
        }
    };
    let deleted = Deletions::collect(events);
    // Only the newest version of each list counts (replaceable events).
    let mut latest_lists: HashMap<(u16, String, String), &RawEvent> = HashMap::new();
    for ev in events {
        match ev.kind {
            kind::WEB_BOOKMARK => {
                if deleted.covers(ev) {
                    continue;
                }
                if let Some(b) = WebBookmark::from_event(ev) {
                    add(ReadingItem {
                        target: ItemTarget::Web { url: b.url.clone() },
                        title: b.title.clone(),
                        description: Some(b.description.clone()).filter(|d| !d.is_empty()),
                        tags: b.tags.clone(),
                        saved_at: b.created_at,
                        web_bookmark: Some(b),
                        relay_hint: None,
                        missing: false,
                        position: 0,
                        author: None,
                        event_kind: None,
                        archived: false,
                        archive_reactions: vec![],
                    });
                }
            }
            kind::BOOKMARK_LIST | kind::BOOKMARK_SET | kind::LEGACY_BOOKMARK_SET => {
                let key = (ev.kind, ev.pubkey.clone(), ev.tag("d").unwrap_or_default().to_string());
                match latest_lists.get(&key) {
                    Some(prev) if prev.created_at >= ev.created_at => {}
                    _ => {
                        latest_lists.insert(key, ev);
                    }
                }
            }
            _ => {}
        }
    }
    for ev in latest_lists.values() {
        // Public tags only; private (encrypted) entries are merged by the caller after decryption.
        for item in list_items_from_tags(&ev.tags, ev.created_at) {
            add(item);
        }
    }
    let mut list: Vec<ReadingItem> = items.into_values().collect();
    apply_archives(&mut list, events, &deleted);
    // Newest first; within one list version, later entries are newer.
    list.sort_by(|a, b| b.saved_at.cmp(&a.saved_at).then_with(|| b.position.cmp(&a.position)).then_with(|| a.key().cmp(&b.key())));
    list
}

// ---------------------------------------------------------------------------
// Archive (finished reading) — the same reactions web Boris uses.
// ---------------------------------------------------------------------------

/// The reaction content that means "archived" (web Boris).
pub const ARCHIVE_EMOJI: &str = "\u{1F4DA}";

/// URL form used in website archive reactions, matching web Boris: no
/// fragment, no trailing slash.
pub fn archive_url_key(url: &str) -> String {
    match Url::parse(url.trim()) {
        Ok(mut u) => {
            u.set_fragment(None);
            let s = u.to_string();
            s.strip_suffix('/').map(str::to_string).unwrap_or(s)
        }
        Err(_) => url.trim().to_string(),
    }
}

/// Archives a web page: kind 17 (reaction to a website) with an `r` tag.
pub fn website_archive_template(url: &str, now: i64) -> EventTemplate {
    EventTemplate { kind: kind::WEBSITE_REACTION, created_at: now, tags: vec![tag(&["r", &archive_url_key(url)])], content: ARCHIVE_EMOJI.into() }
}

/// Archives a Nostr note/article: kind 7 with `e`, `p`, `k` (and `a`).
pub fn event_archive_template(event_id: &str, author: &str, event_kind: u16, coordinate: Option<&str>, now: i64) -> EventTemplate {
    let mut tags = vec![tag(&["e", event_id]), tag(&["p", author]), tag(&["k", &event_kind.to_string()])];
    if let Some(a) = coordinate {
        tags.push(tag(&["a", a]));
    }
    EventTemplate { kind: kind::REACTION, created_at: now, tags, content: ARCHIVE_EMOJI.into() }
}

/// A NIP-09 deletion request for events (by id) of one kind.
pub fn deletion_template(ids: &[String], of_kind: u16, now: i64) -> EventTemplate {
    let mut tags: Vec<Vec<String>> = ids.iter().map(|id| tag(&["e", id])).collect();
    tags.push(tag(&["k", &of_kind.to_string()]));
    EventTemplate { kind: kind::DELETION, created_at: now, tags, content: String::new() }
}

fn apply_archives(list: &mut [ReadingItem], events: &[RawEvent], deleted: &Deletions) {
    use std::collections::HashMap;
    let mut urls: HashMap<String, Vec<String>> = HashMap::new();
    let mut ids: HashMap<String, Vec<String>> = HashMap::new();
    let mut coords: HashMap<String, Vec<String>> = HashMap::new();
    for ev in events {
        if !matches!(ev.kind, kind::REACTION | kind::WEBSITE_REACTION) || ev.content != ARCHIVE_EMOJI || deleted.covers(ev) {
            continue;
        }
        if ev.kind == kind::WEBSITE_REACTION {
            if let Some(r) = ev.tag("r") {
                urls.entry(archive_url_key(r)).or_default().push(ev.id.clone());
            }
        } else {
            for e in ev.tags_named("e").filter_map(|t| t.first()) {
                ids.entry(e.clone()).or_default().push(ev.id.clone());
            }
            for a in ev.tags_named("a").filter_map(|t| t.first()) {
                coords.entry(a.clone()).or_default().push(ev.id.clone());
            }
        }
    }
    for item in list.iter_mut() {
        let found = match &item.target {
            ItemTarget::Web { url } => urls.get(&archive_url_key(url)),
            ItemTarget::Event { id } => ids.get(id),
            ItemTarget::Article { coordinate } => coords.get(coordinate),
        };
        if let Some(reactions) = found {
            item.archived = true;
            item.archive_reactions = reactions.clone();
        }
    }
}

// ---------------------------------------------------------------------------
// Removing an entry from a NIP-51 list (republish the list without it).
// ---------------------------------------------------------------------------

/// Does this list tag refer to `target`?
pub fn tag_refers_to(tag: &[String], target: &ItemTarget) -> bool {
    match (tag.first().map(String::as_str), tag.get(1), target) {
        (Some("r"), Some(v), ItemTarget::Web { url }) => normalize_url_key(v) == normalize_url_key(url),
        (Some("a"), Some(v), ItemTarget::Article { coordinate }) => v == coordinate,
        (Some("e"), Some(v), ItemTarget::Event { id }) => v == id,
        _ => false,
    }
}

/// The list's tags without entries for `target`, and the removed entries.
pub fn tags_without(tags: &[Vec<String>], target: &ItemTarget) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    tags.iter().cloned().partition(|t| !tag_refers_to(t, target))
}

/// NIP-09 deletions: by event id, or by address up to a timestamp.
#[derive(Default)]
pub struct Deletions {
    ids: std::collections::HashSet<String>,
    addresses: std::collections::HashMap<String, i64>,
}

impl Deletions {
    pub fn collect(events: &[RawEvent]) -> Self {
        let mut d = Deletions::default();
        for ev in events.iter().filter(|e| e.kind == kind::DELETION) {
            for t in ev.tags_named("e") {
                if let Some(id) = t.first() {
                    d.ids.insert(id.clone());
                }
            }
            for t in ev.tags_named("a") {
                if let Some(addr) = t.first() {
                    // Only the author may delete their own addressable events.
                    if addr.split(':').nth(1) == Some(ev.pubkey.as_str()) {
                        let at = d.addresses.entry(addr.clone()).or_insert(0);
                        *at = (*at).max(ev.created_at);
                    }
                }
            }
        }
        d
    }

    pub fn covers(&self, ev: &RawEvent) -> bool {
        if self.ids.contains(&ev.id) {
            return true;
        }
        let addr = format!("{}:{}:{}", ev.kind, ev.pubkey, ev.tag("d").unwrap_or_default());
        self.addresses.get(&addr).is_some_and(|&at| ev.created_at <= at)
    }
}

/// The `alt` text web Boris puts on highlights; kept identical for interop.
pub const HIGHLIGHT_ALT: &str = "Highlight created by Boris. read.withboris.com";

/// A new highlight (NIP-84, kind 9802), shaped like web Boris's:
/// content = the selected text; the source as `r` (URL), `a` (article
/// address) or `e` (note); the source's author as `p`; optional `context`
/// and `comment`; and the Boris `alt` tag.
#[allow(clippy::too_many_arguments)]
pub fn highlight_template(
    text: &str,
    source: &ItemTarget,
    source_author: Option<&str>,
    context: Option<&str>,
    comment: Option<&str>,
    now: i64,
    source_hint: Option<&str>,
    author_hint: Option<&str>,
) -> EventTemplate {
    // Relay hints (third element) help other clients find the source and its author.
    let with_hint = |name: &str, value: &str, hint: Option<&str>| match hint.filter(|h| !h.is_empty()) {
        Some(h) => tag(&[name, value, h]),
        None => tag(&[name, value]),
    };
    let mut tags = vec![match source {
        ItemTarget::Web { url } => tag(&["r", url]),
        ItemTarget::Article { coordinate } => with_hint("a", coordinate, source_hint),
        ItemTarget::Event { id } => with_hint("e", id, source_hint),
    }];
    if let Some(pk) = source_author.filter(|p| p.len() == 64) {
        tags.push(with_hint("p", pk, author_hint));
    }
    // Context only when it adds something: not when the selection already
    // is the whole sentence (ignoring punctuation, quotes and spacing).
    let letters = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    if let Some(c) = context.map(str::trim).filter(|c| !c.is_empty() && letters(c) != letters(text)) {
        tags.push(tag(&["context", c]));
    }
    if let Some(c) = comment.map(str::trim).filter(|c| !c.is_empty()) {
        tags.push(tag(&["comment", c]));
    }
    tags.push(tag(&["alt", HIGHLIGHT_ALT]));
    EventTemplate { kind: kind::HIGHLIGHT, created_at: now, tags, content: text.trim().to_string() }
}

/// Template for deleting a web bookmark (NIP-09, by id and address).
pub fn delete_web_bookmark_template(b: &WebBookmark, now: i64) -> EventTemplate {
    EventTemplate {
        kind: kind::DELETION,
        created_at: now,
        tags: vec![
            tag(&["e", &b.event_id]),
            tag(&["a", &format!("{}:{}:{}", kind::WEB_BOOKMARK, b.pubkey, b.identifier)]),
            tag(&["k", &kind::WEB_BOOKMARK.to_string()]),
        ],
        content: String::new(),
    }
}

/// Turns NIP-51 bookmark tags (`r`, `a`, `e`) into reading items.
pub fn list_items_from_tags(tags: &[Vec<String>], saved_at: i64) -> Vec<ReadingItem> {
    tags.iter()
        .enumerate()
        .filter_map(|(position, t)| {
            let value = t.get(1)?.clone();
            let target = match t.first()?.as_str() {
                "r" if value.starts_with("http") => ItemTarget::Web { url: value },
                "a" if value.starts_with("30023:") => ItemTarget::Article { coordinate: value },
                "e" => ItemTarget::Event { id: value },
                _ => return None,
            };
            let relay_hint = t.get(2).filter(|h| h.starts_with("wss://") || h.starts_with("ws://")).cloned();
            Some(ReadingItem { target, title: None, description: None, tags: vec![], saved_at, web_bookmark: None, relay_hint, missing: false, position: position as u32, author: None, event_kind: None, archived: false, archive_reactions: vec![] })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: u16, created_at: i64, tags: Vec<Vec<String>>, content: &str) -> RawEvent {
        RawEvent { id: format!("id{created_at}"), pubkey: "pk".into(), created_at, kind, tags, content: content.into(), sig: String::new() }
    }

    #[test]
    fn highlight_source_relay_hint() {
        let t = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let note = ev(kind::HIGHLIGHT, 1, vec![t(&["e", "abc", "wss://relay.example"]), t(&["p", "author"])], "quote");
        let h = Highlight::from_event(&note).unwrap();
        assert_eq!(h.source, HighlightSource::Event("abc".into()));
        assert_eq!(h.source_hint.as_deref(), Some("wss://relay.example"));
        // Not a relay URL (e.g. a marker in the hint slot): ignored.
        let marked = ev(kind::HIGHLIGHT, 2, vec![t(&["a", "30023:pk:d", "source"])], "quote");
        assert_eq!(Highlight::from_event(&marked).unwrap().source_hint, None);
        let web = ev(kind::HIGHLIGHT, 3, vec![t(&["r", "https://x.y/a"])], "quote");
        assert_eq!(Highlight::from_event(&web).unwrap().source_hint, None);
    }

    #[test]
    fn web_bookmark_identifier_matches_whatwg() {
        assert_eq!(web_bookmark_identifier("https://example.com").unwrap().1, "example.com/");
        assert_eq!(web_bookmark_identifier("https://a.com:8443/x/y?q=1#frag").unwrap().1, "a.com:8443/x/y?q=1#frag");
        assert_eq!(web_bookmark_identifier("http://a.com/p?").unwrap().1, "a.com/p");
        assert!(web_bookmark_identifier("ftp://a.com").is_err());
        assert!(web_bookmark_identifier("not a url").is_err());
    }

    #[test]
    fn web_bookmark_template_matches_web_boris() {
        let t = WebBookmark::template("https://blog.example/post", Some(" A Post "), Some("desc "), &["boris".into(), " ".into()], 100).unwrap();
        assert_eq!(t.kind, 39701);
        assert_eq!(t.content, "desc");
        assert_eq!(
            t.tags,
            vec![tag(&["d", "blog.example/post"]), tag(&["published_at", "100"]), tag(&["title", "A Post"]), tag(&["t", "boris"])]
        );
    }

    #[test]
    fn web_bookmark_roundtrip() {
        let t = WebBookmark::template("https://x.com/a", Some("T"), None, &[], 5).unwrap();
        let b = WebBookmark::from_event(&ev(t.kind, t.created_at, t.tags, &t.content)).unwrap();
        assert_eq!(b.url, "https://x.com/a");
        assert_eq!(b.title.as_deref(), Some("T"));
    }

    #[test]
    fn reading_list_dedupes_newest_first() {
        let events = vec![
            ev(39701, 10, vec![tag(&["d", "a.com/x"]), tag(&["title", "Old"])], ""),
            ev(39701, 20, vec![tag(&["d", "www.a.com/x/"]), tag(&["title", "New"])], ""),
            ev(39701, 15, vec![tag(&["d", "b.com/"])], ""),
            ev(10003, 12, vec![tag(&["r", "https://c.com/z"]), tag(&["a", "30023:pk:slug"])], ""),
            ev(10003, 5, vec![tag(&["r", "https://stale.com"])], ""),
        ];
        let list = build_reading_list(&events);
        let titles: Vec<String> = list.iter().map(|i| i.display_title()).collect();
        assert_eq!(titles, vec!["New", "b.com/", "Article", "c.com/z"]);
    }

    #[test]
    fn highlight_template_matches_web_boris_and_parses_back() {
        let pk = "a".repeat(64);
        let src = ItemTarget::Article { coordinate: format!("30023:{pk}:slug") };
        let t = highlight_template(" the quote ", &src, Some(&pk), Some("Before. the quote here. After."), Some("so true"), 7, None, None);
        assert_eq!(t.kind, 9802);
        assert_eq!(t.content, "the quote");
        assert_eq!(t.tags[0], tag(&["a", &format!("30023:{pk}:slug")]));
        assert_eq!(t.tags[1], tag(&["p", &pk]));
        assert_eq!(t.tags.last().unwrap(), &tag(&["alt", HIGHLIGHT_ALT]));
        let h = Highlight::from_event(&ev(t.kind, t.created_at, t.tags.clone(), &t.content)).unwrap();
        assert_eq!(h.source, HighlightSource::Address(format!("30023:{pk}:slug")));
        assert_eq!(h.comment.as_deref(), Some("so true"));
        let web = highlight_template("x", &ItemTarget::Web { url: "https://a.com/p".into() }, None, None, None, 1, None, None);
        // Relay hints on the source and author tags.
        let hinted = highlight_template("x", &src, Some(&pk), None, None, 1, Some("wss://src.relay"), Some("wss://author.relay"));
        assert_eq!(hinted.tags[0], tag(&["a", &format!("30023:{pk}:slug"), "wss://src.relay"]));
        assert_eq!(hinted.tags[1], tag(&["p", &pk, "wss://author.relay"]));
        assert_eq!(web.tags[0], tag(&["r", "https://a.com/p"]));
        // A whole sentence selected (even without its full stop): no context tag.
        let whole = highlight_template("Bitcoin is the rediscovery of money", &ItemTarget::Web { url: "https://a".into() }, None, Some("Bitcoin is the rediscovery of money."), None, 1, None, None);
        assert!(!whole.tags.iter().any(|t| t[0] == "context"), "{:?}", whole.tags);
    }

    #[test]
    fn list_entries_newest_last_sort_first() {
        let events = vec![ev(10003, 5, vec![tag(&["e", "aaaa"]), tag(&["e", "zzzz"]), tag(&["e", "mmmm"])], "")];
        let ids: Vec<String> = build_reading_list(&events).iter().map(|i| i.key()).collect();
        assert_eq!(ids, vec!["mmmm", "zzzz", "aaaa"], "list order reversed: most recently added first");
    }

    #[test]
    fn categories() {
        let mut item = |target: ItemTarget, desc: Option<&str>, kind: Option<u16>| ReadingItem {
            target,
            title: None,
            description: desc.map(str::to_string),
            tags: vec![],
            saved_at: 0,
            web_bookmark: None,
            relay_hint: None,
            missing: false,
            position: 0,
            author: None,
            event_kind: kind,
            archived: false,
            archive_reactions: vec![],
        };
        let web = |u: &str| ItemTarget::Web { url: u.into() };
        let ev = || ItemTarget::Event { id: "x".into() };
        assert_eq!(item(web("https://blog.example/post"), None, None).category(), Category::Link);
        assert_eq!(item(web("https://www.youtube.com/watch?v=1"), None, None).category(), Category::Video);
        assert_eq!(item(web("https://cdn.example/clip.MP4?x=1"), None, None).category(), Category::Video);
        assert_eq!(item(ItemTarget::Article { coordinate: "30023:p:d".into() }, None, None).category(), Category::Article);
        assert_eq!(item(ev(), None, Some(30023)).category(), Category::Article);
        assert_eq!(item(ev(), Some("https://youtu.be/abc"), Some(1)).category(), Category::Video);
        assert_eq!(item(ev(), Some("https://github.com/x"), Some(1)).category(), Category::Note);
        assert_eq!(item(ev(), None, Some(1)).category(), Category::Note);
        assert!(!is_video_url("https://notyoutube.com.evil/x"));
    }

    #[test]
    fn archive_reactions_match_web_boris_and_can_be_undone() {
        // Web page: kind 17, r = URL without fragment or trailing slash.
        let t = website_archive_template("https://Blog.example/post/#section", 9);
        assert_eq!((t.kind, t.content.as_str()), (17, "\u{1F4DA}"));
        assert_eq!(t.tags, vec![tag(&["r", "https://blog.example/post"])]);
        // Note/article: kind 7 with e, p, k (and a).
        let a = event_archive_template("ee", "pp", 30023, Some("30023:pp:d"), 9);
        assert_eq!(a.tags, vec![tag(&["e", "ee"]), tag(&["p", "pp"]), tag(&["k", "30023"]), tag(&["a", "30023:pp:d"])]);

        let bookmark = ev(39701, 1, vec![tag(&["d", "blog.example/post/"])], "");
        let note_list = ev(10003, 2, vec![tag(&["e", "noteid"])], "");
        let mut web_archive = ev(17, 3, t.tags.clone(), "\u{1F4DA}");
        web_archive.id = "reaction-web".into();
        let mut note_archive = ev(7, 4, vec![tag(&["e", "noteid"]), tag(&["p", "x"]), tag(&["k", "1"])], "\u{1F4DA}");
        note_archive.id = "reaction-note".into();
        let like = ev(7, 5, vec![tag(&["e", "noteid"])], "+");
        let list = build_reading_list(&[bookmark.clone(), note_list.clone(), web_archive.clone(), note_archive.clone(), like]);
        assert!(list.iter().all(|i| i.archived), "{list:?}");
        let web = list.iter().find(|i| matches!(i.target, ItemTarget::Web { .. })).unwrap();
        assert_eq!(web.archive_reactions, vec!["reaction-web".to_string()]);

        // Un-archive = delete the reaction.
        let unarchive = ev(5, 6, deletion_template(&["reaction-web".into()], 17, 6).tags, "");
        let list = build_reading_list(&[bookmark, note_list, web_archive, note_archive, unarchive]);
        let web = list.iter().find(|i| matches!(i.target, ItemTarget::Web { .. })).unwrap();
        assert!(!web.archived);
        assert!(list.iter().any(|i| i.archived), "the note stays archived");
    }

    #[test]
    fn list_entries_can_be_removed_by_target() {
        let tags = vec![tag(&["d", "x"]), tag(&["e", "aa"]), tag(&["r", "https://www.a.com/p/"]), tag(&["a", "30023:p:d"])];
        let (kept, removed) = tags_without(&tags, &ItemTarget::Web { url: "https://a.com/p".into() });
        assert_eq!(removed, vec![tag(&["r", "https://www.a.com/p/"])]);
        assert_eq!(kept.len(), 3);
        let (_, removed) = tags_without(&tags, &ItemTarget::Event { id: "aa".into() });
        assert_eq!(removed.len(), 1);
        let (kept, removed) = tags_without(&tags, &ItemTarget::Event { id: "zz".into() });
        assert!(removed.is_empty());
        assert_eq!(kept, tags, "d tag and others untouched");
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(decode_entities("The Machine &mdash; Citadel21 &#39;x&#x27; &bogus; & more"), "The Machine \u{2014} Citadel21 'x' &bogus; & more");
    }

    #[test]
    fn deletions_hide_bookmarks() {
        let mut gone = ev(39701, 10, vec![tag(&["d", "gone.com/"])], "");
        gone.pubkey = "pk".into();
        let resaved = ev(39701, 30, vec![tag(&["d", "back.com/"])], "");
        let events = vec![
            gone,
            resaved,
            ev(5, 20, vec![tag(&["a", "39701:pk:gone.com/"]), tag(&["a", "39701:pk:back.com/"])], ""),
        ];
        let list = build_reading_list(&events);
        assert_eq!(list.len(), 1, "re-saved after deletion stays");
        assert_eq!(list[0].display_title(), "back.com/");
    }

    #[test]
    fn highlight_prefers_address_then_url() {
        let h = Highlight::from_event(&ev(
            9802,
            1,
            vec![tag(&["r", "https://m.com", "", "mention"]), tag(&["r", "https://src.com/a"]), tag(&["context", "the ctx"])],
            "quoted",
        ))
        .unwrap();
        assert_eq!(h.source, HighlightSource::Url("https://src.com/a".into()));
        assert_eq!(h.context.as_deref(), Some("the ctx"));
    }
}

// ---------------------------------------------------------------------------
// boris:// links (see docs/url-scheme.md)
// ---------------------------------------------------------------------------

/// Where a `boris://` link points. `Naddr` is decoded by boris-nostr.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenTarget {
    Web { url: String },
    Naddr(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenRequest {
    pub target: OpenTarget,
    pub highlight: Option<String>,
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Parses `boris://r/<encoded url>` and `boris://a/<naddr>` (+ `?highlight=`).
pub fn parse_open_url(link: &str) -> Option<OpenRequest> {
    let rest = link.trim().strip_prefix("boris://")?;
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let highlight = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("highlight="))
        .filter(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase);
    let target = if let Some(enc) = path.strip_prefix("r/") {
        let url = percent_decode(enc)?;
        let parsed = Url::parse(&url).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        OpenTarget::Web { url }
    } else if let Some(naddr) = path.strip_prefix("a/") {
        naddr.starts_with("naddr1").then(|| OpenTarget::Naddr(naddr.to_string()))?
    } else {
        return None;
    };
    Some(OpenRequest { target, highlight })
}

#[cfg(test)]
mod open_url_tests {
    use super::*;

    #[test]
    fn parses_the_test_vectors() {
        let r = parse_open_url("boris://r/https%3A%2F%2Fexample.com%2Fa%20b?highlight=cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd").unwrap();
        assert_eq!(r.target, OpenTarget::Web { url: "https://example.com/a b".into() });
        assert_eq!(r.highlight.as_deref(), Some("cd".repeat(32).as_str()));
        assert_eq!(parse_open_url("boris://a/naddr1xyz").unwrap().target, OpenTarget::Naddr("naddr1xyz".into()));
        assert!(parse_open_url("boris://x/nonsense").is_none());
        assert!(parse_open_url("boris://r/javascript%3Aalert(1)").is_none());
        assert!(parse_open_url("boris://e/note1abc").is_none());
    }
}

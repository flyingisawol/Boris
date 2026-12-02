//! Boris reader: turns a URL or a NIP-23 article into a [`Document`].

mod html;
mod markdown;

use std::time::Duration;

use boris_core::events::LongForm;
use boris_core::{Block, Document, Meta};
use url::Url;

pub use html::html_to_blocks;
pub use markdown::markdown_to_blocks;

#[derive(Debug, thiserror::Error)]
pub enum ReaderError {
    #[error("Only http(s) links can be opened.")]
    InvalidUrl,
    #[error("The page couldn't be loaded ({0}).")]
    Http(String),
    #[error("This link isn't a web page ({0}).")]
    NotHtml(String),
    #[error("The page is too large to open in the reader.")]
    TooLarge,
    #[error("No readable article was found on this page.")]
    NoArticle,
    #[error("This link isn't a PDF.")]
    NotPdf,
}

impl ReaderError {
    /// The link served a PDF (or something that may be one) rather than a page.
    pub fn may_be_pdf(&self) -> bool {
        matches!(self, ReaderError::NotHtml(t) if t.contains("pdf") || t == "application/octet-stream" || t == "binary/octet-stream")
    }
}

/// Whether a URL names a PDF file by its path (`…/paper.pdf`).
pub fn looks_like_pdf(url: &str) -> bool {
    Url::parse(url.trim()).is_ok_and(|u| u.path().to_ascii_lowercase().ends_with(".pdf"))
}

/// Whether `bytes` are a PDF file (the `%PDF-` signature near the start).
pub fn is_pdf(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(1024)].windows(5).any(|w| w == b"%PDF-")
}

const MAX_BYTES: u64 = 10 * 1024 * 1024;
/// PDFs (papers, books) run much larger than web pages.
const MAX_PDF_BYTES: u64 = 100 * 1024 * 1024;
const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15 Boris/0.1";

#[derive(Clone)]
pub struct Reader {
    client: reqwest::Client,
    /// Directory for extracted articles (JSON), if caching is enabled.
    cache_dir: Option<std::path::PathBuf>,
}

/// Extracted articles are reused for this long before re-fetching.
const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// Bumped whenever extraction output changes, so cached articles are rebuilt.
pub const FORMAT_VERSION: u32 = 4;

/// Stable 64-bit FNV-1a hash, for cache file names.
fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

impl Default for Reader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(25))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .expect("http client");
        Reader { client, cache_dir: None }
    }

    /// Caches extracted articles in `dir`, so re-opening is a disk read.
    pub fn with_cache(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        let dir = dir.into();
        if std::fs::create_dir_all(&dir).is_ok() {
            self.cache_dir = Some(dir);
        }
        self
    }

    fn cache_file(&self, url: &str) -> Option<std::path::PathBuf> {
        Some(self.cache_dir.as_ref()?.join(format!("v{FORMAT_VERSION}-{:016x}.json", fnv1a(url.trim()))))
    }

    /// A cached article, if present and fresh.
    pub fn cached(&self, url: &str) -> Option<Document> {
        let path = self.cache_file(url)?;
        let age = std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()?;
        if age > CACHE_TTL {
            return None;
        }
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// Reads an article: from the cache if fresh, otherwise fetched,
    /// extracted and cached.
    pub async fn read_url(&self, url: &str) -> Result<Document, ReaderError> {
        if let Some(doc) = self.cached(url) {
            return Ok(doc);
        }
        let doc = self.fetch_url(url).await?;
        if let (Some(path), Ok(json)) = (self.cache_file(url), serde_json::to_vec(&doc)) {
            let _ = std::fs::write(path, json);
        }
        Ok(doc)
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.client
    }

    /// Fetches a web page and extracts its article (no cache).
    pub async fn fetch_url(&self, url: &str) -> Result<Document, ReaderError> {
        let parsed = Url::parse(url.trim()).map_err(|_| ReaderError::InvalidUrl)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ReaderError::InvalidUrl);
        }
        let res = self
            .client
            .get(parsed)
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml;q=0.9,*/*;q=0.5")
            .send()
            .await
            .map_err(|e| ReaderError::Http(short_error(&e)))?;
        if !res.status().is_success() {
            return Err(ReaderError::Http(format!("HTTP {}", res.status().as_u16())));
        }
        let ctype = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/html")
            .to_ascii_lowercase();
        if !(ctype.contains("html") || ctype.contains("xml") || ctype.starts_with("text/plain")) {
            return Err(ReaderError::NotHtml(ctype.split(';').next().unwrap_or_default().to_string()));
        }
        if res.content_length().is_some_and(|l| l > MAX_BYTES) {
            return Err(ReaderError::TooLarge);
        }
        let final_url = res.url().to_string();
        let body = res.text().await.map_err(|e| ReaderError::Http(short_error(&e)))?;
        if body.len() as u64 > MAX_BYTES {
            return Err(ReaderError::TooLarge);
        }
        extract(&body, &final_url)
    }
}

impl Reader {
    /// Downloads a PDF. Fails with [`ReaderError::NotPdf`] if the link
    /// serves something else (e.g. an HTML landing page).
    pub async fn fetch_pdf(&self, url: &str) -> Result<Vec<u8>, ReaderError> {
        let parsed = Url::parse(url.trim()).map_err(|_| ReaderError::InvalidUrl)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ReaderError::InvalidUrl);
        }
        let mut res = self
            .client
            .get(parsed)
            .header(reqwest::header::ACCEPT, "application/pdf,*/*;q=0.5")
            .send()
            .await
            .map_err(|e| ReaderError::Http(short_error(&e)))?;
        if !res.status().is_success() {
            return Err(ReaderError::Http(format!("HTTP {}", res.status().as_u16())));
        }
        if res.content_length().is_some_and(|l| l > MAX_PDF_BYTES) {
            return Err(ReaderError::TooLarge);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| ReaderError::Http(short_error(&e)))? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > MAX_PDF_BYTES {
                return Err(ReaderError::TooLarge);
            }
            // Bail out early on an HTML page served for a .pdf link.
            if bytes.len() >= 1024 && !is_pdf(&bytes) {
                return Err(ReaderError::NotPdf);
            }
        }
        if !is_pdf(&bytes) {
            return Err(ReaderError::NotPdf);
        }
        Ok(bytes)
    }
}

fn short_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "couldn't connect".into()
    } else {
        let mut s = e.to_string();
        if let Some(u) = e.url() {
            s = s.replace(u.as_str(), "")
        }
        s.trim().to_string()
    }
}

/// Extracts the main article from a page's HTML.
pub fn extract(html: &str, url: &str) -> Result<Document, ReaderError> {
    let mut readability = dom_smoothie::Readability::new(html, Some(url), None).map_err(|_| ReaderError::InvalidUrl)?;
    let article = readability.parse().map_err(|_| ReaderError::NoArticle)?;
    let base = Url::parse(url).ok();
    let mut blocks = html_to_blocks(&article.content, base.as_ref());
    let site_name = clean(article.site_name);
    let title = take_title_heading(&mut blocks, article.title.trim())
        .unwrap_or_else(|| strip_site_suffix(article.title.trim(), site_name.as_deref()));
    if blocks.is_empty() {
        return Err(ReaderError::NoArticle);
    }
    let image = article.image.as_deref().and_then(|i| base.as_ref().and_then(|b| b.join(i).ok())).map(String::from);
    Ok(Document {
        meta: Meta {
            title: if title.is_empty() { url.to_string() } else { title },
            byline: clean(article.byline),
            site_name,
            url: Some(article.url.unwrap_or_else(|| url.to_string())),
            image,
            summary: clean(article.excerpt),
            published_at: article.published_time.as_deref().and_then(parse_time),
            lang: clean(article.lang),
        },
        blocks,
    })
}

/// Builds a document from a NIP-23 long-form article.
pub fn long_form_document(article: &LongForm) -> Document {
    let mut blocks = markdown_to_blocks(&article.markdown);
    take_title_heading(&mut blocks, &article.title);
    Document {
        meta: Meta {
            title: article.title.clone(),
            byline: None,
            site_name: None,
            url: None,
            image: article.image.clone(),
            summary: article.summary.clone(),
            published_at: article.published_at.or(Some(article.created_at)),
            lang: None,
        },
        blocks,
    }
}

fn clean(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn parse_time(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim()).ok().map(|d| d.timestamp())
}

/// "My Post | Site" → "My Post" when the site name is known.
fn strip_site_suffix(title: &str, site: Option<&str>) -> String {
    if let Some(site) = site.filter(|s| !s.is_empty()) {
        for sep in [" | ", " - ", " \u{2013} ", " \u{2014} ", " · ", " :: ", " : "] {
            if let Some(rest) = title.strip_suffix(site).and_then(|t| t.strip_suffix(sep)) {
                if !rest.trim().is_empty() {
                    return rest.trim().to_string();
                }
            }
        }
    }
    title.to_string()
}

/// Many pages (and NIP-23 posts) open with the title as a heading. If the
/// page title starts with the first heading ("My Post" vs "My Post | Site"),
/// the heading is removed and returned as the cleaner title.
fn take_title_heading(blocks: &mut Vec<Block>, title: &str) -> Option<String> {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let Some(Block::Heading { spans, .. }) = blocks.first() else { return None };
    let heading: String = spans.iter().map(|s| s.text.as_str()).collect();
    let (h, t) = (norm(&heading), norm(title));
    if h.is_empty() || !t.starts_with(&h) {
        return None;
    }
    blocks.remove(0);
    Some(heading.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_pdfs() {
        assert!(looks_like_pdf("https://bitcoin.org/bitcoin.pdf"));
        assert!(looks_like_pdf("https://x.org/A/Paper.PDF?download=1"));
        assert!(!looks_like_pdf("https://x.org/pdf-tools"));
        assert!(is_pdf(b"%PDF-1.4\n..."));
        assert!(is_pdf(b"\xef\xbb\xbf%PDF-1.7"));
        assert!(!is_pdf(b"<!doctype html><html>"));
        assert!(ReaderError::NotHtml("application/pdf".into()).may_be_pdf());
        assert!(ReaderError::NotHtml("application/octet-stream".into()).may_be_pdf());
        assert!(!ReaderError::NotHtml("image/png".into()).may_be_pdf());
    }

    #[test]
    fn extracts_article_from_page() {
        let body = "<p>Bitcoin is a decentralized digital currency. It can be transferred on the peer-to-peer network. \
                    Transactions are verified by nodes through cryptography and recorded in a public distributed ledger.</p>"
            .repeat(6);
        let html = format!(
            r#"<html><head><title>My Post | Site</title><meta property="og:site_name" content="Site">
            <meta property="article:published_time" content="2024-05-01T12:00:00Z"></head>
            <body><nav><a href="/">Home</a></nav><article><h1>My Post</h1>{body}<img src="/a.png" alt="x"></article>
            <footer>© footer</footer></body></html>"#
        );
        let doc = extract(&html, "https://site.example/p/1").unwrap();
        assert_eq!(doc.meta.title, "My Post");
        assert_eq!(doc.meta.site_name.as_deref(), Some("Site"));
        assert_eq!(doc.meta.published_at, Some(1714564800));
        assert!(matches!(doc.blocks[0], Block::Paragraph(_)), "title heading dropped: {:?}", doc.blocks[0]);
        assert!(doc.blocks.iter().any(|b| matches!(b, Block::Image { src, .. } if src == "https://site.example/a.png")));
        let layout = doc.layout();
        assert!(!layout.text.contains("footer") && !layout.text.contains("Home"));
    }

    /// Live network test: `cargo test -p boris-reader -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn reads_live_page() {
        let doc = Reader::new().read_url("https://en.wikipedia.org/wiki/Nostr").await.unwrap();
        assert!(doc.meta.title.contains("Nostr"));
        assert!(doc.layout().word_count() > 300);
    }
}

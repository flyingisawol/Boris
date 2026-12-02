//! Prepared reading: complete, ready-to-render documents on disk.
//!
//! "Preparing" an item does everything opening it needs — fetch the note or
//! article, look up names, extract a linked web article, download every image,
//! fetch highlights — and stores the result. Opening a prepared item is then a
//! disk read and a render: no network, no "Loading…".
//!
//! Layout under `~/Library/Application Support/com.withboris.native/`:
//! `documents/<hash>.json` (prepared documents) and `images/<hash>` (image bytes).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use boris_core::events::{ItemTarget, ReadingItem};
use boris_core::{Block, Document};
use boris_nostr::Session;
use boris_reader::{long_form_document, Reader};
use serde::{Deserialize, Serialize};

/// How many items at the top of the list are kept prepared.
pub const WARM_COUNT: usize = 50;
/// Items prepared in parallel.
const WARM_PARALLEL: usize = 6;
/// Prepared web documents are rebuilt after this long (pages change).
const WEB_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_IMAGE_BYTES: u64 = 15_000_000;

#[derive(Clone, Serialize, Deserialize)]
pub struct Prepared {
    pub doc: Document,
    /// What highlights attach to (a note's linked article is highlighted by URL).
    pub highlight_target: ItemTarget,
    /// Pubkey (hex) of the source's author, tagged on new highlights so they
    /// see them. `None` for web pages.
    #[serde(default)]
    pub source_author: Option<String>,
    /// For a PDF: the downloaded file, shown as its pages (`doc` then only
    /// carries the title and URL).
    #[serde(default)]
    pub pdf: Option<PathBuf>,
}

#[derive(Clone)]
pub struct Library {
    session: Session,
    reader: Reader,
    documents: PathBuf,
    images: PathBuf,
    pdfs: PathBuf,
    /// One warm pass at a time; a later pass then only fills the gaps.
    warming: Arc<tokio::sync::Mutex<()>>,
}

fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

impl Library {
    pub fn new(session: Session, reader: Reader, base: PathBuf) -> Self {
        let documents = base.join("documents");
        let images = base.join("images");
        let pdfs = base.join("pdfs");
        let _ = std::fs::create_dir_all(&documents);
        let _ = std::fs::create_dir_all(&images);
        let _ = std::fs::create_dir_all(&pdfs);
        Library { session, reader, documents, images, pdfs, warming: Default::default() }
    }

    fn doc_path(&self, item: &ReadingItem) -> PathBuf {
        // Versioned with the extractor's output format: old documents are rebuilt.
        self.documents.join(format!("v{}-{:016x}.json", boris_reader::FORMAT_VERSION, fnv1a(&item.key())))
    }

    fn image_path(&self, url: &str) -> PathBuf {
        self.images.join(format!("{:016x}", fnv1a(url)))
    }

    /// A prepared document, if one is on disk and still fresh. Synchronous
    /// and fast (a small file read): safe to call on the main thread.
    pub fn cached(&self, item: &ReadingItem) -> Option<Prepared> {
        let path = self.doc_path(item);
        if matches!(item.target, ItemTarget::Web { .. }) {
            let age = std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()?;
            if age > WEB_TTL {
                return None;
            }
        }
        let prepared: Prepared = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        if prepared.pdf.as_ref().is_some_and(|p| !p.exists()) {
            return None;
        }
        Some(prepared)
    }

    /// Image bytes from disk, if downloaded before.
    pub fn cached_image(&self, url: &str) -> Option<Vec<u8>> {
        std::fs::read(self.image_path(url)).ok()
    }

    /// Image bytes: from disk, or downloaded and stored.
    pub async fn image(&self, url: &str) -> Option<Vec<u8>> {
        if let Some(bytes) = self.cached_image(url) {
            return Some(bytes);
        }
        let fetch = async {
            let res = self.reader.http().get(url).send().await.ok()?.error_for_status().ok()?;
            if res.content_length().is_some_and(|l| l > MAX_IMAGE_BYTES) {
                return None;
            }
            res.bytes().await.ok().map(|b| b.to_vec())
        };
        let bytes = tokio::time::timeout(Duration::from_secs(20), fetch).await.ok().flatten()?;
        let _ = std::fs::write(self.image_path(url), &bytes);
        Some(bytes)
    }

    /// Builds the complete document for an item and stores it.
    pub async fn prepare(&self, item: &ReadingItem) -> Result<Prepared, String> {
        let prepared = self.build(item).await?;
        if let Ok(json) = serde_json::to_vec(&prepared) {
            let _ = std::fs::write(self.doc_path(item), json);
        }
        Ok(prepared)
    }

    async fn build(&self, item: &ReadingItem) -> Result<Prepared, String> {
        let session = &self.session;
        let mut highlight_target = item.target.clone();
        let mut source_author: Option<String> = None;
        let doc = match &item.target {
            ItemTarget::Web { url } => {
                // A .pdf link is fetched as a PDF straight away; any other
                // link that turns out to serve one is too.
                if boris_reader::looks_like_pdf(url) {
                    match self.pdf(url).await {
                        Err(boris_reader::ReaderError::NotPdf) => {}
                        other => return other.map_err(|e| e.to_string()),
                    }
                }
                match self.reader.read_url(url).await {
                    Ok(doc) => doc,
                    Err(e) if e.may_be_pdf() => return self.pdf(url).await.map_err(|e| e.to_string()),
                    Err(e) => return Err(e.to_string()),
                }
            }
            ItemTarget::Article { coordinate } => match session.fetch_article(coordinate, item.relay_hint.as_deref()).await {
                Ok(Some(article)) => {
                    source_author = Some(article.pubkey.clone());
                    long_form_document(&article)
                }
                Ok(None) => return Err("This article couldn't be found on your relays.".into()),
                Err(e) => return Err(e.to_string()),
            },
            ItemTarget::Event { id } => match session.fetch_event(id, item.relay_hint.as_deref()).await {
                Ok(Some(ev)) if ev.kind == boris_core::events::kind::LONG_FORM => {
                    let a = boris_core::LongForm::from_event(&ev).ok_or("This article is malformed.")?;
                    highlight_target = ItemTarget::Article { coordinate: a.coordinate() };
                    source_author = Some(a.pubkey.clone());
                    long_form_document(&a)
                }
                Ok(Some(ev)) => {
                    source_author = Some(ev.pubkey.clone());
                    let note = session.note_document(&ev).await;
                    match boris_core::note::article_url(&ev.content) {
                        Some(url) => match self.reader.read_url(&url).await {
                            Ok(article) => {
                                // The highlightable text is the web article: its author isn't on Nostr.
                                source_author = None;
                                highlight_target = ItemTarget::Web { url };
                                note_with_article(note, article)
                            }
                            Err(_) => note,
                        },
                        None => note,
                    }
                }
                Ok(None) => return Err("This note couldn't be found on your relays.".into()),
                Err(e) => return Err(e.to_string()),
            },
        };
        Ok(Prepared { doc, highlight_target, source_author, pdf: None })
    }

    /// Downloads a PDF and stores it; the prepared document points at the file.
    async fn pdf(&self, url: &str) -> Result<Prepared, boris_reader::ReaderError> {
        let bytes = self.reader.fetch_pdf(url).await?;
        let path = self.pdfs.join(format!("{:016x}.pdf", fnv1a(url)));
        std::fs::write(&path, &bytes).map_err(|e| boris_reader::ReaderError::Http(e.to_string()))?;
        let title = crate::pdf::Pdf::from_bytes(&bytes).and_then(|p| p.title()).unwrap_or_else(|| pdf_name(url));
        let meta = boris_core::Meta { title, url: Some(url.to_string()), site_name: url_host(url), ..Default::default() };
        Ok(Prepared {
            doc: Document { meta, blocks: vec![] },
            highlight_target: ItemTarget::Web { url: url.to_string() },
            source_author: None,
            pdf: Some(path),
        })
    }

    /// Prepares the first [`WARM_COUNT`] items — document, images and
    /// highlights — in list order, [`WARM_PARALLEL`] at a time. Items already
    /// prepared only get their images checked. Returns how many are ready.
    pub async fn warm(&self, items: Vec<ReadingItem>) -> usize {
        let _single = self.warming.lock().await;
        let t = Instant::now();
        let permits = Arc::new(tokio::sync::Semaphore::new(WARM_PARALLEL));
        let mut tasks = Vec::new();
        for item in items.into_iter().take(WARM_COUNT) {
            let (lib, permits) = (self.clone(), permits.clone());
            tasks.push(tokio::spawn(async move {
                let _permit = permits.acquire().await;
                let prepared = match lib.cached(&item) {
                    Some(p) => p,
                    None => {
                        let built = tokio::time::timeout(Duration::from_secs(40), lib.prepare(&item)).await;
                        match built {
                            Ok(Ok(p)) => {
                                // Store highlights in nostrdb so opening shows them at once.
                                let _ = lib.session.highlights_for(&p.highlight_target).await;
                                p
                            }
                            _ => return false,
                        }
                    }
                };
                for url in image_urls(&prepared.doc) {
                    lib.image(&url).await;
                }
                true
            }));
        }
        let mut ready = 0;
        for task in tasks {
            if matches!(task.await, Ok(true)) {
                ready += 1;
            }
        }
        boris_nostr::log(|| format!("STAGE warm: {ready} items ready in {:.1}s", t.elapsed().as_secs_f64()));
        ready
    }
}

/// Every image a document shows (blocks, nested quotes and lists).
pub fn image_urls(doc: &Document) -> Vec<String> {
    fn walk(blocks: &[Block], out: &mut Vec<String>) {
        for b in blocks {
            match b {
                Block::Image { src, .. } => out.push(src.clone()),
                Block::Quote(inner) => walk(inner, out),
                Block::List { items, .. } => items.iter().for_each(|i| walk(i, out)),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(&doc.blocks, &mut out);
    out
}

/// A note that links to an article: the note as a quote, then the article.
pub fn note_with_article(note: Document, article: Document) -> Document {
    let shared_by = note.meta.byline.clone().unwrap_or_default();
    let mut blocks = vec![Block::Quote(note.blocks), Block::Rule];
    blocks.extend(article.blocks);
    Document {
        meta: boris_core::Meta { byline: Some(format!("shared by {shared_by}")), ..article.meta },
        blocks,
    }
}

/// "bitcoin.pdf" from ".../bitcoin.pdf?x=1" (a fallback title).
fn pdf_name(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/').rsplit('/').next().unwrap_or(url).to_string()
}

fn url_host(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    Some(rest.split(['/', '?', '#']).next()?.trim_start_matches("www.").to_string())
}

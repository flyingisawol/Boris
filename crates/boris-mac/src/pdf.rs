//! PDFs in the reader: shown as their real pages (PDFKit), highlighted by quote.
//!
//! Highlights are anchored the same way as in articles: the quote is found in
//! the document's text. Here that text is every page's text joined with a
//! newline, and positions in it (UTF-16, like `NSRange`) map to a page and a
//! character on that page — which is what PDFKit selections are made of.

use objc2::rc::Retained;
use objc2::AllocAnyThread;
use objc2_foundation::{NSData, NSRange, NSString};
use objc2_pdf_kit::{PDFDocument, PDFPage, PDFSelection};

use boris_core::anchor::{context_around, find_quote};
use boris_core::document::utf16_len;

/// A loaded PDF and its text.
pub struct Pdf {
    pub doc: Retained<PDFDocument>,
    pub text: PdfText,
}

/// The document's text, page after page, with where each page starts.
pub struct PdfText {
    pub text: String,
    /// UTF-16 offset of each page's first character in `text`.
    starts: Vec<usize>,
    /// UTF-16 length of each page's text.
    lens: Vec<usize>,
}

impl Pdf {
    pub fn from_bytes(bytes: &[u8]) -> Option<Pdf> {
        let doc = unsafe { PDFDocument::initWithData(PDFDocument::alloc(), &NSData::with_bytes(bytes)) }?;
        let text = PdfText::of(&doc);
        Some(Pdf { doc, text })
    }

    pub fn open(path: &std::path::Path) -> Option<Pdf> {
        Pdf::from_bytes(&std::fs::read(path).ok()?)
    }

    /// The title: the PDF's own (if it has a real one), else its first line.
    pub fn title(&self) -> Option<String> {
        let attrs = unsafe { self.doc.documentAttributes() };
        let own = attrs
            .and_then(|a| unsafe { a.objectForKey(objc2_pdf_kit::PDFDocumentTitleAttribute) })
            .and_then(|t| t.downcast::<NSString>().ok())
            .map(|t| t.to_string().trim().to_string())
            .filter(|t| t.chars().filter(|c| c.is_alphanumeric()).count() >= 3 && !looks_like_filename(t));
        own.or_else(|| {
            self.text.text.lines().map(str::trim).find(|l| l.chars().filter(|c| c.is_alphanumeric()).count() >= 3).map(|l| l.chars().take(140).collect())
        })
    }

    fn page(&self, i: usize) -> Option<Retained<PDFPage>> {
        unsafe { self.doc.pageAtIndex(i) }
    }

    /// Where `quote` is in the document (a range in [`PdfText::text`], UTF-16).
    pub fn find(&self, quote: &str, context: Option<&str>) -> Option<NSRange> {
        let r = find_quote(&self.text.text, quote, context)?;
        let start = utf16_len(&self.text.text[..r.start]);
        Some(NSRange::new(start, utf16_len(&self.text.text[r])))
    }

    /// A PDFKit selection covering `range`.
    pub fn selection(&self, range: NSRange) -> Option<Retained<PDFSelection>> {
        if range.length == 0 {
            return None;
        }
        let (p0, c0) = self.text.locate(range.location)?;
        let (p1, c1) = self.text.locate(range.location + range.length - 1)?;
        let (start, end) = (self.page(p0)?, self.page(p1)?);
        // The end character is inclusive.
        unsafe { self.doc.selectionFromPage_atCharacterIndex_toPage_atCharacterIndex(&start, c0, &end, c1) }
    }

    /// Where a selection is in the document's text.
    pub fn range_of(&self, selection: &PDFSelection) -> Option<NSRange> {
        let pages = unsafe { selection.pages() };
        let (first, last) = (pages.firstObject()?, pages.lastObject()?);
        let first_i = unsafe { self.doc.indexForPage(&first) };
        let last_i = unsafe { self.doc.indexForPage(&last) };
        let a = unsafe { selection.rangeAtIndex_onPage(0, &first) };
        let n = unsafe { selection.numberOfTextRangesOnPage(&last) };
        let b = unsafe { selection.rangeAtIndex_onPage(n.saturating_sub(1), &last) };
        let start = self.text.global(first_i, a.location)?;
        let end = self.text.global(last_i, b.location + b.length)?;
        (end > start).then(|| NSRange::new(start, end - start))
    }

    /// The selected text as a highlight: (quote, surrounding sentence).
    pub fn highlight_of(&self, selection: &PDFSelection) -> Option<(String, Option<String>)> {
        let raw = unsafe { selection.string() }?.to_string();
        let quote = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if quote.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
            return None;
        }
        let context = self.range_of(selection).and_then(|r| {
            // The sentence(s) around it, from the text of the page it starts on.
            let (page, _) = self.text.locate(r.location)?;
            let page_start = self.text.starts[page];
            let page_text = self.text.slice(page_start, self.text.lens[page]);
            let rel_start = byte_at(&page_text, r.location - page_start);
            let rel_end = byte_at(&page_text, (r.location + r.length).min(page_start + self.text.lens[page]) - page_start);
            context_around(&page_text, rel_start..rel_end.max(rel_start))
        });
        Some((quote, context))
    }
}

impl PdfText {
    fn of(doc: &PDFDocument) -> PdfText {
        let mut out = PdfText { text: String::new(), starts: vec![], lens: vec![] };
        let mut at = 0;
        for i in 0..unsafe { doc.pageCount() } {
            let s = unsafe { doc.pageAtIndex(i) }.and_then(|p| unsafe { p.string() }).map(|s| s.to_string()).unwrap_or_default();
            let len = utf16_len(&s);
            out.starts.push(at);
            out.lens.push(len);
            out.text.push_str(&s);
            out.text.push('\n');
            at += len + 1;
        }
        out
    }

    /// (page, character on that page) for a document offset.
    fn locate(&self, offset: usize) -> Option<(usize, usize)> {
        let page = self.starts.partition_point(|&s| s <= offset).checked_sub(1)?;
        // The separator after a page counts as that page's last character.
        let local = (offset - self.starts[page]).min(self.lens[page].saturating_sub(1));
        Some((page, local))
    }

    /// The document offset of a character on a page.
    fn global(&self, page: usize, local: usize) -> Option<usize> {
        Some(self.starts.get(page)? + local.min(*self.lens.get(page)?))
    }

    /// `len` UTF-16 units of the text from `start`.
    fn slice(&self, start: usize, len: usize) -> String {
        let (a, b) = (byte_at(&self.text, start), byte_at(&self.text, start + len));
        self.text[a..b].to_string()
    }
}

/// Byte offset of a UTF-16 offset in `s` (clamped to the end).
fn byte_at(s: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units >= utf16 {
            return i;
        }
        units += c.len_utf16();
    }
    s.len()
}

/// "Microsoft Word - draft3.docx", "paper.pdf": not real titles.
fn looks_like_filename(t: &str) -> bool {
    let l = t.to_ascii_lowercase();
    l.starts_with("microsoft word") || [".pdf", ".doc", ".docx", ".tex", ".dvi", ".txt"].iter().any(|e| l.ends_with(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/two-pages.pdf");

    #[test]
    fn reads_pages_and_title() {
        let pdf = Pdf::from_bytes(FIXTURE).expect("pdf");
        assert_eq!(unsafe { pdf.doc.pageCount() }, 2);
        assert!(pdf.text.text.contains("The first page talks about reading."));
        assert!(pdf.text.text.contains("Second page begins here."));
        // cupsfilter sets the file name as the PDF's title: the first line is used instead.
        assert_eq!(pdf.title().as_deref(), Some("Boris test document"));
    }

    #[test]
    fn quote_to_selection_and_back() {
        let pdf = Pdf::from_bytes(FIXTURE).expect("pdf");
        for quote in ["quotes of text that someone found", "A highlight may cross from one page"] {
            let range = pdf.find(quote, None).expect("found");
            let sel = pdf.selection(range).expect("selection");
            let (text, _) = pdf.highlight_of(&sel).expect("highlight");
            assert_eq!(text, quote);
            assert_eq!(pdf.range_of(&sel), Some(range), "round trip for {quote:?}");
        }
    }

    #[test]
    fn highlight_carries_its_sentence() {
        let pdf = Pdf::from_bytes(FIXTURE).expect("pdf");
        let sel = pdf.selection(pdf.find("cross from one page", None).unwrap()).unwrap();
        let (_, context) = pdf.highlight_of(&sel).unwrap();
        assert_eq!(context.as_deref(), Some("A highlight may cross from one page to the next without trouble."));
    }

    #[test]
    fn selection_across_pages() {
        let pdf = Pdf::from_bytes(FIXTURE).expect("pdf");
        let a = pdf.find("worth keeping.", None).unwrap();
        // The last occurrence on page 1 through the start of page 2.
        let all: Vec<usize> = pdf.text.text.match_indices("worth keeping.").map(|(i, _)| utf16_len(&pdf.text.text[..i])).collect();
        let last = *all.last().unwrap();
        let end = pdf.find("Second page", None).unwrap();
        let range = NSRange::new(last, end.location + end.length - last);
        let sel = pdf.selection(range).expect("selection");
        assert_eq!(unsafe { sel.pages() }.count(), 2);
        assert_eq!(pdf.range_of(&sel), Some(range));
        assert!(a.length > 0);
    }

    #[test]
    fn filenames_are_not_titles() {
        assert!(looks_like_filename("Microsoft Word - thesis final.docx"));
        assert!(looks_like_filename("bitcoin.pdf"));
        assert!(!looks_like_filename("Bitcoin: A Peer-to-Peer Electronic Cash System"));
    }
}

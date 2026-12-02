//! Renders a [`Document`] into an `NSAttributedString` for `NSTextView`.
//!
//! The string is the document's canonical layout text with a header
//! (title + meta line) in front. Everything else is attributes applied to
//! ranges, so positions from `boris_core::anchor` map 1:1 (UTF-16) after
//! adding `header_utf16`.

use boris_core::document::{utf16_len, BlockKind, TextLayout};
use boris_core::{Document, Style};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AllocAnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSAttachmentAttributeName, NSBackgroundColorAttributeName, NSColor, NSFont,
    NSFontAttributeName, NSFontManager, NSFontTraitMask, NSFontWeightRegular, NSFontWeightSemibold,
    NSForegroundColorAttributeName, NSImage, NSLinkAttributeName, NSMutableParagraphStyle, NSParagraphStyle,
    NSParagraphStyleAttributeName, NSStrikethroughStyleAttributeName, NSUnderlineColorAttributeName, NSUnderlineStyleAttributeName, NSBaselineOffsetAttributeName, NSTextAlignment,
    NSTextAttachment, NSTextTab,
};
use objc2_foundation::{
    NSArray, NSAttributedStringKey, NSDictionary, NSMutableAttributedString, NSNumber, NSPoint,
    NSRange, NSRect, NSSize, NSString, NSURL,
};

pub const BODY_FONT: &str = "Charter";
/// Maximum width of the reading column, in points.
pub const COLUMN_WIDTH: f64 = 700.0;
/// Size of the inline audio player card (points).
pub const AUDIO_CARD: (f64, f64) = (480.0, 58.0);

pub struct Rendered {
    pub string: Retained<NSMutableAttributedString>,
    /// UTF-16 length of the header; add to layout positions.
    pub header_utf16: usize,
    /// (UTF-16 index in `string`, image URL) for each image placeholder.
    pub images: Vec<(usize, String)>,
    /// (UTF-16 index in `string`, audio URL) for each audio player placeholder.
    pub audios: Vec<(usize, String)>,
    pub layout: TextLayout,
}

pub fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

fn obj<T: objc2::Message>(t: &T) -> &AnyObject {
    // SAFETY: every Objective-C object is an AnyObject.
    unsafe { &*(t as *const T as *const AnyObject) }
}

fn add(s: &NSMutableAttributedString, key: &NSAttributedStringKey, value: &AnyObject, range: NSRange) {
    if range.length == 0 {
        return;
    }
    unsafe { s.addAttribute_value_range(key, value, range) };
}

pub fn body_font(size: f64) -> Retained<NSFont> {
    NSFont::fontWithName_size(&ns(BODY_FONT), size).unwrap_or_else(|| NSFont::systemFontOfSize(size))
}

fn ui_font(size: f64, semibold: bool) -> Retained<NSFont> {
    NSFont::systemFontOfSize_weight(size, unsafe { if semibold { NSFontWeightSemibold } else { NSFontWeightRegular } })
}

fn with_traits(mtm: MainThreadMarker, font: &NSFont, traits: NSFontTraitMask) -> Retained<NSFont> {
    let fm = NSFontManager::sharedFontManager(mtm);
    fm.convertFont_toHaveTrait(font, traits)
}

struct Para {
    line: f64,
    before: f64,
    after: f64,
    first: f64,
    head: f64,
    align: NSTextAlignment,
    tab: Option<f64>,
}

impl Para {
    fn body(size: f64) -> Self {
        Para { line: 1.32, before: 0.0, after: size * 0.62, first: 0.0, head: 0.0, align: NSTextAlignment::Natural, tab: None }
    }

    fn build(&self) -> Retained<NSParagraphStyle> {
        let p = NSMutableParagraphStyle::new();
        p.setLineHeightMultiple(self.line);
        p.setParagraphSpacingBefore(self.before);
        p.setParagraphSpacing(self.after);
        p.setFirstLineHeadIndent(self.first);
        p.setHeadIndent(self.head);
        p.setAlignment(self.align);
        if let Some(loc) = self.tab {
            let tab = unsafe {
                NSTextTab::initWithTextAlignment_location_options(NSTextTab::alloc(), NSTextAlignment::Natural, loc, &NSDictionary::new())
            };
            p.setTabStops(Some(&NSArray::from_retained_slice(&[tab])));
        }
        Retained::into_super(p)
    }
}

fn format_date(ts: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.format("%B %-d, %Y").to_string())
}

pub fn render(mtm: MainThreadMarker, doc: &Document, scale: f64) -> Rendered {
    let size = 17.5 * scale;
    let layout = doc.layout();

    // Header: title + meta line.
    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(site) = doc.meta.site_name.clone().or_else(|| {
        doc.meta.url.as_deref().and_then(|u| url_host(u))
    }) {
        meta_parts.push(site);
    }
    if let Some(by) = &doc.meta.byline {
        if !meta_parts.iter().any(|m| m == by) && !doc.meta.title.ends_with(by.as_str()) {
            meta_parts.push(by.clone());
        }
    }
    if let Some(date) = doc.meta.published_at.and_then(format_date) {
        meta_parts.push(date);
    }
    meta_parts.push(format!("{} min read", layout.reading_minutes()));
    let title = doc.meta.title.trim().to_string();
    let meta = meta_parts.join("  ·  ");
    let header = format!("{title}\n{meta}\n");
    let header_utf16 = utf16_len(&header);

    let full = format!("{header}{}", layout.text);
    let string = NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &ns(&full));
    let total = utf16_len(&full);
    let whole = NSRange::new(0, total);

    // Reader text is the brightest on screen (opaque textColor: white in dark
    // mode, black in light); the side columns use dimmer label colours.
    let label = NSColor::textColor();
    let secondary = NSColor::secondaryLabelColor();
    let body = body_font(size);
    unsafe {
        add(&string, NSFontAttributeName, obj(&*body), whole);
        add(&string, NSForegroundColorAttributeName, obj(&*label), whole);
        add(&string, NSParagraphStyleAttributeName, obj(&*Para::body(size).build()), whole);
    }

    // Header styling.
    let title_len = utf16_len(&title) + 1;
    let title_font = with_traits(mtm, &body_font(size * 1.9), NSFontTraitMask::BoldFontMask);
    let title_para = Para { line: 1.08, after: size * 0.35, ..Para::body(size) }.build();
    let meta_range = NSRange::new(title_len, utf16_len(&meta) + 1);
    let meta_para = Para { line: 1.2, after: size * 1.3, ..Para::body(size) }.build();
    unsafe {
        add(&string, NSFontAttributeName, obj(&*title_font), NSRange::new(0, title_len));
        add(&string, NSParagraphStyleAttributeName, obj(&*title_para), NSRange::new(0, title_len));
        add(&string, NSFontAttributeName, obj(&*ui_font(13.0 * scale, false)), meta_range);
        add(&string, NSForegroundColorAttributeName, obj(&*secondary), meta_range);
        add(&string, NSParagraphStyleAttributeName, obj(&*meta_para), meta_range);
    }

    let range_of = |r: std::ops::Range<usize>, with_newline: bool| -> NSRange {
        let u = layout.utf16_range(r);
        let start = header_utf16 + u.start;
        let mut len = u.end - u.start;
        if with_newline && start + len < total {
            len += 1;
        }
        NSRange::new(start, len)
    };

    let mut images = Vec::new();
    let mut audios = Vec::new();
    let mut rules = Vec::new();
    for block in &layout.blocks {
        let range = range_of(block.range.clone(), true);
        let quote_indent = 26.0 * block.quote as f64;
        let list_indent = 28.0 * block.indent as f64;
        let indent = quote_indent + list_indent;
        let mut para = Para { first: indent, head: indent, ..Para::body(size) };
        let mut font: Option<Retained<NSFont>> = None;
        let mut color: Option<Retained<NSColor>> = if block.quote > 0 { Some(secondary.clone()) } else { None };
        match &block.kind {
            BlockKind::Paragraph => {}
            BlockKind::Heading(level) => {
                let factor = match level {
                    1 => 1.55,
                    2 => 1.35,
                    3 => 1.15,
                    _ => 1.0,
                };
                font = Some(with_traits(mtm, &body_font(size * factor), NSFontTraitMask::BoldFontMask));
                para = Para { line: 1.12, before: size * 0.75, after: size * 0.35, ..para };
            }
            BlockKind::ListItem { .. } => {
                para = Para { first: indent - 22.0, head: indent, tab: Some(indent), after: size * 0.18, ..para };
            }
            BlockKind::Code { .. } => {
                font = Some(NSFont::monospacedSystemFontOfSize_weight(size * 0.74, unsafe { NSFontWeightRegular }));
                para = Para { line: 1.25, first: indent + 16.0, head: indent + 16.0, ..para };
                unsafe {
                    add(&string, NSBackgroundColorAttributeName, obj(&*NSColor::quaternaryLabelColor()), range_of(block.range.clone(), false));
                }
            }
            BlockKind::Image { src, .. } => {
                para = Para { align: NSTextAlignment::Center, line: 1.0, after: size * 0.6, ..para };
                images.push((header_utf16 + layout.utf16_range(block.range.clone()).start, src.clone()));
            }
            BlockKind::Audio { src } => {
                para = Para { line: 1.0, before: size * 0.3, after: size * 0.9, ..para };
                audios.push((header_utf16 + layout.utf16_range(block.range.clone()).start, src.clone()));
            }
            BlockKind::Caption => {
                font = Some(with_traits(mtm, &body_font(size * 0.78), NSFontTraitMask::ItalicFontMask));
                color = Some(secondary.clone());
                para = Para { align: NSTextAlignment::Center, after: size * 1.1, ..para };
            }
            BlockKind::TableRow => {
                font = Some(ui_font(size * 0.78, false));
                para = Para { line: 1.25, after: size * 0.25, tab: Some(indent + 180.0), ..para };
            }
            BlockKind::Rule => {
                color = Some(NSColor::tertiaryLabelColor());
                para = Para { align: NSTextAlignment::Center, before: size * 0.5, after: size * 1.2, ..para };
                rules.push(range_of(block.range.clone(), false));
            }
        }
        unsafe {
            add(&string, NSParagraphStyleAttributeName, obj(&*para.build()), range);
            if let Some(f) = &font {
                add(&string, NSFontAttributeName, obj(&**f), range);
            }
            if let Some(c) = &color {
                add(&string, NSForegroundColorAttributeName, obj(&**c), range);
            }
        }
    }

    // Inline styles on top of block fonts.
    for span in &layout.spans {
        let range = range_of(span.range.clone(), false);
        let base: Retained<NSFont> = unsafe {
            string
                .attribute_atIndex_effectiveRange(NSFontAttributeName, range.location, std::ptr::null_mut())
                .and_then(|f| f.downcast::<NSFont>().ok())
                .unwrap_or_else(|| body.clone())
        };
        let mut traits = NSFontTraitMask::empty();
        if span.style.contains(Style::BOLD) {
            traits |= NSFontTraitMask::BoldFontMask;
        }
        if span.style.contains(Style::ITALIC) {
            traits |= NSFontTraitMask::ItalicFontMask;
        }
        unsafe {
            if span.style.contains(Style::CODE) {
                let mono = NSFont::monospacedSystemFontOfSize_weight(base.pointSize() * 0.86, NSFontWeightRegular);
                add(&string, NSFontAttributeName, obj(&*mono), range);
                add(&string, NSBackgroundColorAttributeName, obj(&*NSColor::quaternaryLabelColor()), range);
            } else if !traits.is_empty() {
                add(&string, NSFontAttributeName, obj(&*with_traits(mtm, &base, traits)), range);
            }
            if span.style.contains(Style::STRIKE) {
                add(&string, NSStrikethroughStyleAttributeName, obj(&*NSNumber::new_i64(1)), range);
            }
            let raised = span.style.contains(Style::SUPERSCRIPT);
            if raised || span.style.contains(Style::SUBSCRIPT) {
                // Smaller and only slightly raised/lowered, staying inside the
                // line's height so lines with footnote markers don't spread apart.
                let size = base.pointSize();
                let small = NSFont::fontWithDescriptor_size(&base.fontDescriptor(), size * 0.56).unwrap_or_else(|| base.clone());
                add(&string, NSFontAttributeName, obj(&*small), range);
                let offset = if raised { size * 0.28 } else { -size * 0.08 };
                add(&string, NSBaselineOffsetAttributeName, obj(&*NSNumber::new_f64(offset)), range);
            }
            match span.link.as_deref() {
                // In-document link targets: invisible markers, no styling.
                Some(href) if href.starts_with(boris_core::document::ANCHOR_PREFIX) => {}
                Some(href) => {
                    if let Some(url) = NSURL::URLWithString(&ns(href)) {
                        add(&string, NSLinkAttributeName, obj(&*url), range);
                        if raised {
                            // Footnote markers: quiet grey, no underline.
                            add(&string, NSForegroundColorAttributeName, obj(&*NSColor::secondaryLabelColor()), range);
                        } else {
                            // Quiet links: body-coloured text with a faint underline
                            // (the reader's link styling adds only a pointer cursor).
                            add(&string, NSUnderlineStyleAttributeName, obj(&*NSNumber::new_i64(1)), range);
                            add(&string, NSUnderlineColorAttributeName, obj(&*NSColor::tertiaryLabelColor()), range);
                        }
                    }
                }
                None => {}
            }
        }
    }

    // Rules: swap the placeholder for a centred ornament (same UTF-16 length).
    for r in rules {
        string.replaceCharactersInRange_withString(NSRange::new(r.location, 1), &ns("\u{2042}"));
    }
    // Images: a 1×1 transparent placeholder until the real image loads.
    for (idx, _) in &images {
        set_attachment(&string, *idx, &NSImage::initWithSize(NSImage::alloc(), NSSize::new(1.0, 1.0)), NSSize::new(1.0, 1.0));
    }

    // Audio: a transparent placeholder reserving the player card's height; the
    // reader lays the card over it, sized to the text column.
    for (idx, _) in &audios {
        let size = NSSize::new(1.0, AUDIO_CARD.1);
        set_attachment(&string, *idx, &NSImage::initWithSize(NSImage::alloc(), size), size);
    }

    Rendered { string, header_utf16, images, audios, layout }
}

/// Puts `image` (displayed at `size`) at the attachment position `idx`.
pub fn set_attachment(string: &NSMutableAttributedString, idx: usize, image: &NSImage, size: NSSize) {
    let attachment = NSTextAttachment::new();
    attachment.setImage(Some(image));
    attachment.setBounds(NSRect::new(NSPoint::new(0.0, 0.0), size));
    unsafe {
        add(string, NSAttachmentAttributeName, obj(&*attachment), NSRange::new(idx, 1));
    }
}

/// Highlight colours, by who made them: you (cyan), people you follow
/// (orange), everyone else (purple — the colour of highlights on Nostr).
///
/// Development: `BORIS_DEV_MINE_COLOR=cyan|teal|#rrggbb` tries other cyans.
pub fn mine_color() -> Retained<NSColor> {
    match std::env::var("BORIS_DEV_MINE_COLOR").ok().as_deref() {
        Some("teal") => NSColor::systemTealColor(),
        Some("cyan") => NSColor::systemCyanColor(),
        Some(hex) if hex.starts_with('#') && hex.len() == 7 => {
            let v = u32::from_str_radix(&hex[1..], 16).unwrap_or(0x00B8D9);
            rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
        }
        // "Sky": a cyan leaning blue.
        _ => rgb(0x3B, 0xB8, 0xF0),
    }
}

pub fn following_color() -> Retained<NSColor> {
    NSColor::systemOrangeColor()
}

pub fn everyone_color() -> Retained<NSColor> {
    NSColor::systemPurpleColor()
}

/// Whose highlight it is, relative to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Mine,
    Following,
    Everyone,
}

impl Level {
    pub fn color(self) -> Retained<NSColor> {
        match self {
            Level::Mine => mine_color(),
            Level::Following => following_color(),
            Level::Everyone => everyone_color(),
        }
    }
}

fn rgb(r: u8, g: u8, b: u8) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0, 1.0)
}

/// Paints a highlight at an absolute UTF-16 range: very soft by default,
/// full strength when `focused` (picked in the highlights column, or just made).
/// `strength` blends from resting (0.0) to full (1.0), for the focus fade.
/// With highlights hidden (`visible == false`) the resting state is no tint.
pub fn apply_highlight(string: &NSMutableAttributedString, range: NSRange, level: Level, strength: f64, visible: bool) {
    let Some(color) = highlight_color(level, strength, visible) else {
        unsafe { string.removeAttribute_range(NSBackgroundColorAttributeName, range) };
        return;
    };
    unsafe {
        string.removeAttribute_range(NSBackgroundColorAttributeName, range);
        add(string, NSBackgroundColorAttributeName, obj(&*color), range);
    }
}

/// A highlight's tint (see [`apply_highlight`]); `None` = not tinted.
pub fn highlight_color(level: Level, strength: f64, visible: bool) -> Option<Retained<NSColor>> {
    let (soft, full) = if level == Level::Mine { (0.14, 0.42) } else { (0.08, 0.32) };
    let soft = if visible { soft } else { 0.0 };
    if !visible && strength <= 0.0 {
        return None;
    }
    let t = strength.clamp(0.0, 1.0);
    Some(level.color().colorWithAlphaComponent(soft + (full - soft) * t))
}

fn url_host(u: &str) -> Option<String> {
    let rest = u.split("://").nth(1)?;
    let host = rest.split(['/', '?', '#']).next()?;
    Some(host.trim_start_matches("www.").to_string())
}

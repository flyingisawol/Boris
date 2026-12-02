//! PDF pages on the reader's paper.
//!
//! PDFKit draws pages white. Each page gets an overlay view whose layer
//! blends with the page beneath it (a compositing filter, so text stays at
//! full Retina resolution):
//! - light: *multiply* by the paper colour — white becomes paper, black text
//!   stays black;
//! - dark: *difference* with white — an exact invert (white page → black,
//!   black text → white; images invert too, as in any dark PDF view) — then a
//!   second "lift" layer right above it *adds* the dark paper colour, so the
//!   page lands exactly on it. (One blend colour can't: 8-bit colours can't
//!   express the value that would.)
//!
//! Blend filters only see what's under them in the same parent, so the lift
//! is a sibling of the overlay in PDFKit's page view, added when PDFKit puts
//! the overlay on screen.
//!
//! The overlay sits above everything PDFKit draws on the page, highlights
//! included, so in dark mode highlight colours go through [`for_page`] first:
//! it picks the colour that comes out of the inversion as the intended one.

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{NSColor, NSColorSpace, NSView, NSWindowOrderingMode};
use objc2_foundation::{NSObject, NSPoint};
use objc2_pdf_kit::{PDFPage, PDFPageOverlayViewProvider, PDFView};

use crate::render::ns;

/// Light paper (matches `paper.rs`'s base, without its grain).
const LIGHT: [f64; 3] = [251.0, 250.0, 246.0];
/// Dark paper.
const DARK: [f64; 3] = [30.0, 30.0, 31.0];

/// sRGB (0–255) to linear light (0–1), and back. Core Image blends in
/// linear light.
fn lin(v: f64) -> f64 {
    let c = (v / 255.0).clamp(0.0, 1.0);
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn srgb(l: f64) -> f64 {
    let l = l.clamp(0.0, 1.0);
    255.0 * if l <= 0.0031308 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 }
}

define_class!(
    /// A layer over a page that lets every click through (selection, links).
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "BorisPageTint"]
    struct PageTint;

    impl PageTint {
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> *mut NSView {
            std::ptr::null_mut()
        }
    }
);

/// One page's tint: the overlay PDFKit holds, and (once on screen) its lift.
struct Page {
    overlay: Retained<NSView>,
    lift: Option<Retained<NSView>>,
}

pub struct Tints {
    dark: Cell<bool>,
    pages: RefCell<Vec<Page>>,
}

define_class!(
    /// Hands PDFKit a tint overlay for each page.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BorisPageTints"]
    #[ivars = Tints]
    pub struct PageTints;

    unsafe impl NSObjectProtocol for PageTints {}

    unsafe impl PDFPageOverlayViewProvider for PageTints {
        #[unsafe(method_id(pdfView:overlayViewForPage:))]
        fn overlay_for_page(&self, _view: &PDFView, _page: &PDFPage) -> Option<Retained<NSView>> {
            let overlay = new_layer_view(self.mtm());
            style_overlay(&overlay, self.ivars().dark.get());
            // Kept, to restyle on a theme switch: PDFKit holds on to the
            // overlays of pages it has shown.
            let mut pages = self.ivars().pages.borrow_mut();
            pages.push(Page { overlay: overlay.clone(), lift: None });
            if pages.len() > 300 {
                for p in pages.drain(..100) {
                    if let Some(l) = p.lift {
                        l.removeFromSuperview();
                    }
                }
            }
            Some(overlay)
        }

        #[unsafe(method(pdfView:willDisplayOverlayView:forPage:))]
        fn will_display(&self, _view: &PDFView, overlay: &NSView, _page: &PDFPage) {
            let Some(parent) = (unsafe { overlay.superview() }) else { return };
            let mut pages = self.ivars().pages.borrow_mut();
            let Some(page) = pages.iter_mut().find(|p| std::ptr::eq(&*p.overlay, overlay)) else { return };
            let lift = page.lift.get_or_insert_with(|| new_layer_view(self.mtm()));
            lift.setFrame(overlay.frame());
            lift.setAutoresizingMask(overlay.autoresizingMask());
            style_lift(lift, self.ivars().dark.get());
            if unsafe { lift.superview() }.is_none_or(|s| !std::ptr::eq(&*s, &*parent)) {
                lift.removeFromSuperview();
                parent.addSubview_positioned_relativeTo(lift, NSWindowOrderingMode::Above, Some(overlay));
            }
        }

        #[unsafe(method(pdfView:willEndDisplayingOverlayView:forPage:))]
        fn will_end_display(&self, _view: &PDFView, overlay: &NSView, _page: &PDFPage) {
            if let Some(page) = self.ivars().pages.borrow().iter().find(|p| std::ptr::eq(&*p.overlay, overlay)) {
                if let Some(l) = &page.lift {
                    l.removeFromSuperview();
                }
            }
        }
    }
);

impl PageTints {
    pub fn new(mtm: MainThreadMarker, dark: bool) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Tints { dark: Cell::new(dark), pages: RefCell::new(Vec::new()) });
        unsafe { msg_send![super(this), init] }
    }

    /// Puts the tints on `view`'s pages, for the current theme; again after
    /// a theme switch (existing overlays are restyled in place).
    pub fn install(this: &Retained<Self>, view: &PDFView, dark: bool) {
        this.ivars().dark.set(dark);
        for p in this.ivars().pages.borrow().iter() {
            style_overlay(&p.overlay, dark);
            if let Some(l) = &p.lift {
                style_lift(l, dark);
            }
        }
        unsafe {
            if view.pageOverlayViewProvider().is_none() {
                view.setPageOverlayViewProvider(Some(objc2::runtime::ProtocolObject::from_ref(&**this)));
            }
            // Shadows would grey the paper around each page.
            view.enablePageShadows(false);
        }
    }
}

fn new_layer_view(mtm: MainThreadMarker) -> Retained<NSView> {
    let view: Retained<PageTint> = unsafe { msg_send![PageTint::alloc(mtm), init] };
    view.setWantsLayer(true);
    Retained::into_super(view)
}

/// Gives `view`'s layer a solid colour blended with what's under it.
fn blend(view: &NSView, rgb: [f64; 3], filter: &str) {
    let Some(layer) = view.layer() else { return };
    let color = objc2_core_graphics::CGColor::new_srgb(rgb[0] / 255.0, rgb[1] / 255.0, rgb[2] / 255.0, 1.0);
    layer.setBackgroundColor(Some(&color));
    if let Some(f) = unsafe { objc2_core_image::CIFilter::filterWithName(&ns(filter)) } {
        unsafe { layer.setCompositingFilter(Some(&f)) };
    }
}

fn style_overlay(view: &NSView, dark: bool) {
    if dark {
        blend(view, [255.0; 3], "CIDifferenceBlendMode");
    } else {
        blend(view, LIGHT, "CIMultiplyBlendMode");
    }
}

fn style_lift(view: &NSView, dark: bool) {
    view.setHidden(!dark);
    if dark {
        blend(view, DARK, "CILinearDodgeBlendMode");
    }
}

/// The colour to give PDFKit so that, once the page is tinted, `color`
/// (with its alpha, over the paper) is what shows. Light mode: unchanged.
pub fn for_page(color: &NSColor, dark: bool) -> Retained<NSColor> {
    if !dark {
        return color.retain();
    }
    let Some(c) = color.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace()) else { return color.retain() };
    let rgb = [c.redComponent(), c.greenComponent(), c.blueComponent()].map(|v| v * 255.0);
    let (h, a) = page_color(rgb, c.alphaComponent());
    NSColor::colorWithSRGBRed_green_blue_alpha(h[0] / 255.0, h[1] / 255.0, h[2] / 255.0, a)
}

/// Dark mode. Wanted on screen: `rgb` at alpha `a` over the dark paper.
/// The screen shows (in linear light) `1 − pixel + dark`, so on the white
/// page the pixel must be `1 + dark − wanted`. Returns the colour and alpha
/// that draw exactly that pixel over white (PDFKit blends in sRGB).
fn page_color(rgb: [f64; 3], a: f64) -> ([f64; 3], f64) {
    let pixel: [f64; 3] = std::array::from_fn(|i| {
        let wanted = DARK[i] * (1.0 - a) + rgb[i] * a;
        srgb(1.0 + lin(DARK[i]) - lin(wanted))
    });
    // Over white: pixel = 255 − a'·(255 − h). The smallest a' that keeps
    // every channel of h within 0..255:
    let alpha = pixel.iter().map(|p| (255.0 - p) / 255.0).fold(0.0, f64::max).clamp(0.0, 1.0);
    if alpha <= f64::EPSILON {
        return ([255.0; 3], 0.0);
    }
    (std::array::from_fn(|i| (255.0 - (255.0 - pixel[i]) / alpha).clamp(0.0, 255.0)), alpha)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the screen shows in dark mode: `h` at `a` over the white page
    /// (sRGB), inverted against white, then the dark paper added (linear).
    fn shown(h: [f64; 3], a: f64) -> [f64; 3] {
        std::array::from_fn(|i| srgb((1.0 - lin(255.0 * (1.0 - a) + h[i] * a)) + lin(DARK[i])))
    }

    #[test]
    fn white_page_becomes_dark_paper_and_black_text_white() {
        let page = shown([0.0; 3], 0.0);
        let text = shown([0.0; 3], 1.0);
        for i in 0..3 {
            assert!((page[i] - DARK[i]).abs() < 0.5, "page {page:?}");
            assert!(text[i] > 254.0, "text {text:?}");
        }
    }

    #[test]
    fn highlight_colours_survive_the_inversion() {
        // Your sky blue, soft and focused; orange; a find match's yellow.
        for (rgb, a) in [([59.0, 184.0, 240.0], 0.14), ([59.0, 184.0, 240.0], 0.42), ([255.0, 149.0, 0.0], 0.32), ([255.0, 204.0, 0.0], 0.75)] {
            let wanted: [f64; 3] = std::array::from_fn(|i| DARK[i] * (1.0 - a) + rgb[i] * a);
            let (h, a2) = page_color(rgb, a);
            let got = shown(h, a2);
            for i in 0..3 {
                // Nothing shows darker than the paper (it's added last).
                let reachable = wanted[i].max(DARK[i]);
                assert!((got[i] - reachable).abs() < 0.5, "{rgb:?}@{a}: wanted {wanted:?}, got {got:?}");
            }
        }
    }
}

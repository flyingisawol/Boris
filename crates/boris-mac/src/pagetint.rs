//! PDF pages on the reader's paper.
//!
//! PDFKit draws pages white. Each page gets an overlay view whose layer blends
//! with the page beneath it:
//! - light: *multiply* by the paper colour — white becomes paper, black text
//!   stays black;
//! - dark: a colour matrix on what's behind the overlay, in linear light
//!   (exact, unlike an 8-bit blend colour) — white becomes the dark paper,
//!   black text white (images invert too, like any dark-mode PDF view).
//!
//! The overlay sits above everything PDFKit draws on the page, highlights
//! included, so in dark mode highlight colours are passed through
//! [`for_page`] first: it picks the colour that comes out of the inversion as
//! the intended one.

use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{NSColor, NSColorSpace, NSView};
use objc2_foundation::{NSObject, NSObjectNSKeyValueCoding, NSPoint};
use objc2_pdf_kit::{PDFPage, PDFPageOverlayViewProvider, PDFView};

use crate::render::ns;

/// Light paper (matches `paper.rs`'s base, without its grain).
const LIGHT: [f64; 3] = [251.0, 250.0, 246.0];
/// Dark paper.
const DARK: [f64; 3] = [30.0, 30.0, 31.0];

/// sRGB (0–255) to linear light (0–1), and back. Core Image blends in
/// linear light, so the tint maths happens there.
fn lin(v: f64) -> f64 {
    let c = (v / 255.0).clamp(0.0, 1.0);
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn srgb(l: f64) -> f64 {
    let l = l.clamp(0.0, 1.0);
    255.0 * if l <= 0.0031308 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 }
}

/// Difference with this (in linear light) turns white into the dark paper.
fn invert() -> [f64; 3] {
    std::array::from_fn(|i| srgb(1.0 - lin(DARK[i])))
}

define_class!(
    /// A page overlay that lets every click through (selection, links).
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
            let view = tint_view(self.mtm(), self.ivars().dark.get());
            // Kept, to restyle on a theme switch: PDFKit holds on to the
            // overlays of pages it has shown.
            let mut views = self.ivars().views.borrow_mut();
            views.push(view.clone());
            // A long PDF: keep the most recent (pages near where you are).
            if views.len() > 300 {
                views.drain(..100);
            }
            Some(view)
        }
    }
);

pub struct Tints {
    dark: Cell<bool>,
    views: RefCell<Vec<Retained<NSView>>>,
}

impl PageTints {
    pub fn new(mtm: MainThreadMarker, dark: bool) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Tints { dark: Cell::new(dark), views: RefCell::new(Vec::new()) });
        unsafe { msg_send![super(this), init] }
    }

    /// Puts the tints on `view`'s pages, for the current theme; again after
    /// a theme switch (existing overlays are restyled in place).
    pub fn install(this: &Retained<Self>, view: &PDFView, dark: bool) {
        this.ivars().dark.set(dark);
        for v in this.ivars().views.borrow().iter() {
            style(v, dark);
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

fn tint_view(mtm: MainThreadMarker, dark: bool) -> Retained<NSView> {
    let view: Retained<PageTint> = unsafe { msg_send![PageTint::alloc(mtm), init] };
    view.setWantsLayer(true);
    let view = objc2::rc::Retained::into_super(view);
    style(&view, dark);
    view
}

fn style(view: &NSView, dark: bool) {
    let Some(layer) = view.layer() else { return };
    view.setLayerUsesCoreImageFilters(true);
    if dark {
        // Invert what's behind the overlay (the page), exactly and in
        // floating point (Core Image works in linear light): white → the dark
        // paper, black → white. Same mapping `page_color` assumes.
        layer.setBackgroundColor(None);
        unsafe { layer.setCompositingFilter(None) };
        if let Some(m) = unsafe { objc2_core_image::CIFilter::filterWithName(&ns("CIColorMatrix")) } {
            let k: [f64; 3] = std::array::from_fn(|i| 1.0 - lin(DARK[i]));
            let v = |x: f64, y: f64, z: f64, w: f64| unsafe { objc2_core_image::CIVector::vectorWithX_Y_Z_W(x, y, z, w) };
            unsafe {
                m.setValue_forKey(Some(&v(-k[0], 0.0, 0.0, 0.0)), &ns("inputRVector"));
                m.setValue_forKey(Some(&v(0.0, -k[1], 0.0, 0.0)), &ns("inputGVector"));
                m.setValue_forKey(Some(&v(0.0, 0.0, -k[2], 0.0)), &ns("inputBVector"));
                m.setValue_forKey(Some(&v(0.0, 0.0, 0.0, 1.0)), &ns("inputAVector"));
                m.setValue_forKey(Some(&v(1.0, 1.0, 1.0, 0.0)), &ns("inputBiasVector"));
            }
            view.setBackgroundFilters(&objc2_foundation::NSArray::from_retained_slice(&[m]));
        }
    } else {
        // Multiply by the paper: white → paper, black text stays black.
        view.setBackgroundFilters(&objc2_foundation::NSArray::new());
        let color = objc2_core_graphics::CGColor::new_srgb(LIGHT[0] / 255.0, LIGHT[1] / 255.0, LIGHT[2] / 255.0, 1.0);
        layer.setBackgroundColor(Some(&color));
        if let Some(f) = unsafe { objc2_core_image::CIFilter::filterWithName(&ns("CIMultiplyBlendMode")) } {
            unsafe { layer.setCompositingFilter(Some(&f)) };
        }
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
/// The overlay shows (in linear light) `invert − pixel`, so on the white
/// page the pixel must be `invert − wanted`. Returns the colour and alpha
/// that draw exactly that pixel over white (PDFKit blends in sRGB).
fn page_color(rgb: [f64; 3], a: f64) -> ([f64; 3], f64) {
    let inv = invert();
    let pixel: [f64; 3] = std::array::from_fn(|i| {
        let wanted = DARK[i] * (1.0 - a) + rgb[i] * a;
        srgb(lin(inv[i]) - lin(wanted))
    });
    // Over white: pixel = 255 - a'·(255 - h). The smallest a' that keeps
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
    /// (sRGB), then the difference with `invert()` in linear light.
    fn shown(h: [f64; 3], a: f64) -> [f64; 3] {
        let inv = invert();
        std::array::from_fn(|i| srgb((lin(inv[i]) - lin(255.0 * (1.0 - a) + h[i] * a)).abs()))
    }

    #[test]
    fn white_page_becomes_dark_paper_and_black_text_light() {
        let page = shown([0.0; 3], 0.0);
        let text = shown([0.0; 3], 1.0);
        for i in 0..3 {
            assert!((page[i] - DARK[i]).abs() < 0.5, "page {page:?}");
            assert!(text[i] > 240.0, "text {text:?}");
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
                assert!((got[i] - wanted[i]).abs() < 0.5, "{rgb:?}@{a}: wanted {wanted:?}, got {got:?}");
            }
        }
    }
}

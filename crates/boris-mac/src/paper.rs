//! A very subtle paper texture for the reader background.
//!
//! A 256×256 tile of fine monochrome grain is generated in code (no asset):
//! light mode is a barely-warm off-white, dark mode the usual dark grey, each
//! with ±3/255 of noise. The tile is drawn at one pixel per Retina pixel
//! (128 pt) so the grain stays fine, and used as a tiled pattern colour.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::AllocAnyThread;
use objc2_app_kit::{NSColor, NSImage};
use objc2_foundation::{NSData, NSSize};

const TILE: usize = 256;
/// Grain amplitude in 8-bit levels (±). Kept tiny: texture should be felt, not seen.
const GRAIN: i32 = 3;

/// Base colours (sRGB 0–255).
const LIGHT_BASE: [u8; 3] = [251, 250, 246];
const DARK_BASE: [u8; 3] = [30, 30, 31];

thread_local! {
    static CACHE: RefCell<[Option<Retained<NSColor>>; 2]> = const { RefCell::new([None, None]) };
}

/// The reader background for the given appearance (cached).
pub fn background(dark: bool) -> Retained<NSColor> {
    CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        let slot = &mut cache[dark as usize];
        if let Some(color) = slot {
            return color.clone();
        }
        let color = make(if dark { DARK_BASE } else { LIGHT_BASE });
        *slot = Some(color.clone());
        color
    })
}

/// The paper's colour without its grain. For PDFs: their pages are tinted
/// flat, so the gaps between pages must be flat too, or a grainy band slides
/// past between pages as you scroll.
pub fn flat(dark: bool) -> Retained<NSColor> {
    let [r, g, b] = (if dark { DARK_BASE } else { LIGHT_BASE }).map(|v| v as f64 / 255.0);
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0)
}

fn make(base: [u8; 3]) -> Retained<NSColor> {
    let bmp = grain_bmp(base);
    let data = NSData::with_bytes(&bmp);
    match NSImage::initWithData(NSImage::alloc(), &data) {
        Some(image) => {
            // 256 px drawn in 128 pt: 1 image pixel per Retina pixel.
            image.setSize(NSSize::new(TILE as f64 / 2.0, TILE as f64 / 2.0));
            NSColor::colorWithPatternImage(&image)
        }
        None => {
            let [r, g, b] = base.map(|v| v as f64 / 255.0);
            NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0)
        }
    }
}

/// An uncompressed 24-bit BMP of the base colour with monochrome grain.
/// Deterministic (fixed seed), so the texture never shifts between launches.
fn grain_bmp(base: [u8; 3]) -> Vec<u8> {
    let row = TILE * 3; // 768: already a multiple of 4, no padding
    let pixels = row * TILE;
    let mut out = Vec::with_capacity(54 + pixels);
    // BITMAPFILEHEADER
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + pixels) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(TILE as i32).to_le_bytes());
    out.extend_from_slice(&(TILE as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(pixels as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    let mut state: u32 = 0x9E37_79B9;
    let mut next = || {
        // xorshift32
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    for _ in 0..TILE * TILE {
        // Triangular distribution in [-GRAIN, GRAIN]: soft, no harsh specks.
        let a = (next() % (GRAIN as u32 + 1)) as i32;
        let b = (next() % (GRAIN as u32 + 1)) as i32;
        let n = a - b;
        let [r, g, bl] = base.map(|v| (v as i32 + n).clamp(0, 255) as u8);
        out.extend_from_slice(&[bl, g, r]); // BMP stores BGR
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmp_has_expected_size_and_stays_near_base() {
        let bmp = grain_bmp(LIGHT_BASE);
        assert_eq!(bmp.len(), 54 + TILE * TILE * 3);
        let pixels = &bmp[54..];
        let max_dev = pixels
            .chunks(3)
            .map(|p| (p[2] as i32 - LIGHT_BASE[0] as i32).abs())
            .max()
            .unwrap();
        assert!(max_dev <= GRAIN, "grain stays within ±{GRAIN}");
        assert!(max_dev > 0, "there is some grain");
    }
}

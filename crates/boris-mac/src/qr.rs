//! QR codes for pairing links, drawn as crisp black-on-white images.

use objc2::rc::Retained;
use objc2::AllocAnyThread;
use objc2_app_kit::NSImage;
use objc2_foundation::{NSData, NSSize};
use qrcode::{Color, EcLevel, QrCode};

/// Image pixels per QR module (pre-scaled, so nothing blurs when drawn).
const SCALE: usize = 8;
/// White border, in modules (the spec asks for 4).
const QUIET: usize = 4;

/// `text` as a QR code image, `points` wide.
pub fn image(text: &str, points: f64) -> Option<Retained<NSImage>> {
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::L).ok()?;
    let bmp = bmp(code.width(), &code.to_colors());
    let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&bmp))?;
    image.setSize(NSSize::new(points, points));
    Some(image)
}

/// A top-down 24-bit BMP of the modules (`width`×`width`, row-major).
fn bmp(width: usize, modules: &[Color]) -> Vec<u8> {
    let side = (width + 2 * QUIET) * SCALE;
    let row = (side * 3).div_ceil(4) * 4;
    let pixels = row * side;
    let mut out = Vec::with_capacity(54 + pixels);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + pixels) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(side as i32).to_le_bytes());
    out.extend_from_slice(&(-(side as i32)).to_le_bytes()); // negative: top-down rows
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixels as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in 0..side {
        let my = (y / SCALE).wrapping_sub(QUIET);
        for x in 0..side {
            let mx = (x / SCALE).wrapping_sub(QUIET);
            let dark = my < width && mx < width && modules[my * width + mx] == Color::Dark;
            let v = if dark { 0 } else { 255 };
            out.extend_from_slice(&[v, v, v]);
        }
        out.resize(out.len() + (row - side * 3), 0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmp_size_matches_header() {
        let code = QrCode::new(b"nostrconnect://abc").unwrap();
        let b = bmp(code.width(), &code.to_colors());
        let declared = u32::from_le_bytes(b[2..6].try_into().unwrap()) as usize;
        assert_eq!(declared, b.len());
        // Top-left pixel is quiet zone (white); first module is a finder corner (black).
        assert_eq!(b[54], 255);
        let side = (code.width() + 2 * QUIET) * SCALE;
        let row = (side * 3).div_ceil(4) * 4;
        let first_module = 54 + QUIET * SCALE * row + QUIET * SCALE * 3;
        assert_eq!(b[first_module], 0);
    }
}

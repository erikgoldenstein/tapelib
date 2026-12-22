//! Clock evidence (PLAN.md 0.2 and §Time model): a page shows an NTP-disciplined clock as a QR
//! code; each device photographs or films it; `measure` compares the decoded QR time with the
//! time the device wrote into the file. QR decoding means no reading errors.

pub mod measure;
pub mod serve;

/// The QR changes every this many milliseconds; a decoded value means the true time was in
/// `[value, value + SLOT_MS)` when the frame was exposed (plus display latency).
pub const SLOT_MS: i64 = 100;
const PREFIX: &str = "TAPELIB-CLOCK:1:";

/// QR payload for a slot start. Upper case, digits and `:` only, so QR alphanumeric mode
/// keeps the code small and robust.
#[must_use]
pub fn payload(unix_ms: i64) -> String {
    format!("{PREFIX}{unix_ms}")
}

#[must_use]
pub fn parse_payload(s: &str) -> Option<i64> {
    tapelib_analysis::marker::MarkerCodec::parse(s).map(|m| m.unix_ms)
}

/// A QR code as a square boolean matrix (true = dark), with its side length in modules.
#[must_use]
pub fn qr_modules(data: &str) -> (Vec<bool>, usize) {
    let code = qrcode::QrCode::with_error_correction_level(data, qrcode::EcLevel::M)
        .expect("short alphanumeric payload always fits");
    let width = code.width();
    let modules = code
        .to_colors()
        .into_iter()
        .map(|c| c == qrcode::Color::Dark)
        .collect();
    (modules, width)
}

/// Decode every tapelib clock QR in a greyscale image.
pub fn decode_gray(width: usize, height: usize, pixels: &[u8]) -> Vec<i64> {
    let mut img =
        rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| pixels[y * width + x]);
    img.detect_grids()
        .into_iter()
        .filter_map(|g| g.decode().ok())
        .filter_map(|(_, content)| parse_payload(&content))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Render a payload as a greyscale bitmap with a quiet zone, `scale` pixels per module.
    pub(crate) fn render_gray(data: &str, scale: usize) -> (usize, Vec<u8>) {
        let (modules, w) = qr_modules(data);
        let side = (w + 8) * scale;
        let mut px = vec![255u8; side * side];
        for y in 0..w {
            for x in 0..w {
                if modules[y * w + x] {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            px[((y + 4) * scale + dy) * side + (x + 4) * scale + dx] = 0;
                        }
                    }
                }
            }
        }
        (side, px)
    }

    #[test]
    fn payload_round_trips_through_a_rendered_qr() {
        let t = 1_796_486_400_100;
        let (side, px) = render_gray(&payload(t), 6);
        assert_eq!(decode_gray(side, side, &px), vec![t]);
    }

    #[test]
    fn foreign_payloads_are_ignored() {
        assert_eq!(parse_payload("https://example.org"), None);
        assert_eq!(parse_payload("TAPELIB-CLOCK:1:x"), None);
    }
}

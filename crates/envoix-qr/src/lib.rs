//! Presentation-only QR rendering.
//!
//! Invitation encoding, parsing, and authentication belong to
//! `envoix-invite`. This crate deliberately treats its input as an opaque
//! string so every carrier passes identical bytes to the Rust core.

use qrcode::QrCode;
use qrcode::types::Color;

/// Square monochrome pixels, one per module including a four-module
/// white quiet zone. Scale by an integer with nearest-neighbor sampling.
pub fn render_qr_luma(data: &str) -> Option<(usize, Vec<u8>)> {
    const QUIET: usize = 4;
    let code = QrCode::new(data.as_bytes()).ok()?;
    let width = code.width();
    let padded = width + QUIET * 2;
    let mut pixels = vec![u8::MAX; padded * padded];
    for (index, color) in code.into_colors().into_iter().enumerate() {
        if color == Color::Dark {
            let row = index / width + QUIET;
            let col = index % width + QUIET;
            pixels[row * padded + col] = 0;
        }
    }
    Some((padded, pixels))
}

/// Render an opaque payload as a terminal QR code.
pub fn render_terminal_qr(data: &str) -> Option<String> {
    let (padded, pixels) = render_qr_luma(data)?;
    let mut output = String::new();
    for row in (0..padded).step_by(2) {
        for col in 0..padded {
            let top = pixels[row * padded + col] == 0;
            let bottom = row + 1 < padded && pixels[(row + 1) * padded + col] == 0;
            output.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        output.push('\n');
    }
    Some(output)
}

#[cfg(test)]
mod tests;

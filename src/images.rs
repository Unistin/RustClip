//! PNG-Bilder (Logo, Vorschaubilder) als RGBA mit 8 Bit pro Kanal laden.

use std::io::Cursor;

pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Das Logo steckt direkt in der .exe.
pub const LOGO_PNG: &[u8] = include_bytes!("../assets/logo.png");

pub fn decode_png(bytes: &[u8]) -> Option<Rgba> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..info.buffer_size()];
    let pixels: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => data.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => data.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => data.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    let expected = info.width as usize * info.height as usize * 4;
    (pixels.len() == expected).then_some(Rgba { width: info.width, height: info.height, pixels })
}

#[cfg(test)]
mod tests {
    #[test]
    fn logo_decodes() {
        let logo = super::decode_png(super::LOGO_PNG).expect("Logo lesbar");
        assert_eq!((logo.width, logo.height), (256, 256));
        assert_eq!(logo.pixels[3], 0, "Ecke ist durchsichtig");
    }
}

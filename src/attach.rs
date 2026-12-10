// Image attachments for a message: from a file (picker / drag-and-drop) or a pasted screenshot.
use base64::Engine;
use std::path::Path;

use crate::agent::Image;

/// Providers reject images above ~5 MB.
const MAX_BYTES: usize = 4_500_000;

pub struct Attachment {
    pub name: String,
    pub image: Image,
}

fn mime_of(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

pub fn is_image(path: &Path) -> bool {
    mime_of(path).is_some()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn from_file(path: &Path) -> Result<Attachment, String> {
    let mime = mime_of(path).ok_or("bukan gambar (png, jpg, gif, webp)")?;
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_BYTES {
        return Err(format!("gambar terlalu besar ({} MB, maks 4,5 MB)", bytes.len() / 1_000_000));
    }
    let name = path.file_name().map_or("gambar".into(), |n| n.to_string_lossy().to_string());
    Ok(Attachment { name, image: Image { mime: mime.into(), data: b64(&bytes) } })
}

/// A pasted screenshot (RGBA, row by row) as a PNG attachment; halved in size until it is small enough.
pub fn from_rgba(mut rgba: Vec<u8>, mut w: usize, mut h: usize, name: &str) -> Result<Attachment, String> {
    loop {
        let png = encode_png(&rgba, w, h)?;
        if png.len() <= MAX_BYTES {
            return Ok(Attachment { name: name.into(), image: Image { mime: "image/png".into(), data: b64(&png) } });
        }
        if w < 64 || h < 64 {
            return Err("gambar terlalu besar".into());
        }
        (rgba, w, h) = halve(&rgba, w, h);
    }
}

fn encode_png(rgba: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    let mut out = vec![];
    let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

/// Half the width and height, averaging 2x2 blocks.
fn halve(rgba: &[u8], w: usize, h: usize) -> (Vec<u8>, usize, usize) {
    let (nw, nh) = (w / 2, h / 2);
    let mut out = Vec::with_capacity(nw * nh * 4);
    for y in 0..nh {
        for x in 0..nw {
            for c in 0..4 {
                let at = |dx: usize, dy: usize| rgba[((2 * y + dy) * w + 2 * x + dx) * 4 + c] as u32;
                out.push(((at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1)) / 4) as u8);
            }
        }
    }
    (out, nw, nh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_roundtrip_and_halving() {
        let (w, h) = (4, 2);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [i as u8 * 10, 0, 0, 255]).collect();
        let a = from_rgba(rgba.clone(), w, h, "shot.png").unwrap();
        assert_eq!(a.image.mime, "image/png");
        let bytes = base64::engine::general_purpose::STANDARD.decode(&a.image.data).unwrap();
        let mut dec = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut buf = vec![0; dec.output_buffer_size().unwrap()];
        let info = dec.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height, &buf[..4]), (4, 2, &rgba[..4]));
        let (half, nw, nh) = halve(&rgba, w, h);
        assert_eq!((nw, nh, half.len()), (2, 1, 8));
        assert_eq!(half[0], (0 + 10 + 40 + 50) / 4);
    }

    #[test]
    fn only_images_are_attached() {
        assert!(is_image(Path::new("a/B.PNG")) && is_image(Path::new("x.jpeg")));
        assert!(!is_image(Path::new("notes.txt")) && !is_image(Path::new("noext")));
        assert!(from_file(Path::new("/nonexistent/x.png")).is_err());
    }
}

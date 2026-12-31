//! Album art from an MPRIS `mpris:artUrl`: a local file (`file://`, what
//! Firefox, Chromium and VLC write), inline data (`data:...;base64,`, what
//! mpv sends), or a download (`https://`, Spotify). PNG through wisp's own
//! decoder, JPEG through `zune-jpeg`, then shrunk once to the size the
//! popup draws, so a 1200 px cover costs its decode once and a small image
//! after that. Runs on a worker thread, only when the popup shows.

use std::os::unix::ffi::OsStringExt;
use std::time::Duration;
use wisp::prelude::Image;

/// The largest art file read or downloaded.
const MAX_BYTES: u64 = 16 << 20;

/// The art at `url`, at most `max` px on its longer side.
pub fn load(url: &str, max: u32) -> Option<Image> {
    let bytes = fetch(url)?;
    let img = decode(&bytes)?;
    Some(shrink(&img, max))
}

fn fetch(url: &str) -> Option<Vec<u8>> {
    if let Some(path) = url.strip_prefix("file://") {
        // `file:///x` or `file://localhost/x`.
        let path = path.strip_prefix("localhost").unwrap_or(path);
        let path = percent_decode(path)?;
        let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(path));
        if std::fs::metadata(&path).ok()?.len() > MAX_BYTES {
            return None;
        }
        return std::fs::read(path).ok();
    }
    if let Some(data) = url.strip_prefix("data:") {
        let (_, b64) = data.split_once(";base64,")?;
        return base64(b64);
    }
    if url.starts_with("https://") {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .https_only(true)
            .build()
            .new_agent();
        let mut r = agent.get(url).call().ok()?;
        return r
            .body_mut()
            .with_config()
            .limit(MAX_BYTES)
            .read_to_vec()
            .ok();
    }
    None
}

fn decode(bytes: &[u8]) -> Option<Image> {
    if bytes.starts_with(b"\x89PNG") {
        return Image::from_png(bytes).ok();
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        use zune_jpeg::zune_core::bytestream::ZCursor;
        use zune_jpeg::zune_core::colorspace::ColorSpace;
        use zune_jpeg::zune_core::options::DecoderOptions;
        let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
        let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
        let rgba = d.decode().ok()?;
        let (w, h) = d.dimensions()?;
        if rgba.len() != w * h * 4 {
            return None;
        }
        return Some(Image::from_rgba(w as u32, h as u32, &rgba));
    }
    None
}

/// Box-filters `img` down so its longer side is at most `max` (never up).
/// Works on premultiplied pixels, so edges do not darken.
pub fn shrink(img: &Image, max: u32) -> Image {
    let (w, h) = (img.width(), img.height());
    let long = w.max(h);
    if long <= max || max == 0 {
        return img.clone();
    }
    let (nw, nh) = (
        (w as u64 * max as u64 / long as u64).max(1) as u32,
        (h as u64 * max as u64 / long as u64).max(1) as u32,
    );
    let src = img.pixels();
    let mut out = Vec::with_capacity((nw * nh) as usize);
    for y in 0..nh {
        let (y0, y1) = (y * h / nh, ((y + 1) * h / nh).max(y * h / nh + 1));
        for x in 0..nw {
            let (x0, x1) = (x * w / nw, ((x + 1) * w / nw).max(x * w / nw + 1));
            let mut acc = [0u64; 4];
            for sy in y0..y1 {
                for &p in &src[(sy * w + x0) as usize..(sy * w + x1) as usize] {
                    for (i, a) in acc.iter_mut().enumerate() {
                        *a += u64::from((p >> (24 - 8 * i)) & 0xFF);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            let c = acc.map(|a| ((a + n / 2) / n) as u32);
            out.push(c[0] << 24 | c[1] << 16 | c[2] << 8 | c[3]);
        }
    }
    Image::from_premul(nw, nh, out)
}

/// `%XX` escapes to bytes; `None` for a malformed escape.
pub fn percent_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

/// Standard base64 (padding and whitespace allowed).
fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return None,
        };
        acc = acc << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_and_base64() {
        assert_eq!(percent_decode("a%20b%2F").unwrap(), b"a b/");
        assert!(percent_decode("bad%2").is_none());
        assert_eq!(base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64("aGVs\nbG8").unwrap(), b"hello");
    }

    #[test]
    fn png_from_a_data_url_and_a_file_shrinks_to_the_popup_size() {
        let px: Vec<u32> = (0..64 * 32).map(|i| 0xFF00_0000 | i as u32).collect();
        let png = Image::from_premul(64, 32, px).to_png();
        let dir = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".cache/caelum-tray2-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("art {}.png", std::process::id()));
        std::fs::write(&file, &png).unwrap();
        let url = format!("file://{}", file.display()).replace(' ', "%20");
        let img = load(&url, 16).unwrap();
        assert_eq!((img.width(), img.height()), (16, 8));
        std::fs::remove_file(&file).unwrap();
        // The same bytes inline.
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::new();
        for c in png.chunks(3) {
            let n = (
                c.len(),
                u32::from(c[0]) << 16
                    | u32::from(*c.get(1).unwrap_or(&0)) << 8
                    | u32::from(*c.get(2).unwrap_or(&0)),
            );
            for i in 0..4 {
                b64.push(if i <= n.0 {
                    T[(n.1 >> (18 - 6 * i) & 63) as usize] as char
                } else {
                    '='
                });
            }
        }
        let img = load(&format!("data:image/png;base64,{b64}"), 100).unwrap();
        assert_eq!((img.width(), img.height()), (64, 32), "never scaled up");
    }

    #[test]
    fn shrinking_averages_premultiplied_pixels() {
        let img = Image::from_premul(2, 2, vec![0xFF00_00FF, 0xFF00_00FF, 0, 0]);
        let s = shrink(&img, 1);
        assert_eq!(s.pixels(), [0x8000_0080]);
    }
}

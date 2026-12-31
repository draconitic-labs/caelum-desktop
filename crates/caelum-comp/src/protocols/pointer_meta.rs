//! The pointer as screen-cast metadata (`CursorMode::Metadata`, KWin's
//! `ScreenCastStream::addCursorMetadata`).
//!
//! The cast's frames come from the cursorless mirror. Each frame carries
//! the pointer's position and hotspot in the cast's pixels, or "no
//! pointer" when it is hidden or off the source. The image goes only after
//! it changed, as premultiplied BGRA at the size it is drawn on screen.
//! It is read from CPU memory: the XCursor pixels of a named shape, or a
//! client cursor's shm buffer. No GPU work. A DMA-BUF cursor surface sends
//! its position only.

use smithay::backend::renderer::utils::{CommitCounter, RendererSurfaceStateUserData};
use smithay::input::pointer::{CursorImageStatus, CursorImageSurfaceData};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::utils::{Logical, Point, Rectangle, Size};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shm::with_buffer_contents;

use super::capture::{Rect, SourceKey};
use crate::state::State;

/// Which image the pointer shows: changes exactly when the picture does.
#[derive(Clone, Debug, PartialEq)]
pub enum ImageKey {
    /// A named shape, by its pixels' address (kept alive by the cache).
    Named(usize),
    /// A client cursor surface at a commit, drawn at a scale (`f64` bits).
    Surface(ObjectId, CommitCounter, u64),
    /// The arrow `shakecursor` magnifies (`wm::shake`): the large image's
    /// pixels, drawn at a scale (`f64` bits).
    Shaken(usize, u64),
}

/// The pointer in a cast's pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct PointerAt {
    pub x: i32,
    pub y: i32,
    pub hotspot: (i32, i32),
    pub image: ImageKey,
}

/// A pointer shape: its image key, hotspot and size in physical pixels.
type Shape = (ImageKey, (i32, i32), Size<i32, smithay::utils::Physical>);

/// The size the magnified arrow `big` is drawn at with scale `s`.
fn shaken_size(big: &crate::cursor::CursorImage, s: f64) -> (u32, u32) {
    (
        (big.size.0 as f64 * s).round().max(1.0) as u32,
        (big.size.1 as f64 * s).round().max(1.0) as u32,
    )
}

/// A pointer image: premultiplied BGRA, rows packed.
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: std::rc::Rc<[u8]>,
}

impl State {
    /// The pointer over `key`'s cast rectangle `crop` (mirror pixels), or
    /// `None` when it is hidden or draws nothing inside the rectangle.
    pub fn pointer_in_cast(&mut self, key: &SourceKey, crop: Rect) -> Option<PointerAt> {
        let (_, scale) = self.source_geometry(key)?;
        let origin: Point<f64, Logical> = match key {
            SourceKey::Output(o) => self.space.output_geometry(o)?.loc.to_f64(),
            SourceKey::Window(id) => {
                let w = self.capture_window(*id)?;
                self.space.element_geometry(&w)?.loc.to_f64()
            }
        };
        let (image, hotspot, size) = self.pointer_shape(scale)?;
        let pos = (self.pointer.current_location() - origin)
            .to_physical(scale)
            .to_i32_round::<i32>()
            - crop.loc;
        let drawn = Rectangle::new(
            (pos.x - hotspot.0, pos.y - hotspot.1).into(),
            (size.w, size.h).into(),
        );
        drawn
            .overlaps(Rectangle::from_size(crop.size))
            .then_some(PointerAt {
                x: pos.x,
                y: pos.y,
                hotspot,
                image,
            })
    }

    /// The pointer's image key, hotspot and size in physical pixels at
    /// `scale`, as `render.rs` draws it.
    fn pointer_shape(&mut self, scale: f64) -> Option<Shape> {
        // Shaken, the arrow magnified in place of any shape, drawn 1:1 in
        // physical pixels as named shapes are; the frames leave it out
        // with the rest of the pointer.
        if let Some((big, s)) = self.shake_picture() {
            let key = ImageKey::Shaken(big.pixels.as_ptr() as usize, s.to_bits());
            let (w, h) = shaken_size(&big, s);
            let hotspot = (
                (big.hotspot.x as f64 * s).round() as i32,
                (big.hotspot.y as f64 * s).round() as i32,
            );
            return Some((key, hotspot, (w as i32, h as i32).into()));
        }
        match self.cursor.status.clone() {
            CursorImageStatus::Hidden => None,
            CursorImageStatus::Named(icon) => {
                // Named shapes are drawn 1:1 in physical pixels.
                let img = self.cursor.named(icon)?;
                let key = ImageKey::Named(img.pixels.as_ptr() as usize);
                let size = (img.size.0 as i32, img.size.1 as i32).into();
                Some((key, (img.hotspot.x, img.hotspot.y), size))
            }
            CursorImageStatus::Surface(surface) => with_states(&surface, |s| {
                let hotspot = s
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .and_then(|d| d.lock().ok().map(|d| d.hotspot))
                    .unwrap_or_default();
                let r = s
                    .data_map
                    .get::<RendererSurfaceStateUserData>()?
                    .lock()
                    .ok()?;
                let logical = r.surface_size().or_else(|| r.buffer_size())?;
                let size = logical.to_f64().to_physical(scale).to_i32_round();
                let h = hotspot.to_f64().to_physical(scale).to_i32_round::<i32>();
                let key = ImageKey::Surface(surface.id(), r.current_commit(), scale.to_bits());
                Some((key, (h.x, h.y), size))
            }),
        }
    }

    /// The pointer's picture at `scale`, if it can be read on the CPU.
    pub fn pointer_bitmap(&mut self, scale: f64) -> Option<Bitmap> {
        if let Some((big, s)) = self.shake_picture() {
            // At the size it is drawn, as far as the metadata holds
            // (KWin's bitmap is cut to its size too).
            let to = shaken_size(&big, s);
            let max = caelum_screencast::format::CURSOR_MAX;
            let keep = (to.0.min(max), to.1.min(max));
            let pixels = crate::wm::shake::resample(&big.pixels, big.size, to, keep);
            return Some(Bitmap {
                width: keep.0,
                height: keep.1,
                pixels: pixels.into(),
            });
        }
        let (_, _, size) = self.pointer_shape(scale)?;
        match self.cursor.status.clone() {
            CursorImageStatus::Hidden => None,
            CursorImageStatus::Named(icon) => {
                let img = self.cursor.named(icon)?;
                Some(Bitmap {
                    width: img.size.0,
                    height: img.size.1,
                    pixels: img.pixels.clone(),
                })
            }
            CursorImageStatus::Surface(surface) => with_states(&surface, |s| {
                let r = s
                    .data_map
                    .get::<RendererSurfaceStateUserData>()?
                    .lock()
                    .ok()?;
                let buffer = r.buffer()?;
                with_buffer_contents(buffer, |ptr, len, data| {
                    // SAFETY: Smithay maps the pool for `len` bytes for the
                    // duration of this closure.
                    let pool = unsafe { std::slice::from_raw_parts(ptr, len) };
                    shm_bitmap(pool, data, size)
                })
                .ok()
                .flatten()
            }),
        }
    }
}

/// An shm cursor buffer as a premultiplied BGRA bitmap of `size`, scaled
/// by nearest neighbour when the buffer scale differs from the output's.
fn shm_bitmap(
    pool: &[u8],
    data: smithay::wayland::shm::BufferData,
    size: Size<i32, smithay::utils::Physical>,
) -> Option<Bitmap> {
    let opaque = match data.format {
        wl_shm::Format::Argb8888 => false,
        wl_shm::Format::Xrgb8888 => true,
        _ => return None,
    };
    let (bw, bh) = (data.width.max(0) as usize, data.height.max(0) as usize);
    let (w, h) = (size.w.max(0) as usize, size.h.max(0) as usize);
    if bw == 0 || bh == 0 || w == 0 || h == 0 {
        return None;
    }
    let (off, stride) = (data.offset.max(0) as usize, data.stride.max(0) as usize);
    if off + stride * (bh - 1) + bw * 4 > pool.len() {
        return None;
    }
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let sy = y * bh / h;
        for x in 0..w {
            let sx = x * bw / w;
            let s = off + sy * stride + sx * 4;
            let d = (y * w + x) * 4;
            out[d..d + 4].copy_from_slice(&pool[s..s + 4]);
            if opaque {
                out[d + 3] = 0xff;
            }
        }
    }
    Some(Bitmap {
        width: w as u32,
        height: h as u32,
        pixels: out.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(w: i32, h: i32, format: wl_shm::Format) -> smithay::wayland::shm::BufferData {
        smithay::wayland::shm::BufferData {
            offset: 0,
            width: w,
            height: h,
            stride: w * 4,
            format,
        }
    }

    #[test]
    fn bitmap_scales_by_nearest_and_fills_alpha() {
        // 2×1 buffer: blue, red (BGRA), alpha 0 (xrgb).
        let pool = [255, 0, 0, 0, 0, 0, 255, 0];
        let b = shm_bitmap(&pool, data(2, 1, wl_shm::Format::Xrgb8888), (4, 2).into()).unwrap();
        assert_eq!((b.width, b.height), (4, 2));
        let px: Vec<&[u8]> = b.pixels.chunks(4).collect();
        assert_eq!(px[0], [255, 0, 0, 255]);
        assert_eq!(px[1], [255, 0, 0, 255]);
        assert_eq!(px[2], [0, 0, 255, 255]);
        assert_eq!(px[7], [0, 0, 255, 255]);
    }

    #[test]
    fn bitmap_refuses_short_pools_and_other_formats() {
        let pool = [0u8; 12];
        assert!(shm_bitmap(&pool, data(2, 2, wl_shm::Format::Argb8888), (2, 2).into()).is_none());
        assert!(shm_bitmap(&pool, data(1, 1, wl_shm::Format::Rgb565), (1, 1).into()).is_none());
        let ok = shm_bitmap(&pool, data(1, 1, wl_shm::Format::Argb8888), (1, 1).into());
        assert_eq!(ok.map(|b| b.pixels.len()), Some(4));
    }
}

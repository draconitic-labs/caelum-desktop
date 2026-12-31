//! The pointer's image: a named cursor from the configured XCursor theme,
//! a client's cursor surface, or nothing.
//!
//! Named cursors are loaded on first use at the configured size and kept,
//! so a cursor shape costs one file read and one upload per frame image per
//! session. A thread reads the file: on a busy disk that took 19 ms, and
//! the frame does not wait for it but shows the shape before once more.
//! Animated cursors (the busy and progress shapes) cycle through their
//! frames as KWin's `ShapeCursorSource` does: every image of the nearest
//! nominal size, each shown for its own delay, from the first one whenever
//! the shape changes. While one shows, a one-shot timer queues a frame when
//! the next image is due.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
use smithay::input::pointer::{CursorIcon, CursorImageStatus};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Physical, Point, Transform};
use xcursor::CursorTheme;
use xcursor::parser::{Image, parse_xcursor};

use crate::state::State;

/// One image of a cursor shape.
#[derive(Clone)]
pub struct CursorImage {
    pub buffer: MemoryRenderBuffer,
    pub hotspot: Point<i32, Physical>,
    /// The same pixels on the CPU (premultiplied BGRA, rows packed), for
    /// screen casts that send the pointer as metadata.
    pub pixels: std::rc::Rc<[u8]>,
    pub size: (u32, u32),
}

/// A loaded cursor shape: its images at one size, each with its delay (ms).
#[derive(Clone)]
struct Shape {
    frames: Vec<(CursorImage, u32)>,
}

impl Shape {
    fn new(images: &[Image]) -> Shape {
        let frame = |img: &Image| {
            // XCursor pixels are premultiplied ARGB32 in native
            // (little-endian) order.
            let buffer = MemoryRenderBuffer::from_slice(
                &img.pixels_rgba,
                Fourcc::Argb8888,
                (img.width as i32, img.height as i32),
                1,
                Transform::Normal,
                None,
            );
            let image = CursorImage {
                buffer,
                hotspot: (img.xhot as i32, img.yhot as i32).into(),
                pixels: img.pixels_rgba.as_slice().into(),
                size: (img.width, img.height),
            };
            (image, img.delay)
        };
        Shape {
            frames: images.iter().map(frame).collect(),
        }
    }

    /// The image shown `elapsed` after the shape appeared, and how long it
    /// still shows (`None` for a still shape).
    fn at(&self, elapsed: Duration) -> (&CursorImage, Option<Duration>) {
        let total: u64 = self.frames.iter().map(|(_, d)| *d as u64).sum();
        if self.frames.len() < 2 || total == 0 {
            return (&self.frames[0].0, None);
        }
        let mut t = elapsed.as_millis() as u64 % total;
        for (img, delay) in &self.frames {
            let d = *delay as u64;
            if t < d {
                return (img, Some(Duration::from_millis(d - t)));
            }
            t -= d;
        }
        (&self.frames[0].0, Some(Duration::from_millis(1)))
    }
}

/// Images a thread reads; empty until it has.
type Reading = Arc<OnceLock<Option<Vec<Image>>>>;

pub struct Cursor {
    pub status: CursorImageStatus,
    /// The output under the pointer, kept by `pointer_motion_to`: cursor
    /// changes arrive inside Smithay's pointer callbacks, where asking the
    /// pointer for its location would deadlock on its lock.
    pub output: Option<smithay::output::Output>,
    theme: CursorTheme,
    size: u32,
    cache: HashMap<CursorIcon, Option<Shape>>,
    /// The shapes that threads read now.
    reading: Vec<(CursorIcon, Reading)>,
    /// The named shape last drawn and when it first was.
    shown: Option<(CursorIcon, Instant)>,
    /// How long the image last drawn still shows, if it is animated.
    next_frame: Option<Duration>,
    /// A timer for the next image is armed.
    timer: bool,
}

impl Cursor {
    pub fn new(theme: &str, size: u32) -> Cursor {
        Cursor {
            status: CursorImageStatus::default_named(),
            output: None,
            theme: CursorTheme::load(theme),
            size: size.max(1),
            cache: HashMap::new(),
            reading: Vec::new(),
            shown: None,
            next_frame: None,
            timer: false,
        }
    }

    /// Switches theme or size (config reload); drops the loaded shapes.
    pub fn set_theme(&mut self, theme: &str, size: u32) {
        self.theme = CursorTheme::load(theme);
        self.size = size.max(1);
        self.cache.clear();
        self.reading.clear();
        self.shown = None;
    }

    pub fn is_cursor_surface(&self, surface: &WlSurface) -> bool {
        matches!(&self.status, CursorImageStatus::Surface(s) if s == surface)
    }

    /// The image to draw now for a named shape, falling back to `default`.
    pub fn named(&mut self, icon: CursorIcon) -> Option<CursorImage> {
        let (icon, shape) = self.shape(icon)?;
        let now = Instant::now();
        let start = match self.shown {
            Some((i, t)) if i == icon => t,
            _ => {
                self.shown = Some((icon, now));
                now
            }
        };
        let (img, left) = shape.at(now.saturating_duration_since(start));
        self.next_frame = left;
        Some(img.clone())
    }

    /// Whether a thread has read `icon`; starts one the first time. A frame
    /// follows when it has.
    fn is_read(&mut self, icon: CursorIcon) -> bool {
        if let Some((_, r)) = self.reading.iter().find(|(i, _)| *i == icon) {
            return r.get().is_some();
        }
        let done = Reading::default();
        let (theme, size, images) = (self.theme.clone(), self.size, done.clone());
        let read = move || {
            let _ = images.set(read_images(&theme, icon, size));
            crate::wm::icons::drawn();
        };
        let thread = std::thread::Builder::new().name("cursor".into());
        if thread.spawn(read).is_err() {
            return true;
        }
        self.reading.push((icon, done));
        false
    }

    /// The loaded shape for `icon`, or for `default` if it has none; the
    /// one shown before while a thread still reads it.
    fn shape(&mut self, icon: CursorIcon) -> Option<(CursorIcon, Shape)> {
        if !self.cache.contains_key(&icon) {
            let shown = self.shown.map(|(i, _)| i);
            let before = shown.and_then(|i| Some((i, self.cache.get(&i)?.clone()?)));
            if before.is_some() && !self.is_read(icon) {
                return before;
            }
            let read = self.reading.iter().position(|(i, _)| *i == icon);
            let images = match read.map(|i| self.reading.swap_remove(i).1) {
                Some(r) => r.get().cloned().flatten(),
                None => read_images(&self.theme, icon, self.size),
            };
            self.cache.insert(icon, images.map(|i| Shape::new(&i)));
        }
        match self.cache.get(&icon).cloned().flatten() {
            Some(s) => Some((icon, s)),
            None if icon != CursorIcon::Default => self.shape(CursorIcon::Default),
            None => None,
        }
    }
}

/// The images of `icon` nearest to `size`, one at least.
fn read_images(theme: &CursorTheme, icon: CursorIcon, size: u32) -> Option<Vec<Image>> {
    std::iter::once(icon.name())
        .chain(icon.alt_names().iter().copied())
        .find_map(|name| {
            let data = std::fs::read(theme.load_icon(name)?).ok()?;
            let images = parse_xcursor(&data)?;
            let images: Vec<Image> = nearest(&images, size).cloned().collect();
            (!images.is_empty()).then_some(images)
        })
}

/// Every image (animation frame) whose nominal size is closest to `size`,
/// in file order (KWin's `XCursorTheme` sprites for one size).
fn nearest(images: &[Image], size: u32) -> impl Iterator<Item = &Image> {
    let best = images
        .iter()
        .map(|i| i.size)
        .min_by_key(|s| s.abs_diff(size));
    images.iter().filter(move |i| Some(i.size) == best)
}

impl State {
    /// After a frame: if it drew an animated cursor, queue a frame for
    /// when its next image is due (KWin's single-shot sprite timer).
    pub fn cursor_schedule(&mut self) {
        let Some(wait) = self.cursor.next_frame.take() else {
            return;
        };
        if self.cursor.timer {
            return;
        }
        let token = self
            .loop_handle
            .insert_source(Timer::from_duration(wait), |_, _, state| {
                state.cursor.timer = false;
                state.queue_redraw_pointer_output();
                TimeoutAction::Drop
            });
        match token {
            Ok(_) => self.cursor.timer = true,
            Err(e) => tracing::warn!("cursor animation timer: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(delays: &[u32]) -> Shape {
        let img = CursorImage {
            buffer: MemoryRenderBuffer::new(Fourcc::Argb8888, (1, 1), 1, Transform::Normal, None),
            hotspot: (0, 0).into(),
            pixels: std::rc::Rc::from(vec![0u8; 4]),
            size: (1, 1),
        };
        Shape {
            frames: delays.iter().map(|d| (img.clone(), *d)).collect(),
        }
    }

    #[test]
    fn the_shape_before_shows_until_a_thread_has_read_the_next() {
        let mut c = Cursor::new("breeze_cursors", 24);
        if c.shape(CursorIcon::Default).is_none() {
            eprintln!("skipped: no Breeze cursors");
            return;
        }
        c.named(CursorIcon::Default);
        let first = c.shape(CursorIcon::Text).unwrap().0;
        assert_eq!(first, CursorIcon::Default);
        let end = Instant::now() + Duration::from_secs(10);
        while c.shape(CursorIcon::Text).unwrap().0 != CursorIcon::Text {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(c.reading.is_empty());
    }

    #[test]
    fn frames_follow_their_delays_and_wrap() {
        let s = shape(&[30, 50, 20]);
        let ms = Duration::from_millis;
        assert_eq!(s.at(ms(0)).1, Some(ms(30)));
        assert_eq!(s.at(ms(29)).1, Some(ms(1)));
        assert_eq!(s.at(ms(30)).1, Some(ms(50)));
        assert_eq!(s.at(ms(95)).1, Some(ms(5)));
        assert_eq!(s.at(ms(100)).1, Some(ms(30)));
        // A still shape (one image, or no delays) never asks for a frame.
        assert_eq!(shape(&[0]).at(ms(5)).1, None);
        assert_eq!(shape(&[0, 0]).at(ms(5)).1, None);
    }
}

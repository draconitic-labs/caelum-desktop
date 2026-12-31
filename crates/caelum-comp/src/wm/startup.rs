//! KWin's `startupfeedback` effect: while an application starts, its icon
//! bounces beside the cursor.
//!
//! A start is announced by an xdg-activation token that names an
//! application (KWin's `XdgActivationV1Integration::requestToken`), or by
//! the shell's [`caelum_ipc::Request::StartupFeedback`] when it launches
//! one. The application needs a desktop file, which can turn it off
//! (`StartupNotify`, default on); one already active shows none. It
//! ends when a window of the application becomes active, when any client
//! asks to activate a window, or after five seconds (klaunchrc's default).
//!
//! Desktop files are read on a thread ([`State::ask`]): a disk that is busy
//! took seconds to open one, and the whole desktop stood still for it.

use std::time::Duration;

use caelum_config::StartupFeedbackStyle;
use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement;
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Logical, Point, Rectangle, Scale};

use super::fx::Clock;
use crate::render::{CaelumElement, Scene};
use crate::state::State;

/// `BOUNCE_DURATION` (and `BLINKING_DURATION`, 5 frames of 100 ms).
const BOUNCE_MS: u32 = 500;
/// `BLINKING_COLORS[FRAME_TO_BLINKING_COLOR[frame]]`: black, Qt's dark
/// and light grey, white, light grey.
const BLINK: [Color32F; 5] = [
    Color32F::new(0.0, 0.0, 0.0, 1.0),
    Color32F::new(128.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0, 1.0),
    Color32F::new(192.0 / 255.0, 192.0 / 255.0, 192.0 / 255.0, 1.0),
    Color32F::new(1.0, 1.0, 1.0, 1.0),
    Color32F::new(192.0 / 255.0, 192.0 / 255.0, 192.0 / 255.0, 1.0),
];

/// The starts being shown (`m_startups`), the current one first.
#[derive(Default)]
pub struct Startups {
    list: Vec<(u64, String)>,
    next: u64,
    /// How often every start was ended at once.
    ended: u64,
    progress: u32,
    clock: Clock,
}

impl Startups {
    pub fn active(&self) -> bool {
        !self.list.is_empty()
    }

    /// The effect unloaded: no start shows (their timers find none).
    pub fn clear(&mut self) {
        self.list.clear();
        self.restart();
    }

    /// The application whose icon shows.
    pub fn current(&self) -> Option<&str> {
        self.list.first().map(|(_, a)| a.as_str())
    }

    pub fn tick(&mut self, at: Duration, cap: u32) {
        let ms = self.clock.tick(at, cap);
        if self.active() {
            self.progress = (self.progress + ms) % BOUNCE_MS;
        }
    }

    fn remove(&mut self, id: u64) {
        let was = self.list.first().map(|(i, _)| *i);
        self.list.retain(|(i, _)| *i != id);
        if self.list.first().map(|(i, _)| *i) != was {
            self.restart();
        }
    }

    /// `start`/`stop`: a new current start bounces from the beginning.
    fn restart(&mut self) {
        self.progress = 0;
        self.clock = Clock::default();
    }
}

/// `feedbackOffset`'s distance from the hotspot for a cursor size.
fn offset_for(cursor_size: u32) -> f64 {
    let base = match cursor_size {
        0..=16 => 8,
        17..=32 => 16,
        33..=48 => 24,
        _ => 32,
    };
    (base + 7) as f64
}

/// The icon's size: `cursorSize / 1.5` (16 for the usual 24).
pub fn icon_size(cursor_size: u32) -> i32 {
    ((cursor_size as f64 / 1.5) as i32).max(1)
}

/// `feedbackOffset`: where the icon goes from the hotspot, kept a quarter
/// offset inside the output, plus the bounce.
pub fn feedback_offset(
    cursor: Point<f64, Logical>,
    cursor_size: u32,
    output: Rectangle<f64, Logical>,
    progress: u32,
) -> Point<f64, Logical> {
    let size = 16.0 * icon_size(cursor_size) as f64 / 16.0;
    let mut at = place(cursor, cursor_size, output, size);
    let p = progress as f64 / BOUNCE_MS as f64;
    // `int yBounceOffset = sin(…) * 24 + 8`: truncated.
    at.y += ((p + 1.0) * std::f64::consts::PI)
        .sin()
        .mul_add(24.0, 8.0)
        .trunc();
    at
}

/// `feedbackOffset` without the bounce, for an icon of `size`.
fn place(
    cursor: Point<f64, Logical>,
    cursor_size: u32,
    output: Rectangle<f64, Logical>,
    size: f64,
) -> Point<f64, Logical> {
    let offset = offset_for(cursor_size);
    let mut at = Point::<f64, Logical>::from((offset, offset));
    let (l, t) = (cursor.x + offset, cursor.y + offset);
    let (r, b) = (l + size, t + size);
    let margin = offset / 4.0;
    let (ol, ot) = (output.loc.x, output.loc.y);
    let (or, ob) = (ol + output.size.w, ot + output.size.h);
    if r > or - margin {
        at.x += or - margin - r;
    } else if l < ol + margin {
        at.x += ol + margin - l;
    }
    if b > ob - margin {
        at.y += ob - margin - b;
    } else if t < ot + margin {
        at.y += ot + margin - t;
    }
    at
}

/// The squeeze: the icon's scale and the shift before it (`prePaintScreen`:
/// `scale(w/64, h/64)` then `translate(−w/16, −h/16)`).
pub fn squeeze(progress: u32) -> ((f64, f64), (f64, f64)) {
    let p = progress as f64 / BOUNCE_MS as f64;
    let q = ((p - 0.25) * std::f64::consts::PI).cos().powi(2) * 24.0 - 12.0;
    // QSize(64 + q, 64 − q): rounded to whole pixels.
    let (w, h) = ((64.0 + q).round(), (64.0 - q).round());
    ((w / 64.0, h / 64.0), (-w / 16.0, -h / 16.0))
}

/// The icon by the cursor on the output at `out_geo`: bouncing, still
/// (passive), or still at 16 px over a square that blinks (klaunchrc's
/// styles, `effects.startupfeedback`).
pub fn push_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let s = &scene.wm.fx.startups;
    let Some(app) = s.current() else {
        return;
    };
    let cursor_size = scene.config.theme.cursor_size;
    let size = icon_size(cursor_size);
    let tscale = scale.x.ceil().max(1.0) as i32;
    let buf = {
        let mut cache = scene.wm.deco.borrow_mut();
        // The desktop file's icon, else `system-run` (`xdgactivationv1.cpp`).
        match cache.icon_or(
            app,
            "system-run",
            &scene.config.theme.icon_theme,
            size,
            tscale,
        ) {
            Some(b) => b.clone(),
            None => return,
        }
    };
    let style = scene.config.effects.startupfeedback.style;
    let ratio = match style {
        StartupFeedbackStyle::Blinking => 1.0,
        _ => size as f64 / 16.0,
    };
    let pos = match style {
        StartupFeedbackStyle::Bouncing => {
            feedback_offset(scene.pointer, cursor_size, out_geo.to_f64(), s.progress)
        }
        _ => place(scene.pointer, cursor_size, out_geo.to_f64(), 16.0 * ratio),
    };
    let item = scene.pointer + pos - out_geo.loc.to_f64();
    let ((sx, sy), (dx, dy)) = match style {
        StartupFeedbackStyle::Bouncing => squeeze(s.progress),
        _ => ((1.0, 1.0), (0.0, 0.0)),
    };
    let origin = item.to_physical(scale);
    let loc = (item + Point::from((dx, dy))).to_physical(scale);
    let Ok(e) = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        loc,
        &buf,
        None,
        None,
        Some(((16.0 * ratio).round() as i32, (16.0 * ratio).round() as i32).into()),
        Kind::Unspecified,
    ) else {
        return;
    };
    super::fx::push_scaled(
        out,
        CaelumElement::from(e),
        origin.to_i32_round(),
        Scale::from((sx, sy)),
    );
    if style == StartupFeedbackStyle::Blinking {
        // `m_blinkItem`: the icon's full size, behind it.
        let frame = ((s.progress as f64 / 100.0).round() as usize) % BLINK.len();
        let square = SolidColorBuffer::new((size, size), BLINK[frame]);
        out.push(CaelumElement::from(SolidColorRenderElement::from_buffer(
            &square,
            origin.to_i32_round(),
            scale,
            1.0,
            Kind::Unspecified,
        )));
    }
}

/// `KConfigGroup::readEntry`'s false for a bool.
fn is_false(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "false" | "0" | "off" | "no"
    )
}

/// Whether a window with `app_id` is the app a start announced as
/// `start` (a desktop file id's stem, or an app id): the same ignoring
/// case, or the window's desktop file has that stem (the window class
/// `Rashevsky-desktop` of `rashevsky.desktop`). Reads desktop files.
fn same_app(start: &str, app_id: &str) -> bool {
    start.eq_ignore_ascii_case(app_id)
        || super::icons::desktop_file(app_id)
            .is_some_and(|(stem, _)| stem.eq_ignore_ascii_case(start))
}

/// The desktop file's say (`X-KDE-StartupNotify`, else `StartupNotify`,
/// default true); without a desktop file there is none.
fn notifies(app_id: &str) -> bool {
    super::icons::desktop_value(app_id, "X-KDE-StartupNotify").map(|kde| {
        kde.or_else(|| super::icons::desktop_value(app_id, "StartupNotify").flatten())
            .is_none_or(|v| !is_false(&v))
    }) == Some(true)
}

impl State {
    /// `gotNewStartup` for `app_id` (a token or the shell's launch).
    pub fn fx_startup_added(&mut self, app_id: &str) {
        let cfg = &self.config.effects.startupfeedback;
        let hidden = matches!(
            self.cursor.status,
            smithay::input::pointer::CursorImageStatus::Hidden
        );
        if app_id.is_empty() || !cfg.enabled || cfg.style == StartupFeedbackStyle::None || hidden {
            return;
        }
        // An application that is active shows none.
        let start = app_id.to_owned();
        let active = self
            .active_window
            .as_ref()
            .map(super::app_id)
            .unwrap_or_default();
        let ended = self.wm.fx.startups.ended;
        self.ask(
            move || (notifies(&start) && !same_app(&start, &active)).then_some((start, active)),
            move |state, shows| {
                let Some((start, active)) = shows.flatten() else {
                    return;
                };
                if state.wm.fx.startups.ended != ended {
                    return;
                }
                state.fx_startup_show(start);
                // Its window may have come first.
                let now = state.active_window.as_ref().map(super::app_id);
                if let Some(now) = now.filter(|n| *n != active) {
                    state.fx_startup_clear(Some(&now));
                }
            },
        );
    }

    fn fx_startup_show(&mut self, app_id: String) {
        let cfg = &self.config.effects.startupfeedback;
        if !cfg.enabled || cfg.style == StartupFeedbackStyle::None {
            return;
        }
        let timeout = Duration::from_secs(cfg.timeout_s as u64);
        let s = &mut self.wm.fx.startups;
        s.next += 1;
        let id = s.next;
        s.list.insert(0, (id, app_id));
        s.restart();
        let timer = Timer::from_duration(timeout);
        let armed = self.loop_handle.insert_source(timer, move |_, _, state| {
            state.wm.fx.startups.remove(id);
            state.queue_redraw_pointer_output();
            TimeoutAction::Drop
        });
        if let Err(e) = armed {
            tracing::warn!("startup feedback timer: {e}");
        }
        self.queue_redraw_pointer_output();
    }

    /// `clearFeedback` for a window of `app_id` that became active (or
    /// every start, for `None`: an activation request).
    pub fn fx_startup_clear(&mut self, app_id: Option<&str>) {
        let Some(app_id) = app_id else {
            self.wm.fx.startups.ended += 1;
            return self.fx_startup_end(|_| true);
        };
        // By its name, then by its desktop file's ([`same_app`]).
        self.fx_startup_end(|start| start.eq_ignore_ascii_case(app_id));
        if self.wm.fx.startups.active() {
            let app_id = app_id.to_owned();
            self.ask(
                move || super::icons::desktop_file(&app_id),
                |state, file| {
                    if let Some((stem, _)) = file.flatten() {
                        state.fx_startup_end(|start| start.eq_ignore_ascii_case(&stem));
                    }
                },
            );
        }
    }

    /// Ends the starts of the applications `which` picks.
    fn fx_startup_end(&mut self, which: impl Fn(&str) -> bool) {
        let s = &mut self.wm.fx.startups;
        let before = s.list.len();
        let first = s.list.first().map(|(i, _)| *i);
        s.list.retain(|(_, a)| !which(a));
        if s.list.len() != before {
            if s.list.first().map(|(i, _)| *i) != first {
                s.restart();
            }
            self.queue_redraw_pointer_output();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_beside_a_24_px_cursor() {
        assert_eq!(icon_size(24), 16);
        let out = Rectangle::new((0.0, 0.0).into(), (1920.0, 1080.0).into());
        // At progress 0 the bounce is sin(π)·24 + 8 = 8.
        let p = feedback_offset((100.0, 100.0).into(), 24, out, 0);
        assert_eq!(p, (23.0, 31.0).into());
        // A quarter in: the top of the bounce, sin(1.25π)·24 + 8 ≈ −8.97.
        let p = feedback_offset((100.0, 100.0).into(), 24, out, 125);
        assert_eq!(p.y, 23.0 - 8.0);
    }

    #[test]
    fn icon_stays_inside_the_output() {
        let out = Rectangle::new((0.0, 0.0).into(), (1920.0, 1080.0).into());
        // In the bottom right corner it goes left and up, a quarter offset
        // (5.75) from the edges.
        let p = feedback_offset((1915.0, 1075.0).into(), 24, out, 0);
        assert_eq!(1915.0 + p.x + 16.0, 1920.0 - 5.75);
        assert_eq!(1075.0 + p.y - 8.0 + 16.0, 1080.0 - 5.75);
    }

    #[test]
    fn squeeze_is_widest_at_a_quarter() {
        // cos²(0)·24 − 12 = 12: 76 × 52.
        let ((sx, sy), (dx, dy)) = squeeze(125);
        assert_eq!((sx, sy), (76.0 / 64.0, 52.0 / 64.0));
        assert_eq!((dx, dy), (-76.0 / 16.0, -52.0 / 16.0));
        // At 0: cos²(−π/4)·24 − 12 = 0: square.
        assert_eq!(squeeze(0).0, (1.0, 1.0));
    }
}

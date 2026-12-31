//! `catwalk`: CatWalk Enhanced's running cat and CPU percentage. The cat
//! steps faster as the CPU gets busier, `ceil(5000 / sqrt(cpu + 35) - 400)`
//! ms a step in the applet.
//!
//! The frames are the installed applet's SVGs (GPL, so read at run time,
//! never copied here), parsed once into paths; without them, Caelum's own
//! cat ([`cat`]). The colour is the theme's text colour, as the applet's
//! `currentColor` is.
//!
//! **Timing**. The applet
//! restarts its step timer at every CPU reading (once a second), so it
//! shows `n = 999 / interval` steps a second: 2 at idle, 32 at full load.
//! Caelum shows the same `n` a second, evenly spaced from the second's
//! reading: step `j` at `j * 1000 / n` ms. Step `n` is the next second's
//! tick and, for even `n`, step `n / 2` is the half-second tick, both of
//! which the sensor hub already wakes the shell for; only the other steps
//! take a timer of their own, one pending at a time. At idle the cat costs
//! no wakeup beyond the monitors' two a second. Steps are planned one
//! second ahead only, so the cat stops within a second of the hub
//! stopping (panel hidden, session locked).

mod cat;
pub(crate) mod svg;

use super::system_monitor::format::{self, Unit};
use super::system_monitor::{PERIOD_MS, SMALL};
use crate::sensors::schedule::now_ms;
use crate::sensors::{Need, Sensors, Snapshot};
use crate::theme::color;
use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx};
use serde::Deserialize;
use std::any::Any;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use wisp::prelude::*;
use wisp::render::path::{LineCap, Path};
use wisp::text::{FamilyId, TextLayout, TextStyle};
use wisp::ui::{Constraints, LayoutCx, PaintCx};

/// The applet's sizes at scale 1: the cat 32 × 1.4 px, the text 32 × 0.8
/// px in a box 16 px wider than "100,0%", 4 px between them.
const CAT: f32 = 32.0 * 1.4;
const TEXT_PX: f32 = 32.0 * 0.8;
const GAP: f32 = 4.0;

/// The applet's frame files, running frames then the idle frame.
pub(crate) const FRAME_FILES: [&str; 6] = [
    "my-active-0-symbolic.svg",
    "my-active-1-symbolic.svg",
    "my-active-2-symbolic.svg",
    "my-active-3-symbolic.svg",
    "my-active-4-symbolic.svg",
    "my-idle-symbolic.svg",
];
const IDLE: usize = 5;

/// One filled or stroked shape of a frame, in logical pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub path: Rc<Path>,
    pub stroke: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame(pub Vec<Shape>);

#[derive(Deserialize)]
#[serde(default)]
struct Options {
    plasma_plugin: String,
    /// Below this CPU percentage the cat sits (the applet's `idle`, 0:
    /// never).
    idle: f32,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            plasma_plugin: "org.kde.plasma.catwalkEnhanced".into(),
            idle: 0.0,
        }
    }
}

pub struct CatWalk {
    frames: Rc<[Frame; 6]>,
    idle_below: f32,
    usage: f32,
    label: String,
    /// The applet's frame counter (0–4) and the frame on screen (0–5).
    step: usize,
    showing: usize,
    /// The current second's plan: its start, its step count, the next
    /// step, and a generation that retires the timers of older plans.
    second: u64,
    n: u32,
    next: u32,
    generation: u64,
    planned: bool,
}

/// A planned step's timer.
struct Step {
    generation: u64,
    j: u32,
}

/// Where the applet's frames are installed, per the XDG data dirs.
pub(crate) fn frame_dir(plugin: &str) -> Option<PathBuf> {
    let home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    let system =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    home.into_iter()
        .chain(
            system
                .split(':')
                .filter(|d| !d.is_empty())
                .map(PathBuf::from),
        )
        .map(|d| {
            d.join("plasma/plasmoids")
                .join(plugin)
                .join("contents/images")
        })
        .find(|d| FRAME_FILES.iter().all(|f| d.join(f).is_file()))
}

/// The applet's frames scaled to the cat's box, or `None` if any is
/// missing or unreadable.
fn load_frames(plugin: &str) -> Option<[Frame; 6]> {
    let dir = frame_dir(plugin)?;
    let mut frames = Vec::with_capacity(6);
    for f in FRAME_FILES {
        let svg = std::fs::read_to_string(dir.join(f)).ok()?;
        let path = svg::icon_path(&svg, CAT)?;
        frames.push(Frame(vec![Shape {
            path: Rc::new(path),
            stroke: None,
        }]));
    }
    frames.try_into().ok()
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    let o: Options = cx.options();
    let frames = load_frames(&o.plasma_plugin).unwrap_or_else(|| cat::frames(CAT));
    Box::new(CatWalk {
        frames: Rc::new(frames),
        idle_below: o.idle,
        usage: 0.0,
        label: format::value(0.0, Unit::Percent),
        step: 0,
        showing: 0,
        second: 0,
        n: steps_per_second(0.0),
        next: 1,
        generation: 0,
        planned: false,
    })
}

/// The applet's step interval at `cpu` percent.
fn interval_ms(cpu: f32) -> u32 {
    let cpu = cpu.clamp(0.0, 100.0);
    ((5000.0 / (cpu + 35.0).sqrt() - 400.0).ceil() as u32).max(1)
}

/// Steps the applet shows between two readings a second apart: the `k`
/// with `k * interval < 1000` (`frames_per_period`).
pub fn steps_per_second(cpu: f32) -> u32 {
    999 / interval_ms(cpu)
}

/// When step `j` of `n` falls, in ms after the second's reading.
fn step_offset(n: u32, j: u32) -> u64 {
    j as u64 * 1000 / n as u64
}

/// Whether step `j` of `n` falls on a sensor tick, which brings it with no
/// timer (`last_frame_on_tick`, `middle_frame_on_half_tick`,
/// `only_the_middle_frame_on_the_grid`).
fn on_tick(n: u32, j: u32) -> bool {
    j == n || (n.is_multiple_of(2) && j == n / 2)
}

impl CatWalk {
    fn advance(&mut self) {
        self.step = (self.step + 1) % 5;
        self.showing = if self.usage < self.idle_below {
            IDLE
        } else {
            self.step
        };
    }

    /// Arms the timer for the next step, unless a tick brings it.
    fn schedule(&mut self, cx: &mut WidgetCx) {
        let j = self.next;
        if j > self.n || on_tick(self.n, j) {
            return;
        }
        let at = self.second + step_offset(self.n, j);
        let delay = at.saturating_sub(now_ms());
        cx.after(
            Duration::from_millis(delay),
            Step {
                generation: self.generation,
                j,
            },
        );
    }
}

impl Widget for CatWalk {
    /// The monitors' period, so the cat shares their ticks and their
    /// `/proc/stat` read.
    fn needs(&self) -> Option<Need> {
        Some(Need::every(PERIOD_MS).with(Sensors::CPU))
    }

    fn tick(&mut self, s: &Snapshot, cx: &mut WidgetCx) {
        let t = s.at_ms / PERIOD_MS * PERIOD_MS;
        if t.is_multiple_of(1000) {
            // Step n of the last plan falls on this tick.
            if self.planned {
                self.advance();
            }
            // The applet reads the CPU once a second (`updateRateLimit`).
            self.usage = s.get("cpu/all/usage").unwrap_or(0.0) as f32;
            self.label = format::value(self.usage as f64, Unit::Percent);
            self.n = steps_per_second(self.usage);
            self.second = t;
            self.next = 1;
            self.generation += 1;
            self.planned = true;
            self.schedule(cx);
        } else if self.planned && self.n.is_multiple_of(2) && self.next <= self.n / 2 {
            self.advance();
            self.next = self.n / 2 + 1;
            self.schedule(cx);
        }
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        if let Some(step) = msg.downcast_ref::<Step>()
            && step.generation == self.generation
            && step.j == self.next
        {
            self.advance();
            self.next += 1;
            self.schedule(cx);
        }
    }

    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let face = CatFace {
            frame: self.frames.clone(),
            showing: self.showing,
            label: self.label.clone(),
            color: color(v.palette.text),
            laid: TextLayout::default(),
            box_w: 0.0,
        };
        Element::new(container(Element::new(face).fill_height()).padding((SMALL, 0.0)))
            .fill_height()
    }
}

/// The cat and its label, laid out as the applet lays them out.
struct CatFace {
    frame: Rc<[Frame; 6]>,
    showing: usize,
    label: String,
    color: Color,
    laid: TextLayout,
    box_w: f32,
}

/// The label's text style.
fn label_style() -> TextStyle {
    TextStyle {
        family: FamilyId::SANS,
        size: TEXT_PX,
        weight: Weight::Regular,
        line_height: 1.0,
        align: TextAlign::Start,
    }
}

impl<M> wisp::ui::Widget<M> for CatFace {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let style = label_style();
        self.box_w = cx.fonts.measure("100,0%", &style, None).w + 16.0;
        self.laid = cx.fonts.layout(&self.label, &style, None);
        bc.constrain(Size::new(CAT + GAP + self.box_w, CAT))
    }

    fn paint(&self, cx: &mut PaintCx, size: Size) {
        // wisp counts a text's redraw as half an em (12.8 px here) past its
        // glyphs, more than the label box's 8 px margins: at "100,0%" that
        // reached 6 px past the face. The ink stays inside the face, so
        // clipping to it changes no pixel and keeps a tick's redraw there.
        cx.painter.push_clip(Rect::new(0.0, 0.0, size.w, size.h));
        let o = cx.painter.origin();
        cx.painter
            .set_origin(Point::new(o.x, o.y + ((size.h - CAT) / 2.0).round()));
        for s in &self.frame[self.showing].0 {
            cx.painter
                .path(&s.path, s.stroke.map(|w| (w, LineCap::Round)), self.color);
        }
        cx.painter.set_origin(o);
        let x = CAT + GAP + ((self.box_w - self.laid.size.w) / 2.0).round();
        let y = ((size.h - self.laid.size.h) / 2.0).round();
        cx.painter.text(&self.laid, Point::new(x, y), self.color);
        cx.painter.pop_clip();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_per_second_match_the_applet() {
        assert_eq!(interval_ms(0.0), 446);
        assert_eq!(interval_ms(100.0), 31);
        assert_eq!(steps_per_second(0.0), 2);
        assert_eq!(steps_per_second(100.0), 32);
        // `frames_range`: every load gives 2 to 32 steps.
        for c in 0..=1000 {
            let n = steps_per_second(c as f32 / 10.0);
            assert!((2..=32).contains(&n), "{c}: {n}");
        }
    }

    #[test]
    fn only_the_steps_on_ticks_skip_their_timer() {
        for n in 2..=32 {
            let mut timers = 0;
            for j in 1..=n {
                let off = step_offset(n, j);
                assert_eq!(
                    on_tick(n, j),
                    off.is_multiple_of(500),
                    "n={n} j={j} off={off}"
                );
                timers += u32::from(!on_tick(n, j));
            }
            // `wakeups`: n + 1 - [n even] instants a second with the 2 ticks.
            assert_eq!(timers + 2, n + 1 - u32::from(n.is_multiple_of(2)));
        }
        assert_eq!(step_offset(2, 1), 500, "idle: the half tick");
        assert_eq!(step_offset(3, 1), 333);
    }

    /// The face alone, in the panel slot's padding, its label set by
    /// message.
    struct Face(String);

    impl App for Face {
        type Message = String;
        fn update(&mut self, label: String, _: &mut Ctx<String>) {
            self.0 = label;
        }
        fn view(&self, _: WindowId) -> Element<String> {
            let face = CatFace {
                frame: Rc::new(cat::frames(CAT)),
                showing: 0,
                label: self.0.clone(),
                color: Color::WHITE,
                laid: TextLayout::default(),
                box_w: 0.0,
            };
            Element::new(container(Element::new(face).fill_height()).padding((SMALL, 0.0)))
                .fill_height()
        }
    }

    /// A busy machine shows "100,0%", the widest label: its redraw stays in
    /// the face (it reached 6 px past it, `catwalk_redraws_only_its_box`).
    #[test]
    fn the_widest_label_redraws_inside_the_face() {
        let opts = WindowOptions::new("cat").size(220.0, 46.0);
        let label = |v| format::value(v, Unit::Percent);
        let mut h = Headless::new(Face(label(0.0)), opts, 1.0);
        let mut fonts = wisp::text::Fonts::system();
        let box_w = fonts.measure("100,0%", &label_style(), None).w + 16.0;
        let right = (SMALL + CAT + GAP + box_w).ceil() as i32;
        for v in [100.0, 7.5, 100.0] {
            h.send(label(v));
            let damage = h.last_damage(WindowId::MAIN);
            assert!(!damage.is_empty(), "{v}: the label changed");
            for d in damage {
                assert!(
                    d.x >= SMALL as i32 && d.x + d.w <= right && d.h <= 46,
                    "{v}: damage {d:?} outside the face, x {SMALL}..{right}"
                );
            }
        }
    }
}

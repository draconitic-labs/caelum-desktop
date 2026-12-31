//! `thermal_monitor`: the user's Thermal Monitor applet
//! (`org.kde.olib.thermalmonitor`, MIT) with its default settings: each
//! configured sensor as a rounded temperature over its name, read once a
//! second. A click on a sensor opens the popup on that sensor (a second
//! click on it closes it, a click on another switches): the last minute
//! as a chart, with its average, lowest and highest reading.
//!
//! CPU temperatures come from the CPU chips' hwmon inputs, the GPU's from
//! NVML for the GPUs named (`crate::sensors::gpu`), all in the shell's one
//! sampler. The minute of history is a ring push per tick; statistics,
//! axis and chart are computed only while the popup is open.

use super::system_monitor::chart::{self, History, Label, Painted};
use super::system_monitor::{LARGE, SMALL};
use crate::sensors::{Need, Snapshot};
use crate::theme::{color, pt_to_px};
use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx};
use serde::Deserialize;
use std::any::Any;
use std::rc::Rc;
use wisp::prelude::*;
use wisp::ui::widgets::{Align, IconKind};

/// The applet's `updateInterval` (1 s) and `statsHistory` (60 s).
const PERIOD_MS: u64 = 1000;
const HISTORY: usize = 60;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Options {
    sensors: Vec<SensorOption>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SensorOption {
    name: String,
    sensor: String,
}

struct Sensor {
    name: String,
    id: String,
    value: Option<f32>,
    history: Rc<History>,
}

pub struct ThermalMonitor {
    sensors: Vec<Sensor>,
    /// The sensor the popup shows.
    active: usize,
    open: bool,
}

struct OpenApp;

/// The applet's tooltip over a sensor: "name — Thermal Monitor", then the
/// average, lowest and highest reading it has kept.
fn tooltip(s: &Sensor) -> Tooltip {
    let body = s
        .history
        .stats()
        .map(|(avg, lo, hi)| {
            format!(
                "Average: {}\nMinimum: {}\nMaximum: {}",
                temperature(Some(avg)),
                temperature(Some(lo)),
                temperature(Some(hi))
            )
        })
        .unwrap_or_default();
    Tooltip::new(format!("{} — Thermal Monitor", s.name), body)
}

enum Message {
    Clicked(usize),
    Previous,
    Next,
    ClearHistory,
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    let o: Options = cx.options();
    Box::new(ThermalMonitor {
        sensors: o
            .sensors
            .into_iter()
            .map(|s| Sensor {
                name: s.name,
                id: s.sensor,
                value: None,
                history: Rc::new(History::new(HISTORY)),
            })
            .collect(),
        active: 0,
        open: false,
    })
}

/// The applet's temperature text: rounded, thin space, unit; a dash when
/// there is no reading.
fn temperature(v: Option<f32>) -> String {
    match v {
        Some(t) if t.is_finite() => format!("{}\u{2009}°C", t.round() as i64),
        _ => "—".to_owned(),
    }
}

/// Noto Sans' line spacing over its size (ascent + descent), for Qt's
/// `contentHeight`.
const LINE: f32 = 1.362;

/// The applet's compact delegate: the value centred over the name in the
/// small font at 60 % opacity, right-aligned; the name only when the panel
/// is tall enough for both.
fn delegate(value: String, name: String, v: &ViewCx, room: f32) -> Element<Msg> {
    let p = v.palette;
    let px = pt_to_px(p.font_size);
    let small = px * 0.8;
    let text_c = color(p.text);
    // Aligned by containers, not `TextAlign`: wisp's text damage bounds
    // leave out the alignment offset, so aligned text that changes would
    // be repainted only in part.
    let primary = text(value)
        .size(px)
        .line_height(1.0)
        .color(text_c)
        .no_wrap();
    let mut col = vec![Element::new(
        container(primary).align(Align::Center, Align::Start),
    )];
    if room >= px * LINE + small * LINE * 0.8 {
        let secondary = text(name)
            .size(small)
            .line_height(1.0)
            .color(text_c.with_alpha(0.6))
            .no_wrap();
        col.push(Element::new(
            container(secondary).align(Align::End, Align::Start),
        ));
    }
    Element::new(column(col).align(Align::Stretch))
}

/// The applet's automatic chart range: 15 °C beyond every sensor's
/// extremes, each end rounded to the nearest 20 (QML `int` truncation,
/// then `Math.round`).
fn chart_range(lo: f32, hi: f32) -> (i32, i32) {
    let nearest = |v: f32| ((v.trunc() / 20.0 + 0.5).floor() * 20.0) as i32;
    (nearest(lo - 15.0), nearest(hi + 15.0))
}

/// The applet's major grid line count for a range: the first step of
/// 1, 5, 10, 20, 25, 50, 100 that divides it into at most 4 inner lines,
/// else at most 5, else 4.
fn grid_lines(range: i32) -> usize {
    let counts: Vec<Option<i32>> = [1, 5, 10, 20, 25, 50, 100]
        .iter()
        .map(|&s| (range > 0 && range % s == 0).then(|| range / s - 1))
        .collect();
    counts
        .iter()
        .flatten()
        .find(|&&c| c <= 4)
        .or_else(|| counts.iter().flatten().find(|&&c| c <= 5))
        .map_or(4, |&c| c.max(0) as usize)
}

impl ThermalMonitor {
    fn header(&self, v: &ViewCx) -> Element<Msg> {
        let name = self
            .sensors
            .get(self.active)
            .map_or_else(|| "Thermal Monitor".to_owned(), |s| s.name.clone());
        let nav = |kind, enabled: bool, m: Message| {
            let b = icon_button(kind).ghost().padding(6.0);
            Element::new(if enabled { b.on_press(v.msg(m)) } else { b })
        };
        let mut items = Vec::new();
        if self.sensors.len() > 1 {
            items.push(nav(
                IconKind::ChevronLeft,
                self.active > 0,
                Message::Previous,
            ));
            items.push(nav(
                IconKind::ChevronRight,
                self.active + 1 < self.sensors.len(),
                Message::Next,
            ));
        }
        // A long name ends in "…" at the buttons, as Plasma elides it.
        let heading = text(name).size(pt_to_px(v.palette.font_size) * 1.2).elide();
        items.push(
            Element::new(
                container(heading)
                    .align(Align::Start, Align::Center)
                    .clip(true),
            )
            .fill_width(),
        );
        items.push(nav(IconKind::Trash, true, Message::ClearHistory));
        Element::new(row(items).gap(SMALL).align(Align::Center)).fill_width()
    }

    fn page(&self, v: &ViewCx) -> Element<Msg> {
        let Some(s) = self.sensors.get(self.active) else {
            return gap(0.0);
        };
        let p = v.palette;
        let text_c = color(p.text);
        let muted = color(p.text_inactive);
        let line = color(p.selection);
        let grid_c = color(p.window).lerp(text_c, 0.2);
        let small = pt_to_px(p.font_size) * 0.8;
        let stats = s.history.stats();
        let stat = |i: usize, label: &str| {
            delegate(
                temperature(stats.map(|t| [t.0, t.1, t.2][i])),
                label.to_owned(),
                v,
                f32::MAX,
            )
        };
        let stats_col = column(vec![
            stat(0, "Avg"),
            spacer(),
            stat(1, "Min"),
            stat(2, "Max"),
        ])
        .align(Align::Stretch);
        // Every sensor's extremes set the shared range, as in the applet.
        let (lo, hi) = self
            .sensors
            .iter()
            .filter_map(|s| s.history.stats())
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), (_, l, h)| {
                (lo.min(l), hi.max(h))
            });
        let (from, to) = if lo.is_finite() {
            chart_range(lo, hi)
        } else {
            (20, 80)
        };
        let count = grid_lines(to - from);
        let labels: Vec<Label> = (0..count + 2)
            .map(|i| {
                let t = from as f32 + (to - from) as f32 * i as f32 / (count + 1) as f32;
                Label::new(temperature(Some(t)), small)
            })
            .collect();
        let history = s.history.clone();
        let chart = Painted::new(Size::new(0.0, 0.0), labels, move |cx, size, laid| {
            if history.len() == 0 {
                return;
            }
            let axis_w = laid.iter().map(|l| l.size.w).fold(0.0, f32::max);
            let left = axis_w + SMALL;
            let area = Rect::new(left, 0.0, size.w - left, size.h);
            chart::grid(cx, area, count, grid_c);
            chart::axis(cx, axis_w, area, laid, muted);
            chart::lines(
                cx,
                area,
                &[(&history, line)],
                HISTORY,
                (from as f32, to as f32),
                true,
            );
        });
        Element::new(
            row![
                stats_col,
                Element::new(vdivider()).fill_height(),
                Element::new(chart).fill()
            ]
            .gap(LARGE)
            .align(Align::Stretch),
        )
        .fill()
    }
}

impl Widget for ThermalMonitor {
    fn needs(&self) -> Option<Need> {
        Some(Need::every(PERIOD_MS).with_ids(self.sensors.iter().map(|s| s.id.as_str())))
    }

    fn tick(&mut self, snap: &Snapshot, _cx: &mut WidgetCx) {
        for s in &mut self.sensors {
            s.value = snap.get(&s.id).map(|v| v as f32);
            if let Some(v) = s.value {
                Rc::make_mut(&mut s.history).push(v);
            }
        }
    }

    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let cells: Vec<Element<Msg>> = self
            .sensors
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let d = delegate(temperature(s.value), s.name.clone(), v, v.thickness);
                let b = button(d)
                    .padding((SMALL, 0.0))
                    .on_press(v.msg(Message::Clicked(i)));
                let b = if v.popup_open && self.active == i {
                    b.secondary()
                } else {
                    b.ghost()
                };
                Element::new(b).fill_height().tooltip(tooltip(s))
            })
            .collect();
        let el = Element::new(row(cells).gap(SMALL).align(Align::Stretch)).fill_height();
        // A middle click opens System Monitor, as on the system monitors.
        let open = v.msg(OpenApp);
        crate::press::OtherButtons::wrap(el, Some(open), None)
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        if msg.is::<OpenApp>() {
            super::system_monitor::open_system_monitor(cx);
            return;
        }
        let Some(m) = msg.downcast_ref::<Message>() else {
            return;
        };
        match *m {
            Message::Clicked(i) if !self.open => {
                self.active = i;
                self.open = true;
                cx.open_popup();
            }
            Message::Clicked(i) if i == self.active => cx.close_popup(),
            Message::Clicked(i) => self.active = i,
            Message::Previous => self.active = self.active.saturating_sub(1),
            Message::Next => {
                self.active = (self.active + 1).min(self.sensors.len().saturating_sub(1));
            }
            Message::ClearHistory => {
                if let Some(s) = self.sensors.get_mut(self.active) {
                    Rc::make_mut(&mut s.history).clear();
                }
            }
        }
    }

    fn popup(&self, v: &ViewCx) -> Option<Element<Msg>> {
        Some(
            Element::new(
                column(vec![self.header(v), self.page(v)])
                    .gap(SMALL)
                    .align(Align::Stretch),
            )
            .fill(),
        )
    }

    /// The size Plasma kept for the user's popup.
    fn popup_size(&self) -> (f32, f32) {
        (288.0, 181.0)
    }

    fn popup_closed(&mut self) {
        self.open = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temperatures_round_like_the_applet() {
        assert_eq!(temperature(Some(36.5)), "37\u{2009}°C");
        assert_eq!(temperature(Some(36.49)), "36\u{2009}°C");
        assert_eq!(temperature(None), "—");
    }

    #[test]
    fn the_chart_range_rounds_to_twenties() {
        // 32..45 °C: 17 → 20 and 60 → 60.
        assert_eq!(chart_range(32.0, 45.0), (20, 60));
        // 25.9 - 15 = 10.9, truncated to 10, rounds up to 20 (Math.round).
        assert_eq!(chart_range(25.9, 70.0), (20, 80));
        assert_eq!(chart_range(24.9, 69.0), (0, 80));
    }

    #[test]
    fn grid_lines_follow_the_applet() {
        assert_eq!(grid_lines(40), 3); // 10 °C steps
        assert_eq!(grid_lines(60), 2); // 20 °C steps
        assert_eq!(grid_lines(80), 3); // 20 °C steps
        assert_eq!(grid_lines(100), 4); // 20 °C steps
        assert_eq!(grid_lines(0), 4);
    }
}

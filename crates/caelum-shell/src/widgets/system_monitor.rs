//! `system_monitor`: one of KDE's system monitor applets (`face` = `pie`,
//! `bar`, `line`, `horizontal_bars` or `text`), fed by the shell's sensor
//! hub every 500 ms, the rate ksystemstats publishes at. The panel shows
//! the compact face; a click opens the expanded face: a heading, a larger
//! chart with axis labels and grid lines, and a legend with each sensor's
//! value.

pub(crate) mod chart;
pub(crate) mod format;

use crate::sensors::{Need, Snapshot};
use crate::theme::{color, pt_to_px};
use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx};
use caelum_config::Color as ConfigColor;
use chart::{History, Label, Painted};
use format::Unit;
use serde::Deserialize;
use std::any::Any;
use std::collections::BTreeMap;
use std::rc::Rc;
use wisp::prelude::*;
use wisp::ui::PaintCx;
use wisp::ui::widgets::Align;

/// ksystemstats' update interval: the monitors tick on it.
pub const PERIOD_MS: u64 = 500;
/// The line face keeps a minute of points (`line_history_points`).
const LINE_POINTS: usize = 60_000 / PERIOD_MS as usize;
/// Kirigami's spacings at the user's font (`smallSpacing`, `largeSpacing`).
pub const SMALL: f32 = 4.0;
pub const LARGE: f32 = 8.0;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Options {
    face: String,
    title: String,
    sensors: Vec<String>,
    total_sensors: Vec<String>,
    low_priority_sensors: Vec<String>,
    /// Sensor id (or pattern) to `#rrggbb`.
    colors: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Face {
    Pie,
    Bar,
    HorizontalBars,
    Line,
    Text,
}

/// One sensor as the faces show it.
struct Row {
    id: String,
    value: f64,
    /// The value that fills the face (100 for percentages, the total for
    /// memory); `None` scales to the data.
    max: Option<f64>,
    history: Rc<History>,
}

pub struct SystemMonitor {
    face: Face,
    title: String,
    sensors: Vec<String>,
    totals: Vec<String>,
    low: Vec<String>,
    colors: BTreeMap<String, ConfigColor>,
    rows: Vec<Row>,
    total_values: Vec<(String, f64)>,
    low_values: Vec<(String, f64)>,
    /// How many bars to make room for before the first reading.
    expected_rows: usize,
    /// The popup shows the context menu, not the chart.
    menu: bool,
    /// The popup is reopened to show the menu: the close the shell reports
    /// for it keeps `menu`.
    reopening: bool,
}

struct Toggle;
/// Middle click, or the menu's "Open System Monitor…".
struct OpenApp;
/// Right click: the context menu.
struct Menu;

/// Opens System Monitor on its Overview page (the desktop file's
/// `overview` action, `--page-id overview.page`), as Plasma's applet opens
/// System Monitor on a middle click or from its context menu.
pub fn open_system_monitor(cx: &mut WidgetCx) {
    const ID: &str = "org.kde.plasma-systemmonitor.desktop";
    if crate::desktop_icons::actions::dry_run() {
        println!("caelum-shell: launch {ID} overview");
        return;
    }
    cx.spawn(|| {
        let Some(entry) = crate::apps::index().get(ID).cloned() else {
            eprintln!("caelum-shell: {ID} is not installed");
            return;
        };
        let l = crate::apps::Launch {
            action: Some("overview"),
            ..Default::default()
        };
        if let Err(e) = crate::apps::launch(&entry, &l) {
            eprintln!("caelum-shell: {ID}: {e}");
        }
    });
}

/// The context menu's one entry (Plasma's applet action).
pub fn system_monitor_menu(v: &ViewCx, open: Msg) -> Element<Msg> {
    let label = text("Open System Monitor…")
        .color(color(v.palette.text))
        .no_wrap();
    let item = row![crate::icons::view("utilities-system-monitor", 16.0), label]
        .gap(8.0)
        .align(Align::Center);
    Element::new(button(item).ghost().padding((8.0, 4.0)).on_press(open)).fill_width()
}

/// The menu popup's size.
pub const MENU_SIZE: (f32, f32) = (230.0, 48.0);

/// KSystemStats' names for the total sensors the user's monitors use
/// (Plasma's tooltip says "name: value"); others get the short name.
fn full_name(id: &str) -> String {
    match id {
        "cpu/all/usage" => "Total Usage".into(),
        "cpu/all/averageTemperature" => "Average CPU Temperature".into(),
        "cpu/all/maximumTemperature" => "Maximum CPU Temperature".into(),
        "memory/physical/usedPercent" => "Used Physical Memory Percentage".into(),
        "memory/physical/used" => "Used Physical Memory".into(),
        "memory/physical/free" => "Free Physical Memory".into(),
        "memory/swap/usedPercent" => "Used Swap Memory Percentage".into(),
        "network/all/download" => "Download Rate".into(),
        "network/all/upload" => "Upload Rate".into(),
        _ => short_name(id),
    }
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    let o: Options = cx.options();
    let face = match o.face.as_str() {
        "pie" => Face::Pie,
        "bar" => Face::Bar,
        "horizontal_bars" => Face::HorizontalBars,
        "line" => Face::Line,
        _ => Face::Text,
    };
    let expected_rows = o
        .sensors
        .iter()
        .map(|id| {
            if id.contains(".*") {
                crate::thread::available_parallelism().map_or(1, |n| n.get())
            } else {
                1
            }
        })
        .sum();
    let colors = o
        .colors
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), parse_hex(v)?)))
        .collect();
    Box::new(SystemMonitor {
        face,
        title: o.title,
        sensors: o.sensors,
        totals: o.total_sensors,
        low: o.low_priority_sensors,
        colors,
        rows: Vec::new(),
        total_values: Vec::new(),
        low_values: Vec::new(),
        expected_rows,
        menu: false,
        reopening: false,
    })
}

fn parse_hex(s: &str) -> Option<ConfigColor> {
    let h = s.strip_prefix('#')?;
    let v = u32::from_str_radix(h, 16).ok()?;
    (h.len() == 6).then(|| ConfigColor::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

/// The unit KDE gives a sensor, from its id.
pub fn unit(id: &str) -> Unit {
    if id.ends_with("Temperature") || id.ends_with("temperature") {
        Unit::Celsius
    } else if id.ends_with("usage") || id.ends_with("Percent") {
        Unit::Percent
    } else if id.starts_with("network/") {
        Unit::ByteRate
    } else if id.starts_with("memory/") {
        Unit::Bytes
    } else {
        Unit::Percent
    }
}

/// KDE's short name for a sensor (the legend's label).
pub fn short_name(id: &str) -> String {
    let mut parts = id.split('/');
    let (a, b, c) = (parts.next(), parts.next(), parts.next());
    match (a, b, c) {
        (Some("cpu"), Some("all"), Some("usage")) => "Total".into(),
        (Some("cpu"), Some(core), Some("usage")) => {
            match core.strip_prefix("cpu").and_then(|n| n.parse::<u32>().ok()) {
                Some(n) => format!("Core {}", n + 1),
                None => core.into(),
            }
        }
        (Some("memory"), _, Some(key)) => match key {
            "used" | "usedPercent" => "Used".into(),
            "total" => "Total".into(),
            "free" | "freePercent" => "Free".into(),
            "available" => "Available".into(),
            "buffer" => "Buffer".into(),
            "cache" => "Cache".into(),
            other => other.into(),
        },
        (Some("network"), _, Some("download")) => "Download".into(),
        (Some("network"), _, Some("upload")) => "Upload".into(),
        _ => id.rsplit('/').next().unwrap_or(id).into(),
    }
}

/// What fills the face for `id` in this snapshot.
fn max_for(id: &str, s: &Snapshot) -> Option<f64> {
    match unit(id) {
        Unit::Percent => Some(100.0),
        Unit::Bytes if id.starts_with("memory/physical/") => s.get("memory/physical/total"),
        Unit::Bytes if id.starts_with("memory/swap/") => s.get("memory/swap/total"),
        _ => None,
    }
}

impl SystemMonitor {
    fn color_of(&self, id: &str, pattern: &str, palette: &caelum_config::Theme) -> Color {
        let c = self
            .colors
            .get(id)
            .or_else(|| self.colors.get(pattern))
            .copied()
            .unwrap_or(palette.selection);
        color(c)
    }

    /// The colour of each row, by its id or the pattern it came from.
    fn row_colors(&self, palette: &caelum_config::Theme) -> Vec<Color> {
        let mut out = Vec::with_capacity(self.rows.len());
        for r in &self.rows {
            let pattern = self
                .sensors
                .iter()
                .find(|p| p.contains(".*") && matches_pattern(p, &r.id))
                .map_or(r.id.as_str(), String::as_str);
            out.push(self.color_of(&r.id, pattern, palette));
        }
        out
    }

    /// The compact face's size along and across a horizontal panel.
    fn compact_size(&self, v: &ViewCx) -> Size {
        let h = (v.thickness - 2.0 * SMALL).max(8.0);
        let n = self.rows.len().max(self.expected_rows).max(1) as f32;
        let along = match self.face {
            Face::Pie => h,
            // KDE's compact bar face: largeSpacing per bar plus a quarter of
            // that between bars (118 px for 12 cores).
            Face::Bar => LARGE * n + LARGE * 0.25 * (n - 1.0),
            Face::HorizontalBars => h * 2.0,
            // CompactSensorFace: the golden ratio of the height, at most 128.
            Face::Line => (h * 1.618).min(128.0).round(),
            Face::Text => 4.0 * h,
        };
        if v.horizontal() {
            Size::new(along, h)
        } else {
            Size::new(h, along)
        }
    }

    fn compact(&self, v: &ViewCx) -> Element<Msg> {
        let size = self.compact_size(v);
        let p = v.palette;
        let text = color(p.text);
        let track = color(p.window).lerp(text, 0.1);
        let colors = self.row_colors(p);
        let font_px = pt_to_px(p.font_size);
        let painted = match self.face {
            Face::Pie => {
                let arcs = self.fractions(&colors);
                let center = self
                    .total_values
                    .first()
                    .map(|(id, v)| format::value(*v, unit(id)))
                    .unwrap_or_default();
                let inner = size.w.min(size.h) - 2.0 * SMALL - 4.0;
                Painted::new(
                    size,
                    vec![Label::new(center, font_px).fit(inner)],
                    move |cx, s, laid| {
                        chart::pie(cx, s, SMALL, &arcs, track);
                        if let Some(l) = laid.first() {
                            chart::text_centered(cx, l, Point::new(s.w / 2.0, s.h / 2.0), text);
                        }
                    },
                )
            }
            Face::Bar | Face::HorizontalBars => {
                let bars = self.fractions(&colors);
                let horizontal = self.face == Face::HorizontalBars;
                Painted::new(size, Vec::new(), move |cx, s, _| {
                    let area = Rect::new(0.0, 0.0, s.w, s.h);
                    if horizontal {
                        horizontal_bars(cx, area, &bars, track);
                    } else {
                        chart::bars(cx, area, &bars, 1.0);
                    }
                })
            }
            Face::Line => {
                let series: Vec<(Rc<History>, Color)> = self
                    .rows
                    .iter()
                    .zip(&colors)
                    .map(|(r, &c)| (r.history.clone(), c))
                    .collect();
                Painted::new(size, Vec::new(), move |cx, s, _| {
                    let refs: Vec<(&History, Color)> =
                        series.iter().map(|(h, c)| (&**h, *c)).collect();
                    let range = chart::auto_range(refs.iter().map(|(h, _)| *h));
                    let area = Rect::new(0.0, 0.0, s.w, s.h);
                    chart::lines(cx, area, &refs, LINE_POINTS, range, true);
                })
            }
            Face::Text => {
                let line = self
                    .rows
                    .iter()
                    .map(|r| format::value(r.value, unit(&r.id)))
                    .collect::<Vec<_>>()
                    .join("  ");
                Painted::new(
                    size,
                    vec![Label::new(line, font_px).fit(size.w)],
                    move |cx, s, laid| {
                        if let Some(l) = laid.first() {
                            chart::text_centered(cx, l, Point::new(s.w / 2.0, s.h / 2.0), text);
                        }
                    },
                )
            }
        };
        Element::new(painted).width(size.w).height(size.h)
    }

    /// Each row's share of the face, with its colour.
    fn fractions(&self, colors: &[Color]) -> Vec<(f32, Color)> {
        let auto = self
            .rows
            .iter()
            .map(|r| r.value)
            .fold(0.0f64, f64::max)
            .max(f64::EPSILON);
        self.rows
            .iter()
            .zip(colors)
            .map(|(r, &c)| {
                (
                    (r.value / r.max.unwrap_or(auto).max(f64::EPSILON)) as f32,
                    c,
                )
            })
            .collect()
    }

    fn popup_chart(&self, v: &ViewCx, colors: &[Color]) -> Element<Msg> {
        let p = v.palette;
        let text = color(p.text);
        let muted = color(p.text_inactive);
        let grid = color(p.window).lerp(text, 0.2);
        let track = color(p.window).lerp(text, 0.1);
        let font_px = pt_to_px(p.font_size);
        let small_px = font_px * 0.8;
        let painted = match self.face {
            Face::Pie => {
                let arcs = self.fractions(colors);
                let (used, total) = match self.rows.first() {
                    Some(r) => (
                        format::value(r.value, unit(&r.id)),
                        r.max
                            .map(|m| format::value(m, unit(&r.id)))
                            .unwrap_or_default(),
                    ),
                    None => (String::new(), String::new()),
                };
                let labels = vec![
                    Label::new(used, font_px * 1.2).fit(96.0),
                    Label::new(total, font_px).fit(96.0),
                ];
                Painted::new(Size::new(0.0, 0.0), labels, move |cx, s, laid| {
                    chart::pie(cx, s, LARGE, &arcs, track);
                    let c = Point::new(s.w / 2.0, s.h / 2.0);
                    if let [used, total] = laid {
                        let gap = 3.0;
                        chart::text_centered(
                            cx,
                            used,
                            Point::new(c.x, c.y - gap - used.size.h / 2.0),
                            text,
                        );
                        if !total.glyphs.is_empty() {
                            let w = used.size.w.max(total.size.w);
                            cx.painter.fill(
                                Rect::new(c.x - w / 2.0, c.y.round(), w, 1.0),
                                Radii::ZERO,
                                muted,
                            );
                            chart::text_centered(
                                cx,
                                total,
                                Point::new(c.x, c.y + gap + total.size.h / 2.0),
                                muted,
                            );
                        }
                    }
                })
            }
            Face::Bar | Face::HorizontalBars | Face::Text => {
                let bars = self.fractions(colors);
                let percent = self.rows.iter().all(|r| unit(&r.id) == Unit::Percent);
                let labels = if percent {
                    (0..5)
                        .map(|i| Label::new(format!("{}%", i * 25), small_px))
                        .collect()
                } else {
                    Vec::new()
                };
                Painted::new(Size::new(0.0, 0.0), labels, move |cx, s, laid| {
                    let axis_w = laid.iter().map(|l| l.size.w).fold(0.0, f32::max);
                    let left = if axis_w > 0.0 { axis_w + SMALL } else { 0.0 };
                    let area = Rect::new(left, 0.0, s.w - left, s.h);
                    chart::grid(cx, area, 3, grid);
                    chart::axis(cx, axis_w, area, laid, muted);
                    chart::bars(cx, area, &bars, 1.0);
                })
            }
            Face::Line => {
                let series: Vec<(Rc<History>, Color)> = self
                    .rows
                    .iter()
                    .zip(colors)
                    .map(|(r, &c)| (r.history.clone(), c))
                    .collect();
                let range = chart::auto_range(series.iter().map(|(h, _)| &**h));
                let u = self.rows.first().map_or(Unit::ByteRate, |r| unit(&r.id));
                let labels = (0..5)
                    .map(|i| {
                        let v = range.0 + (range.1 - range.0) * i as f32 / 4.0;
                        Label::new(format::value(v as f64, u), small_px)
                    })
                    .collect();
                Painted::new(Size::new(0.0, 0.0), labels, move |cx, s, laid| {
                    let axis_w = laid.iter().map(|l| l.size.w).fold(0.0, f32::max);
                    let left = axis_w + SMALL;
                    let area = Rect::new(left, 0.0, s.w - left, s.h);
                    chart::grid(cx, area, 3, grid);
                    chart::axis(cx, axis_w, area, laid, muted);
                    let refs: Vec<(&History, Color)> =
                        series.iter().map(|(h, c)| (&**h, *c)).collect();
                    chart::lines(cx, area, &refs, LINE_POINTS, range, true);
                })
            }
        };
        Element::new(painted).fill()
    }

    fn legend(&self, v: &ViewCx, colors: &[Color]) -> Vec<Element<Msg>> {
        let p = v.palette;
        let text_c = color(p.text);
        let muted = color(p.text_inactive);
        // Low-priority sensors have no swatch and are drawn muted.
        let row_of = |swatch: Option<Color>, name: String, value: String| -> Element<Msg> {
            let name_c = if swatch.is_some() { text_c } else { muted };
            let swatch: Element<Msg> = match swatch {
                Some(c) => Element::new(boxed().background(c).radius(2.0)).size_px(10.0, 10.0),
                None => gap(10.0),
            };
            Element::new(
                row![
                    swatch,
                    text(name).color(name_c).no_wrap(),
                    spacer(),
                    text(value).color(name_c).no_wrap()
                ]
                .gap(6.0)
                .align(Align::Center),
            )
            .fill_width()
        };
        let mut out: Vec<Element<Msg>> = self
            .rows
            .iter()
            .zip(colors)
            .map(|(r, &c)| {
                row_of(
                    Some(c),
                    short_name(&r.id),
                    format::value(r.value, unit(&r.id)),
                )
            })
            .collect();
        out.extend(
            self.low_values
                .iter()
                .map(|(id, val)| row_of(None, short_name(id), format::value(*val, unit(id)))),
        );
        out
    }
}

impl SystemMonitor {
    /// Plasma's applet tooltip: the title, and the first total sensor as
    /// "name: value".
    fn tooltip(&self) -> Tooltip {
        let body = self
            .total_values
            .first()
            .map(|(id, v)| format!("{}: {}", full_name(id), format::value(*v, unit(id))))
            .unwrap_or_default();
        Tooltip::new(self.title.clone(), body)
    }
}

/// Whether `id` is one of the ids a `.*` pattern stands for.
fn matches_pattern(pattern: &str, id: &str) -> bool {
    match pattern.split_once(".*") {
        Some((pre, post)) => {
            id.len() > pre.len() + post.len()
                && id.starts_with(pre)
                && id.ends_with(post)
                && id[pre.len()..id.len() - post.len()]
                    .bytes()
                    .all(|b| b.is_ascii_digit())
        }
        None => pattern == id,
    }
}

/// KDE's horizontal bars face: one track per sensor with its share filled.
fn horizontal_bars(cx: &mut PaintCx, area: Rect, bars: &[(f32, Color)], track: Color) {
    let n = bars.len().max(1) as f32;
    let gap = 2.0;
    let h = ((area.h - gap * (n - 1.0)) / n).max(1.0);
    for (i, &(f, c)) in bars.iter().enumerate() {
        let y = area.y + i as f32 * (h + gap);
        let r = Radii::all(h / 2.0);
        cx.painter.fill(Rect::new(area.x, y, area.w, h), r, track);
        let w = f.clamp(0.0, 1.0) * area.w;
        if w > 0.0 {
            cx.painter.fill(Rect::new(area.x, y, w.max(h), h), r, c);
        }
    }
}

impl Widget for SystemMonitor {
    fn needs(&self) -> Option<Need> {
        let ids = self
            .sensors
            .iter()
            .chain(&self.totals)
            .chain(&self.low)
            .map(String::as_str);
        Some(Need::every(PERIOD_MS).with_ids(ids))
    }

    fn tick(&mut self, s: &Snapshot, _cx: &mut WidgetCx) {
        let mut readings: Vec<(String, f64)> = Vec::with_capacity(self.rows.len());
        for p in &self.sensors {
            if p.contains(".*") {
                for (i, v) in s.values(p).into_iter().enumerate() {
                    readings.push((p.replacen(".*", &i.to_string(), 1), v));
                }
            } else {
                readings.push((p.clone(), s.get(p).unwrap_or(0.0)));
            }
        }
        let keep_history = self.face == Face::Line;
        if self.rows.len() != readings.len()
            || self
                .rows
                .iter()
                .zip(&readings)
                .any(|(r, (id, _))| &r.id != id)
        {
            self.rows = readings
                .iter()
                .map(|(id, _)| Row {
                    id: id.clone(),
                    value: 0.0,
                    max: None,
                    history: Rc::new(History::new(if keep_history { LINE_POINTS } else { 0 })),
                })
                .collect();
        }
        for (row, (id, v)) in self.rows.iter_mut().zip(readings) {
            row.value = v;
            row.max = max_for(&id, s);
            if keep_history {
                Rc::make_mut(&mut row.history).push(v as f32);
            }
        }
        let read = |ids: &[String]| -> Vec<(String, f64)> {
            ids.iter()
                .filter_map(|id| Some((id.clone(), s.get(id)?)))
                .collect()
        };
        self.total_values = read(&self.totals);
        self.low_values = read(&self.low);
    }

    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let b = button(self.compact(v))
            .padding(SMALL)
            .on_press(v.msg(Toggle));
        let b = if v.popup_open && !self.menu {
            b.secondary()
        } else {
            b.ghost()
        };
        let el = Element::new(container(b).center())
            .fill_height()
            .tooltip(self.tooltip());
        crate::press::OtherButtons::wrap(el, Some(v.msg(OpenApp)), Some(v.msg(Menu)))
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        if msg.is::<Toggle>() {
            if self.menu {
                // The menu is open: a left click shows the chart instead.
                self.menu = false;
                cx.reopen_popup();
            } else {
                cx.toggle_popup();
            }
        } else if msg.is::<Menu>() {
            self.menu = true;
            self.reopening = true;
            cx.reopen_popup();
        } else if msg.is::<OpenApp>() {
            if self.menu {
                cx.close_popup();
            }
            open_system_monitor(cx);
        }
    }

    fn popup_closed(&mut self) {
        if !std::mem::take(&mut self.reopening) {
            self.menu = false;
        }
    }

    fn popup(&self, v: &ViewCx) -> Option<Element<Msg>> {
        if self.menu {
            return Some(system_monitor_menu(v, v.msg(OpenApp)));
        }
        let colors = self.row_colors(v.palette);
        let heading = text(self.title.clone())
            .size(pt_to_px(v.palette.font_size) * 1.2)
            .no_wrap();
        let legend = column(self.legend(v, &colors))
            .gap(1.0)
            .align(Align::Stretch);
        let body = vec![
            Element::new(heading),
            self.popup_chart(v, &colors),
            Element::new(legend).fill_width(),
        ];
        Some(Element::new(column(body).gap(SMALL).align(Align::Stretch)).fill())
    }

    /// The sizes Plasma kept for the user's popups.
    fn popup_size(&self) -> (f32, f32) {
        if self.menu {
            return MENU_SIZE;
        }
        match self.face {
            Face::Pie => (238.0, 235.0),
            Face::Bar | Face::HorizontalBars => {
                let n = self.rows.len().max(self.expected_rows) as f32;
                (228.0, (229.0 + 20.0 * n).min(640.0))
            }
            Face::Line => (204.0, 195.0),
            Face::Text => (240.0, 200.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensor_names_and_units_follow_kde() {
        assert_eq!(short_name("cpu/cpu0/usage"), "Core 1");
        assert_eq!(short_name("cpu/cpu11/usage"), "Core 12");
        assert_eq!(short_name("cpu/all/usage"), "Total");
        assert_eq!(short_name("memory/physical/used"), "Used");
        assert_eq!(short_name("memory/physical/total"), "Total");
        assert_eq!(short_name("network/all/download"), "Download");
        assert_eq!(unit("cpu/cpu3/usage"), Unit::Percent);
        assert_eq!(unit("memory/physical/usedPercent"), Unit::Percent);
        assert_eq!(unit("memory/physical/used"), Unit::Bytes);
        assert_eq!(unit("network/all/upload"), Unit::ByteRate);
        assert_eq!(unit("gpu/gpu0/temperature"), Unit::Celsius);
        assert_eq!(unit("cpu/all/averageTemperature"), Unit::Celsius);
    }

    #[test]
    fn patterns_match_their_cores_only() {
        assert!(matches_pattern("cpu/cpu.*/usage", "cpu/cpu10/usage"));
        assert!(!matches_pattern("cpu/cpu.*/usage", "cpu/all/usage"));
        assert!(!matches_pattern("cpu/cpu.*/usage", "cpu/cpu/usage"));
        assert!(matches_pattern("cpu/all/usage", "cpu/all/usage"));
    }

    #[test]
    fn colours_parse() {
        assert_eq!(
            parse_hex("#6c53a6"),
            Some(ConfigColor::rgb(0x6c, 0x53, 0xa6))
        );
        assert_eq!(parse_hex("6c53a6"), None);
        assert_eq!(parse_hex("#6c53a"), None);
    }
}

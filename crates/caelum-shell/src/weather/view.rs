//! The weather views shared by the panel widget and the tray item: the
//! panel's icon and temperature, and the popup (header, now, details,
//! forecast, footer), as the original lays them out.

use super::astro;
use super::icon;
use super::model::{POLLEN_NAMES, aurora_percent, g_scale, xray_class};
use super::radar::{self, Radar, RadarMsg};
use super::text::{self, Units, compass, condition, icon_name, wi_stem};
use super::time::{Date, Local};
use super::{Options, Status, Weather};
use crate::press::Pressable;
use crate::theme::color;
use crate::widget::{Msg, ViewCx};
use std::collections::HashSet;
use std::f32::consts::PI;
use std::rc::Rc;
use std::time::Duration;
use wisp::prelude::*;
use wisp::render::path::{LineCap, Path};

/// The popup's own messages.
#[derive(Debug)]
pub enum PopupMsg {
    Tab(Tab),
    Radar(RadarMsg),
    /// Expand or collapse a details card.
    Card(&'static str),
    /// Show or hide a forecast day's hours.
    Day(usize),
    /// Page through the open day's hours.
    Hours(isize),
    Refresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Details,
    Forecast,
    Radar,
}

/// What the popup remembers while open.
pub struct PopupState {
    pub tab: Tab,
    /// Cards toggled away from their default (sun and moon open, the rest
    /// closed).
    pub toggled: HashSet<&'static str>,
    /// The forecast day showing its hours (the first, on opening).
    pub day: Option<usize>,
    /// The page of that day's hours on show.
    pub hour_page: usize,
    /// The Radar tab (shown when the original's settings show it).
    pub radar: Radar,
    pub radar_tab: bool,
}

impl Default for PopupState {
    fn default() -> Self {
        PopupState {
            tab: Tab::Details,
            toggled: HashSet::new(),
            day: Some(0),
            hour_page: 0,
            radar: Radar::default(),
            radar_tab: false,
        }
    }
}

/// Work the host runs for the popup: a closure on a worker thread, or a
/// timer; both come back as a [`PopupMsg`].
pub enum Job {
    Spawn(Box<dyn FnOnce() -> PopupMsg + Send>),
    After(Duration, PopupMsg),
}

/// Whether the panel theme is dark (its window colour), which the radar
/// map follows until toggled.
pub fn dark_theme(config: &caelum_config::Config) -> bool {
    let c = config.theme.window;
    u32::from(c.r) * 2126 + u32::from(c.g) * 7152 + u32::from(c.b) * 722 < 128 * 10_000
}

fn jobs(radar: Vec<radar::Job>) -> Vec<Job> {
    radar
        .into_iter()
        .map(|j| match j {
            radar::Job::Spawn(f) => Job::Spawn(Box::new(move || PopupMsg::Radar(f()))),
            radar::Job::After(d, m) => Job::After(d, PopupMsg::Radar(m)),
        })
        .collect()
}

impl PopupState {
    /// The host's state: the Radar tab as the widget's settings have it.
    /// `dark_theme` is the panel theme's (the map follows it).
    pub fn new(options: &Options, dark_theme: bool) -> PopupState {
        PopupState {
            radar: Radar::new(options, dark_theme, true),
            radar_tab: Radar::enabled(options) && options.location.is_set(),
            ..PopupState::default()
        }
    }

    /// Back to the opening view (the radar keeps its tiles and choices).
    pub fn reset(&mut self) {
        self.radar.hide();
        self.tab = Tab::Details;
        self.toggled.clear();
        self.day = Some(0);
        self.hour_page = 0;
    }

    pub fn closed(&mut self) {
        self.radar.hide();
    }

    /// The popup's wall-minute tick.
    pub fn minute(&mut self, now: i64) -> Vec<Job> {
        jobs(self.radar.minute(now))
    }

    /// The original's 540 × 550, and 540 × 680 on the Radar tab.
    pub fn size(&self) -> (f32, f32) {
        if self.tab == Tab::Radar {
            (POPUP_SIZE.0, 680.0)
        } else {
            POPUP_SIZE
        }
    }

    pub fn update(&mut self, m: &PopupMsg, now: i64) -> Vec<Job> {
        match m {
            PopupMsg::Tab(t) => {
                let was = std::mem::replace(&mut self.tab, *t);
                if was == Tab::Radar && *t != Tab::Radar {
                    self.radar.hide();
                } else if was != Tab::Radar && *t == Tab::Radar {
                    return jobs(self.radar.show(now));
                }
            }
            PopupMsg::Radar(m) => return jobs(self.radar.update(m, now)),
            PopupMsg::Card(id) => {
                if !self.toggled.remove(id) {
                    self.toggled.insert(id);
                }
            }
            PopupMsg::Day(i) => {
                self.day = if self.day == Some(*i) { None } else { Some(*i) };
                self.hour_page = 0;
            }
            PopupMsg::Hours(step) => self.hour_page = self.hour_page.saturating_add_signed(*step),
            PopupMsg::Refresh => super::refresh(),
        }
        Vec::new()
    }

    fn open(&self, id: &'static str) -> bool {
        let default_open = matches!(id, "suntimes" | "moonphase");
        default_open != self.toggled.contains(id)
    }
}

/// The popup's size off the Radar tab: the original's 540 × 550.
pub const POPUP_SIZE: (f32, f32) = (540.0, 550.0);

/// The condition icon name now (symbolic for the panel).
pub fn condition_icon(w: &Weather, now: i64, symbolic: bool) -> String {
    match &w.forecast {
        Some(f) if f.current.code >= 0 => icon_name(f.current.code, w.is_night(now), symbolic),
        _ => {
            if symbolic {
                "weather-none-available-symbolic".into()
            } else {
                "weather-none-available".into()
            }
        }
    }
}

/// The temperature now, as the panel shows it (`45°`).
pub fn temperature(w: &Weather) -> String {
    w.forecast
        .as_ref()
        .map_or_else(|| "--".into(), |f| w.units.temp(f.current.temperature))
}

/// "Detroit: 36° Clear night" for tooltips.
pub fn summary(w: &Weather, now: i64) -> String {
    let Some(f) = &w.forecast else {
        return w.location.name.clone();
    };
    format!(
        "{} {}",
        temperature(w),
        condition(f.current.code, w.is_night(now))
    )
}

/// The panel widget's tooltip, as the original's `TooltipContent.qml` in
/// text mode with its default rows (`temperature;wind;humidity;pressure;
/// suntimes`): the place, when it was updated, then a row each.
pub fn tooltip(w: &Weather, now: i64) -> wisp::ui::Tooltip {
    let title = if w.location.name.is_empty() {
        "Weather".to_owned()
    } else {
        w.location.name.clone()
    };
    if w.forecast.is_none() {
        return wisp::ui::Tooltip::new(title, "");
    }
    let mut rows = Vec::new();
    let age = age_text(w.updated_at, now);
    if !age.is_empty() {
        rows.push(age);
    }
    rows.push(format!("Temperature: {}", summary(w, now)));
    for id in ["wind", "humidity", "pressure", "suntimes"] {
        rows.push(format!("{}: {}", card_meta(id).2, card_value(id, w, now)));
    }
    wisp::ui::Tooltip::new(title, rows.join("\n"))
}

/// Text drawn with a soft outline in `shadow` (the original's drop
/// shadow, radius 3, spread 0.8, in the panel's background colour).
fn shadowed(s: String, size: f32, fg: Color, shadow: Color) -> Element<Msg> {
    let mut layers: Vec<Element<Msg>> = Vec::new();
    for (r, a) in [(2.0f32, 0.3f32), (1.0, 0.8)] {
        for k in 0..8 {
            let t = k as f32 * PI / 4.0;
            let (dx, dy) = ((t.cos() * r).round(), (t.sin() * r).round());
            let pad = Insets {
                top: 2.0 + dy,
                bottom: 2.0 - dy,
                left: 2.0 + dx,
                right: 2.0 - dx,
            };
            layers.push(
                Element::new(text(s.clone()).size(size).color(shadow.with_alpha(a))).padding(pad),
            );
        }
    }
    layers.push(Element::new(text(s).size(size).color(fg)).padding(2.0));
    stack(layers).into()
}

/// The panel view: the symbolic condition icon at the panel's thickness,
/// 8 px, and the temperature at 11/24 of it with its outline.
pub fn compact(w: &Weather, v: &ViewCx, now: i64, background: Color) -> Element<Msg> {
    let fg = color(v.palette.text);
    let thick = v.thickness.max(16.0);
    let px = thick.round() as u32;
    let font = (thick * 11.0 / 24.0).round().max(8.0);
    let name = condition_icon(w, now, true);
    let icon_el: Element<Msg> = match icon::themed(&name, px) {
        Some(img) => Element::new(image(&img)).size_px(thick, thick),
        None => gap(thick),
    };
    let temp = temperature(w);
    Element::new(
        row(vec![icon_el, shadowed(temp, font, fg, background)])
            .gap(8.0 - 2.0)
            .align(Align::Center),
    )
}

// ── Popup ─────────────────────────────────────────────────────────────

struct Pal {
    text: Color,
    accent: Color,
}

fn label(s: impl Into<String>, p: &Pal) -> Element<Msg> {
    text(s.into()).color(p.text.with_alpha(0.55)).into()
}

fn value(s: impl Into<String>, p: &Pal) -> Element<Msg> {
    text(s.into()).bold().color(p.text).into()
}

/// A `wi-*` icon of the original's symbolic set in the text colour, or
/// the theme's icon of the same meaning.
fn item_icon(stem: &str, fallback: &str, px: u32, p: &Pal) -> Element<Msg> {
    let img = icon::wi("symbolic", stem, px)
        .and_then(|path| icon::raster(&path, px, Some(p.text)))
        .or_else(|| icon::themed(fallback, px));
    match img {
        Some(i) => Element::new(image(&i)).size_px(px as f32, px as f32),
        None => gap(px as f32),
    }
}

fn condition_icon_small(code: i32, night: bool, px: u32, p: &Pal) -> Element<Msg> {
    item_icon(wi_stem(code, night), &icon_name(code, night, true), px, p)
}

/// The card frame: text at 7 % over the window, a 13 % border, radius 10.
fn card(content: Element<Msg>, p: &Pal) -> Element<Msg> {
    Element::new(
        container(content)
            .padding(Insets {
                top: 0.0,
                bottom: 0.0,
                left: 10.0,
                right: 10.0,
            })
            .background(p.text.with_alpha(0.07))
            .border(1.0, p.text.with_alpha(0.13))
            .radius(10.0),
    )
    .fill_width()
}

/// Icon, "Label:", then the value right-aligned, in one 30 px row; a
/// value too long for what the label leaves ends in "…", as the
/// original elides it.
fn card_row(id: &'static str, value_text: String, p: &Pal, chevron: Option<bool>) -> Element<Msg> {
    let (stem, fallback, name) = card_meta(id);
    let value = text(value_text)
        .bold()
        .color(p.text)
        .elide()
        .align(TextAlign::End);
    let mut items = vec![
        item_icon(stem, fallback, 16, p),
        label(format!("{name}:"), p),
        Element::new(value).fill_width(),
    ];
    if let Some(open) = chevron {
        items.push(
            text(if open { "▴" } else { "▾" })
                .color(p.text.with_alpha(0.45))
                .into(),
        );
    }
    Element::new(row(items).gap(8.0).align(Align::Center))
        .height(30.0)
        .fill_width()
}

/// The original's icon stem, theme fallback and label for a card.
fn card_meta(id: &str) -> (&'static str, &'static str, &'static str) {
    match id {
        "humidity" => ("humidity", "weather-humidity", "Humidity"),
        "pressure" => ("barometer", "weather-pressure", "Pressure"),
        "wind" => ("strong-wind", "weather-windy", "Wind"),
        "dewpoint" => ("raindrop", "raindrop", "Dew Point"),
        "visibility" => ("fog", "weather-fog", "Visibility"),
        "precipsum" => ("flood", "flood", "Precipitation Sum"),
        "moonphase" => ("night-clear", "weather-clear-night", "Moon"),
        "suntimes" => ("sunrise", "weather-clear", "Sunrise/Sunset"),
        "preciprate" => ("raindrops", "weather-showers", "Precipitation"),
        "uvindex" => ("hot", "weather-clear", "UV Index"),
        "airquality" => ("smog", "weather-many-clouds", "Air Quality"),
        "pollen" => ("sandstorm", "weather-fog", "Pollen"),
        "spaceweather" => ("solar-eclipse", "solar-eclipse", "Space Weather"),
        "alerts" => ("storm-warning", "weather-storm", "Alerts"),
        "datetime" => ("time-3", "clock", "Date / Time"),
        "snowcover" => ("snowflake-cold", "weather-snow-scattered", "Snow Cover"),
        _ => ("na", "weather-none-available", "?"),
    }
}

/// The original's card order (`widgetDetailsOrder`'s default).
const CARDS: [&str; 16] = [
    "humidity",
    "pressure",
    "wind",
    "dewpoint",
    "visibility",
    "precipsum",
    "moonphase",
    "suntimes",
    "preciprate",
    "uvindex",
    "airquality",
    "pollen",
    "spaceweather",
    "alerts",
    "datetime",
    "snowcover",
];

fn expandable(id: &str, w: &Weather) -> bool {
    match id {
        "alerts" => w.alerts.len() > 1,
        "suntimes" | "moonphase" | "airquality" | "pollen" | "spaceweather" | "datetime"
        | "wind" | "pressure" => true,
        _ => false,
    }
}

fn long_date(d: Date) -> String {
    format!(
        "{}, {} {}, {}",
        d.weekday_long(),
        d.month_long(),
        d.day,
        d.year
    )
}

fn short_date(d: Date, u: Units) -> String {
    if u.h12 {
        format!("{}/{}/{:02}", d.month, d.day, d.year.rem_euclid(100))
    } else {
        format!("{:02}.{:02}.{:02}", d.day, d.month, d.year.rem_euclid(100))
    }
}

fn card_value(id: &str, w: &Weather, now: i64) -> String {
    let u = w.units;
    let Some(f) = &w.forecast else {
        return "--".into();
    };
    let c = &f.current;
    match id {
        "humidity" => {
            if c.humidity.is_nan() {
                "--".into()
            } else {
                format!("{}%", text::round_js(c.humidity))
            }
        }
        "pressure" => u.pressure(c.pressure_hpa),
        "wind" => {
            let dir = compass(c.wind_dir);
            if dir.is_empty() {
                u.wind(c.wind_kmh)
            } else {
                format!("{} {dir}", u.wind(c.wind_kmh))
            }
        }
        "dewpoint" => u.temp(c.dew_point),
        // The original shows visibility in km in every unit system.
        "visibility" => {
            if c.visibility_km.is_nan() {
                "--".into()
            } else {
                format!("{:.1} km", c.visibility_km)
            }
        }
        "precipsum" => f
            .days
            .first()
            .map_or_else(|| "--".into(), |d| u.precip_sum(d.precip_mm)),
        "preciprate" => u.precip_rate(c.precip_mm),
        "uvindex" => text::uv(c.uv),
        "airquality" => text::air_quality(w.air.as_ref()),
        "pollen" => text::pollen(w.air.as_ref()),
        "spaceweather" => text::space_weather(w.space.as_ref()),
        "alerts" => match w.primary_alert(now) {
            None => "None".into(),
            Some(a) => [&a.display_name, &a.headline]
                .into_iter()
                .find(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| "1 Alert".into()),
        },
        "datetime" => {
            let l = Local::from_unix(now, f.utc_offset);
            format!("{} {}", short_date(l.date, u), u.clock(l.minute))
        }
        "snowcover" => u.snow_depth(c.snow_depth_cm),
        "moonphase" => astro::phase_name(astro::moon_age(now)).into(),
        "suntimes" => match f.days.first().and_then(|d| Some((d.sunrise?, d.sunset?))) {
            Some((r, s)) => format!("{} / {}", u.clock(r.minute), u.clock(s.minute)),
            None => "--".into(),
        },
        _ => "--".into(),
    }
}

fn canvas_el(
    w: f32,
    h: f32,
    draw: impl Fn(&mut wisp::ui::PaintCx, Size) + 'static,
) -> Element<Msg> {
    Element::new(canvas(draw)).size_px(w, h)
}

/// The sun's path over the day with the sun at its place now.
fn sun_arc(progress: Option<f32>, fg: Color, sun: Color) -> Element<Msg> {
    canvas_el(220.0, 70.0, move |cx, s| {
        let (cx0, base, rx, ry) = (s.w / 2.0, s.h - 6.0, s.w / 2.0 - 12.0, s.h - 14.0);
        let mut arc = Path::new();
        for i in 0..=48 {
            let t = i as f32 / 48.0;
            let a = PI * (1.0 - t);
            let (x, y) = (cx0 + rx * a.cos(), base - ry * a.sin());
            if i == 0 {
                arc.move_to(x, y);
            } else {
                arc.line_to(x, y);
            }
        }
        cx.painter.path(
            &Rc::new(arc),
            Some((1.5, LineCap::Round)),
            fg.with_alpha(0.35),
        );
        let mut horizon = Path::new();
        horizon.move_to(4.0, base).line_to(s.w - 4.0, base);
        cx.painter.path(
            &Rc::new(horizon),
            Some((1.0, LineCap::Butt)),
            fg.with_alpha(0.25),
        );
        if let Some(t) = progress {
            let a = PI * (1.0 - t.clamp(0.0, 1.0));
            let (x, y) = (cx0 + rx * a.cos(), base - ry * a.sin());
            cx.painter
                .path(&Rc::new(Path::circle(Point::new(x, y), 6.0)), None, sun);
        }
    })
}

/// The Moon lit `fraction`, waxing (lit on the right) before full.
fn moon_disc(fraction: f64, waxing: bool, fg: Color) -> Element<Msg> {
    canvas_el(64.0, 64.0, move |cx, s| {
        let c = Point::new(s.w / 2.0, s.h / 2.0);
        let r = s.w.min(s.h) / 2.0 - 4.0;
        cx.painter
            .path(&Rc::new(Path::circle(c, r)), None, fg.with_alpha(0.15));
        // Lit part: a half disc on the lit side plus (or minus) a half
        // ellipse whose width follows the phase.
        let k = (1.0 - 2.0 * fraction as f32).clamp(-1.0, 1.0);
        let side = if waxing { 1.0 } else { -1.0 };
        let mut lit = Path::new();
        let steps = 32;
        for i in 0..=steps {
            let a = -PI / 2.0 + PI * i as f32 / steps as f32;
            let (x, y) = (c.x + side * r * a.cos(), c.y + r * a.sin());
            if i == 0 {
                lit.move_to(x, y);
            } else {
                lit.line_to(x, y);
            }
        }
        for i in 0..=steps {
            let a = PI / 2.0 - PI * i as f32 / steps as f32;
            lit.line_to(c.x + side * k * r * a.cos(), c.y + r * a.sin());
        }
        lit.close();
        cx.painter.path(&Rc::new(lit), None, fg.with_alpha(0.9));
    })
}

/// The wind's compass: where it blows from, with the speed.
fn compass_rose(deg: f64, fg: Color, accent: Color) -> Element<Msg> {
    canvas_el(90.0, 90.0, move |cx, s| {
        let c = Point::new(s.w / 2.0, s.h / 2.0);
        let r = s.w.min(s.h) / 2.0 - 6.0;
        cx.painter.path(
            &Rc::new(Path::circle(c, r)),
            Some((1.5, LineCap::Round)),
            fg.with_alpha(0.3),
        );
        for k in 0..16 {
            let a = k as f32 * PI / 8.0;
            let len = if k % 4 == 0 { 7.0 } else { 3.0 };
            let mut t = Path::new();
            t.move_to(c.x + (r - len) * a.sin(), c.y - (r - len) * a.cos())
                .line_to(c.x + r * a.sin(), c.y - r * a.cos());
            cx.painter
                .path(&Rc::new(t), Some((1.0, LineCap::Butt)), fg.with_alpha(0.5));
        }
        if !deg.is_nan() {
            // The arrow points downwind: from `deg` across the centre.
            let a = (deg as f32 + 180.0).to_radians();
            let (dx, dy) = (a.sin(), -a.cos());
            let tip = Point::new(c.x + dx * (r - 10.0), c.y + dy * (r - 10.0));
            let tail = Point::new(c.x - dx * (r - 10.0), c.y - dy * (r - 10.0));
            let mut shaft = Path::new();
            shaft.move_to(tail.x, tail.y).line_to(tip.x, tip.y);
            cx.painter
                .path(&Rc::new(shaft), Some((2.5, LineCap::Round)), accent);
            let (px, py) = (-dy, dx);
            let mut head = Path::new();
            head.move_to(tip.x + dx * 4.0, tip.y + dy * 4.0)
                .line_to(tip.x - dx * 6.0 + px * 6.0, tip.y - dy * 6.0 + py * 6.0)
                .line_to(tip.x - dx * 6.0 - px * 6.0, tip.y - dy * 6.0 - py * 6.0)
                .close();
            cx.painter.path(&Rc::new(head), None, accent);
        }
    })
}

/// A labelled value line inside an expanded card.
fn kv(k: impl Into<String>, val: impl Into<String>, p: &Pal) -> Element<Msg> {
    row(vec![label(k, p), spacer(), value(val, p)])
        .gap(8.0)
        .fill_width_el()
}

trait FillWidth {
    fn fill_width_el(self) -> Element<Msg>;
}

impl FillWidth for wisp::ui::widgets::Flex<Msg> {
    fn fill_width_el(self) -> Element<Msg> {
        Element::new(self).fill_width()
    }
}

fn expanded_body(id: &str, w: &Weather, now: i64, p: &Pal) -> Element<Msg> {
    let u = w.units;
    let none = || -> Element<Msg> { text("--").color(p.text.with_alpha(0.55)).into() };
    let Some(f) = &w.forecast else {
        return none();
    };
    let c = &f.current;
    match id {
        "suntimes" => {
            let Some(d) = f.days.first() else {
                return none();
            };
            let (Some(rise), Some(set)) = (d.sunrise, d.sunset) else {
                return none();
            };
            let l = Local::from_unix(now, f.utc_offset);
            let progress = (l.date == d.date && l.minute >= rise.minute && l.minute <= set.minute)
                .then(|| {
                    (l.minute - rise.minute) as f32 / (set.minute - rise.minute).max(1) as f32
                });
            let len = set.minute.saturating_sub(rise.minute);
            col![
                sun_arc(progress, p.text, Color::rgb(0xff, 0xc1, 0x07)).center(),
                row(vec![
                    value(u.clock(rise.minute), p),
                    spacer(),
                    value(u.clock(set.minute), p)
                ])
                .fill_width_el(),
                label(format!("{}h {}m of daylight", len / 60, len % 60), p).center(),
            ]
            .gap(2.0)
            .into()
        }
        "moonphase" => {
            let (fraction, phase) = astro::moon_illumination(now);
            let age = phase * astro::SYNODIC;
            row(vec![
                moon_disc(fraction, phase < 0.5, p.text),
                col![
                    value(astro::phase_name(age), p),
                    label(
                        format!("Illumination: {}%", text::round_js(fraction * 100.0)),
                        p
                    ),
                    label(format!("Age: {age:.1} days"), p),
                ]
                .gap(4.0)
                .into(),
            ])
            .gap(14.0)
            .align(Align::Center)
            .into()
        }
        "wind" => row(vec![
            compass_rose(c.wind_dir, p.text, p.accent),
            col![
                value(u.wind(c.wind_kmh), p),
                label(
                    if c.wind_dir.is_nan() {
                        "--".to_owned()
                    } else {
                        format!(
                            "From {} ({}°)",
                            compass(c.wind_dir),
                            text::round_js(c.wind_dir)
                        )
                    },
                    p
                ),
                label(
                    format!(
                        "Today's max: {}",
                        f.days
                            .first()
                            .map_or_else(|| "--".into(), |d| u.wind(d.wind_kmh))
                    ),
                    p
                ),
            ]
            .gap(4.0)
            .into(),
        ])
        .gap(14.0)
        .align(Align::Center)
        .into(),
        "pressure" => {
            // The trend over the next three hours.
            let later = f
                .hours
                .iter()
                .find(|h| h.time >= c.slot + 3 * 3600)
                .map(|h| h.pressure_hpa);
            let trend = match later {
                Some(x) if !x.is_nan() && !c.pressure_hpa.is_nan() => {
                    if x > c.pressure_hpa + 1.0 {
                        "Rising"
                    } else if x < c.pressure_hpa - 1.0 {
                        "Falling"
                    } else {
                        "Steady"
                    }
                }
                _ => "--",
            };
            col![
                kv("Now", u.pressure(c.pressure_hpa), p),
                kv("Next 3 hours", trend, p),
                kv(
                    "Today's mean",
                    f.days
                        .first()
                        .map_or_else(|| "--".into(), |d| u.pressure(d.pressure_hpa)),
                    p
                ),
            ]
            .gap(6.0)
            .into()
        }
        "airquality" => match &w.air {
            None => none(),
            Some(a) => {
                let fmt = |v: f64, unit: &str| {
                    if v.is_nan() {
                        "--".into()
                    } else {
                        format!("{v:.1} {unit}")
                    }
                };
                col![
                    value(text::air_quality(Some(a)), p),
                    kv("PM2.5", fmt(a.pm2_5, "µg/m³"), p),
                    kv("PM10", fmt(a.pm10, "µg/m³"), p),
                    kv("O₃", fmt(a.o3, "µg/m³"), p),
                    kv("NO₂", fmt(a.no2, "µg/m³"), p),
                    kv("SO₂", fmt(a.so2, "µg/m³"), p),
                    kv("CO", fmt(a.co, "mg/m³"), p),
                ]
                .gap(3.0)
                .into()
            }
        },
        "pollen" => match &w.air {
            Some(a) if a.pollen.iter().any(|v| !v.is_nan()) => {
                let rows: Vec<Element<Msg>> = a
                    .pollen
                    .iter()
                    .zip(POLLEN_NAMES)
                    .map(|(v, n)| {
                        let s = if v.is_nan() {
                            "--".to_owned()
                        } else {
                            format!("{v:.1} · {}", text::pollen_level(*v))
                        };
                        kv(n, s, p)
                    })
                    .collect();
                column(rows).gap(4.0).into()
            }
            _ => label("No pollen data for this location", p),
        },
        "spaceweather" => match &w.space {
            None => label("Loading…", p),
            Some(s) => {
                let num = |v: f64, unit: &str| {
                    if v.is_nan() {
                        "--".into()
                    } else {
                        format!("{v:.1}{unit}")
                    }
                };
                col![
                    kv(
                        "Kp index",
                        format!("{} · {}", num(s.kp, ""), g_scale(s.kp)),
                        p
                    ),
                    kv("Solar wind", num(s.solar_wind, " km/s"), p),
                    kv("Bz", num(s.bz, " nT"), p),
                    kv("X-ray flare class", xray_class(s.xray_flux), p),
                    kv(
                        "Aurora chance",
                        format!("{}%", aurora_percent(s.kp, w.location.latitude)),
                        p
                    ),
                ]
                .gap(5.0)
                .into()
            }
        },
        "alerts" => {
            let rows: Vec<Element<Msg>> = w
                .alerts
                .iter()
                .map(|a| {
                    let name = if a.display_name.is_empty() {
                        &a.headline
                    } else {
                        &a.display_name
                    };
                    kv(name.clone(), a.severity.clone(), p)
                })
                .collect();
            column(rows).gap(4.0).into()
        }
        "datetime" => {
            let l = Local::from_unix(now, f.utc_offset);
            col![
                text(u.clock(l.minute)).size(30.0).bold().color(p.text),
                label(long_date(l.date), p),
            ]
            .gap(4.0)
            .into()
        }
        _ => none(),
    }
}

fn details(
    w: &Weather,
    st: &PopupState,
    now: i64,
    p: &Pal,
    msg: &dyn Fn(PopupMsg) -> Msg,
) -> Element<Msg> {
    let build = |id: &'static str| -> Element<Msg> {
        let can_expand = expandable(id, w);
        let open = can_expand && st.open(id);
        let shown = if open {
            String::new()
        } else {
            card_value(id, w, now)
        };
        let header = card_row(id, shown, p, can_expand.then_some(open));
        let header: Element<Msg> = if can_expand {
            Pressable::wrap(header, msg(PopupMsg::Card(id)))
        } else {
            header
        };
        let body = if open {
            Element::new(
                col![
                    header,
                    expanded_body(id, w, now, p).padding(Insets {
                        top: 0.0,
                        bottom: 10.0,
                        left: 4.0,
                        right: 4.0,
                    })
                ]
                .gap(2.0),
            )
            .height(165.0)
        } else {
            header
        };
        card(body, p)
    };
    let mut rows: Vec<Element<Msg>> = Vec::new();
    for pair in CARDS.chunks(2) {
        let cells: Vec<Element<Msg>> = pair.iter().map(|id| build(id)).collect();
        rows.push(Element::new(row(cells).gap(8.0).align(Align::Start)).fill_width());
    }
    Element::new(scroll(Element::new(column(rows).gap(8.0).padding(
        Insets {
            top: 0.0,
            bottom: 4.0,
            left: 0.0,
            right: 10.0,
        },
    ))))
    .fill()
}

fn forecast(
    w: &Weather,
    st: &PopupState,
    now: i64,
    p: &Pal,
    msg: &dyn Fn(PopupMsg) -> Msg,
) -> Element<Msg> {
    let Some(f) = &w.forecast else {
        return label("No forecast data", p);
    };
    let u = w.units;
    let today = f.today(now);
    let dim = p.text.with_alpha(0.72);
    let mut rows: Vec<Element<Msg>> = Vec::new();
    for (i, d) in f.days.iter().enumerate() {
        let open = st.day == Some(i);
        let name = if d.date == today {
            "Today".to_owned()
        } else {
            d.date.weekday_long().to_owned()
        };
        let mut wind = vec![];
        if !d.wind_dir.is_nan() {
            wind.push(wind_arrow(d.wind_dir, 16.0, dim));
        }
        wind.push(text(u.wind(d.wind_kmh)).color(dim).into());
        let header = row(vec![
            text(if open { "▾" } else { "▸" })
                .color(p.text.with_alpha(0.45))
                .into(),
            Element::new(
                col![
                    text(name).bold().color(p.text),
                    text(short_date(d.date, u)).color(p.text)
                ]
                .gap(1.0),
            )
            .width(110.0),
            condition_icon_small(d.code, false, 28, p),
            Element::new(text(condition(d.code, false)).color(p.text)).fill_width(),
            row(wind).gap(2.0).align(Align::Center).into(),
            row(vec![
                text(u.temp(d.min))
                    .color(Color::rgb(0x42, 0xa5, 0xf5))
                    .into(),
                text("/").color(p.text).into(),
                text(u.temp(d.max))
                    .color(Color::rgb(0xff, 0x6e, 0x40))
                    .bold()
                    .into(),
            ])
            .gap(2.0)
            .into(),
        ])
        .gap(8.0)
        .align(Align::Center);
        let header = Element::new(header)
            .fill_width()
            .height(52.0)
            .padding(Insets {
                top: 0.0,
                bottom: 0.0,
                left: 10.0,
                right: 14.0,
            });
        let mut day: Vec<Element<Msg>> =
            vec![Pressable::wrap(header.fill_width(), msg(PopupMsg::Day(i)))];
        if open {
            day.push(hours(w, d, st.hour_page, now, p, msg));
        }
        let day = container(Element::new(column(day)).fill_width())
            .radius(8.0)
            .background(if open {
                p.text.with_alpha(0.08)
            } else {
                Color::rgba(0, 0, 0, 0)
            });
        rows.push(Element::new(day).fill_width());
    }
    Element::new(scroll(Element::new(column(rows).gap(2.0).padding(
        Insets {
            top: 0.0,
            bottom: 4.0,
            left: 0.0,
            right: 10.0,
        },
    ))))
    .fill()
}

/// A small arrow pointing where the wind blows (from `deg` across).
fn wind_arrow(deg: f64, px: f32, fg: Color) -> Element<Msg> {
    canvas_el(px, px, move |cx, s| {
        let c = Point::new(s.w / 2.0, s.h / 2.0);
        let r = s.w.min(s.h) / 2.0 - 1.0;
        let a = (deg as f32 + 180.0).to_radians();
        let (dx, dy) = (a.sin(), -a.cos());
        let (nx, ny) = (-dy, dx);
        let tip = Point::new(c.x + dx * r, c.y + dy * r);
        let mut shaft = Path::new();
        shaft
            .move_to(c.x - dx * r, c.y - dy * r)
            .line_to(tip.x, tip.y);
        cx.painter
            .path(&Rc::new(shaft), Some((1.5, LineCap::Round)), fg);
        let back = r * 0.55;
        let mut head = Path::new();
        head.move_to(tip.x, tip.y)
            .line_to(
                tip.x - dx * back + nx * back * 0.6,
                tip.y - dy * back + ny * back * 0.6,
            )
            .line_to(
                tip.x - dx * back - nx * back * 0.6,
                tip.y - dy * back - ny * back * 0.6,
            )
            .close();
        cx.painter.path(&Rc::new(head), None, fg);
    })
}

/// The original's codes that mean precipitation.
fn precipitating(code: i32) -> bool {
    (51..=67).contains(&code) || (71..=86).contains(&code) || matches!(code, 95 | 96 | 99)
}

/// The hour's chance of precipitation, at least 5 % when its code says it
/// is precipitating; the humidity when the chance is unknown.
fn chance_text(h: &super::Hour) -> String {
    if h.precip_prob.is_nan() {
        return if h.humidity.is_nan() {
            "--".into()
        } else {
            format!("{}%", text::round_js(h.humidity))
        };
    }
    let pct = text::round_js(h.precip_prob);
    format!(
        "{}%",
        if pct < 5 && precipitating(h.code) {
            5
        } else {
            pct
        }
    )
}

/// Width of the strip that holds one page of hour cards.
const STRIP: f32 = 454.0;
const HOUR_W: f32 = 100.0;
const SUN_W: f32 = 70.0;
const CARD_GAP: f32 = 6.0;

/// One day's hours as 100 × 200 cards (from the hour before now, for
/// today) with sunrise and sunset cards in place, a page at a time.
fn hours(
    w: &Weather,
    d: &super::Day,
    page: usize,
    now: i64,
    p: &Pal,
    msg: &dyn Fn(PopupMsg) -> Msg,
) -> Element<Msg> {
    let Some(f) = &w.forecast else {
        return gap(0.0);
    };
    let u = w.units;
    let from = if d.date == f.today(now) {
        Local::from_unix(now - 3600, f.utc_offset).minute
    } else {
        0
    };
    let rise = d.sunrise.map(|s| s.minute);
    let set = d.sunset.map(|s| s.minute);
    // Cards as (width, builder input): None for an hour, Some(sunrise?) for the sun.
    enum Card<'a> {
        Hour(&'a super::Hour),
        Sun(bool, u16),
    }
    let mut cards: Vec<Card> = Vec::new();
    let (mut rise_done, mut set_done) =
        (rise.is_none_or(|r| r < from), set.is_none_or(|s| s < from));
    for h in f.hours_on(d.date).filter(|h| h.local.minute >= from) {
        if let Some(r) = rise.filter(|&r| !rise_done && h.local.minute > r) {
            cards.push(Card::Sun(true, r));
            rise_done = true;
        }
        if let Some(s) = set.filter(|&s| !set_done && h.local.minute > s) {
            cards.push(Card::Sun(false, s));
            set_done = true;
        }
        cards.push(Card::Hour(h));
    }
    if cards.is_empty() {
        return label("No hourly data", p).padding(10.0);
    }
    // Pages: as many cards as fit the strip.
    let width = |c: &Card| {
        if matches!(c, Card::Sun(..)) {
            SUN_W
        } else {
            HOUR_W
        }
    };
    let mut pages: Vec<std::ops::Range<usize>> = Vec::new();
    let (mut start, mut used) = (0, 0.0);
    for (i, c) in cards.iter().enumerate() {
        let wd = width(c) + if i > start { CARD_GAP } else { 0.0 };
        if used + wd > STRIP && i > start {
            pages.push(start..i);
            start = i;
            used = width(c);
        } else {
            used += wd;
        }
    }
    pages.push(start..cards.len());
    let page = page.min(pages.len() - 1);

    let frame = |content: Element<Msg>, width: f32, alpha: f32| -> Element<Msg> {
        Element::new(
            container(content.center())
                .padding(6.0)
                .background(p.text.with_alpha(alpha))
                .border(1.0, p.text.with_alpha(0.12))
                .radius(8.0),
        )
        .size_px(width, 200.0)
    };
    let build = |c: &Card| -> Element<Msg> {
        match *c {
            Card::Sun(sunrise, minute) => frame(
                col![
                    item_icon(
                        if sunrise { "sunrise" } else { "sunset" },
                        if sunrise {
                            "weather-sunrise"
                        } else {
                            "weather-sunset"
                        },
                        32,
                        p
                    ),
                    text(u.clock(minute)).bold().color(p.text),
                ]
                .gap(6.0)
                .align(Align::Center)
                .into(),
                SUN_W,
                0.04,
            ),
            Card::Hour(h) => {
                let night = match (rise, set) {
                    (Some(r), Some(s)) => h.local.minute < r || h.local.minute >= s,
                    _ => false,
                };
                let mut wind = vec![text(u.wind(h.wind_kmh)).color(p.text).into()];
                if !h.wind_dir.is_nan() {
                    wind.push(wind_arrow(h.wind_dir, 14.0, p.text));
                }
                let mut lines = vec![
                    text(u.clock(h.local.minute)).color(p.text).into(),
                    condition_icon_small(h.code, night, 48, p),
                    text(u.temp(h.temperature)).bold().color(p.text).into(),
                    row(wind).gap(4.0).align(Align::Center).into(),
                    row(vec![
                        item_icon("umbrella", "weather-showers", 32, p),
                        text(chance_text(h)).color(p.text).into(),
                    ])
                    .gap(3.0)
                    .align(Align::Center)
                    .into(),
                ];
                // A trace amount under a dry code would contradict the icon.
                if h.precip_mm > 0.0 && precipitating(h.code) {
                    let faint = Pal {
                        text: p.text.with_alpha(0.6),
                        accent: p.accent,
                    };
                    lines.push(
                        row(vec![
                            item_icon("raindrops", "weather-showers", 32, &faint),
                            text(u.precip_rate(h.precip_mm)).color(faint.text).into(),
                        ])
                        .align(Align::Center)
                        .into(),
                    );
                }
                frame(
                    column(lines).gap(4.0).align(Align::Center).into(),
                    HOUR_W,
                    0.08,
                )
            }
        }
    };
    let strip: Vec<Element<Msg>> = cards[pages[page].clone()].iter().map(build).collect();
    let arrow = |glyph: &str, step: isize, enabled: bool| -> Element<Msg> {
        button(text(glyph.to_owned()).color(p.text.with_alpha(if enabled { 0.8 } else { 0.25 })))
            .ghost()
            .padding((0.0, 6.0))
            .on_press_maybe(enabled.then(|| msg(PopupMsg::Hours(step))))
            .into()
    };
    Element::new(
        row(vec![
            arrow("‹", -1, page > 0),
            Element::new(row(strip).gap(CARD_GAP)).width(STRIP),
            arrow("›", 1, page + 1 < pages.len()),
        ])
        .gap(4.0)
        .align(Align::Center),
    )
    .fill_width()
    .padding(Insets {
        top: 2.0,
        bottom: 8.0,
        left: 4.0,
        right: 4.0,
    })
}

fn age_text(updated: Option<i64>, now: i64) -> String {
    let Some(t) = updated else {
        return String::new();
    };
    let m = (now - t).max(0) / 60;
    let plural = |n: i64, one: &str, many: &str| {
        if n == 1 {
            format!("Updated 1 {one} ago")
        } else {
            format!("Updated {n} {many} ago")
        }
    };
    if m < 1 {
        "Updated just now".into()
    } else if m < 60 {
        plural(m, "minute", "minutes")
    } else if m < 24 * 60 {
        plural(m / 60, "hour", "hours")
    } else {
        plural(m / 1440, "day", "days")
    }
}

/// The whole popup.
pub fn popup(
    w: &Weather,
    v: &ViewCx,
    st: &PopupState,
    now: i64,
    msg: &dyn Fn(PopupMsg) -> Msg,
) -> Element<Msg> {
    let p = Pal {
        text: color(v.palette.text),
        accent: color(v.palette.accent),
    };
    let small_icon = |name: &str, px: u32| -> Element<Msg> {
        match icon::themed(name, px) {
            Some(i) => Element::new(image(&i)).size_px(px as f32, px as f32),
            None => gap(px as f32),
        }
    };
    let loading = w.status == Status::Loading;
    let mut head = vec![
        small_icon("mark-location", 13),
        Element::new(text(w.location.name.clone()).color(p.text)).fill_width(),
    ];
    if loading {
        head.push(text("Updating…").color(p.text).into());
    }
    head.push(
        button(small_icon("view-refresh", 16).center())
            .ghost()
            .padding(5.0)
            .on_press_maybe((!loading).then(|| msg(PopupMsg::Refresh)))
            .into(),
    );
    let header = Element::new(row(head).gap(4.0).align(Align::Center)).fill_width();

    let Some(f) = &w.forecast else {
        let note = match &w.status {
            Status::Failed(e) => format!("Weather unavailable: {e}"),
            _ if !w.location.is_set() => "No location set".to_owned(),
            _ => "Loading weather…".to_owned(),
        };
        return Element::new(col![header, label(note, &p).center().fill()].gap(8.0)).fill();
    };
    let u = w.units;
    let night = w.is_night(now);
    let c = &f.current;
    let today = f.days.first();
    let hero_icon: Element<Msg> = match icon::themed(&condition_icon(w, now, false), 120) {
        Some(i) => Element::new(image(&i)).size_px(120.0, 120.0),
        None => gap(120.0),
    };
    let left = Element::new(
        col![
            text(u.temp(c.temperature)).size(60.0).bold().color(p.text),
            text(condition(c.code, night)).bold().color(p.text),
            text(format!("Feels like: {}", u.temp(c.apparent))).color(p.text),
        ]
        .gap(1.0),
    )
    .width(150.0);
    let hi_lo = |name: &str, v: Option<f64>, col: Color| -> Element<Msg> {
        Element::new(
            col![
                text(name.to_owned()).color(p.text),
                text(v.map_or_else(|| "--".into(), |t| u.temp(t)))
                    .bold()
                    .color(col),
            ]
            .gap(1.0)
            .align(Align::Center),
        )
    };
    let right = Element::new(
        col![
            hi_lo("High", today.map(|d| d.max), Color::rgb(0xff, 0x6e, 0x40)),
            hi_lo("Low", today.map(|d| d.min), Color::rgb(0x42, 0xa5, 0xf5)),
        ]
        .gap(8.0)
        .align(Align::Center),
    )
    .width(150.0);
    let hero = Element::new(
        row(vec![left, hero_icon.center().fill_width(), right.center()]).align(Align::Center),
    )
    .fill_width();

    let mut tab_list = vec![(Tab::Details, "Details"), (Tab::Forecast, "Forecast")];
    if st.radar_tab {
        tab_list.push((Tab::Radar, "Radar"));
    }
    let tabs = radar::pills(
        tab_list
            .into_iter()
            .map(|(t, name)| (st.tab == t, name, msg(PopupMsg::Tab(t))))
            .collect(),
        p.text,
    );

    let body = match st.tab {
        Tab::Details => details(w, st, now, &p, msg),
        Tab::Forecast => forecast(w, st, now, &p, msg),
        Tab::Radar => radar::view(&st.radar, u, p.text, now, &|m| msg(PopupMsg::Radar(m))),
    };

    let mut foot = age_text(w.updated_at, now);
    let provider = match w.model_name {
        Some(m) => format!("Open-Meteo ({m})"),
        None => "Open-Meteo".into(),
    };
    if !foot.is_empty() {
        foot.push_str(" · ");
    }
    foot.push_str(&format!("Weather provider: {provider}"));
    if st.tab == Tab::Radar {
        foot.push_str(" · Radar: LibreWXR");
    }
    if let Status::Failed(e) = &w.status {
        foot.push_str(&format!(" · {e}"));
    }
    let footer = Element::new(text(foot).color(p.text).align(TextAlign::Center)).fill_width();

    Element::new(
        column(vec![
            header,
            gap(8.0),
            hero,
            gap(12.0),
            tabs,
            gap(10.0),
            body.fill(),
            gap(6.0),
            footer,
        ])
        .padding(Insets {
            top: 6.0,
            bottom: 0.0,
            left: 8.0,
            right: 8.0,
        }),
    )
    .fill()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::weather::model::{AirQuality, Location, SpaceWeather, parse_forecast};
    use serde_json::json;

    /// Five days of hours around now, in the fixture's time zone.
    pub(crate) fn sample() -> Weather {
        let now = crate::weather::time::now();
        let offset = -18_000;
        let today = Local::from_unix(now, offset).date;
        let days: Vec<_> = std::iter::successors(Some(today), |d| Some(d.succ()))
            .take(5)
            .collect();
        let iso: Vec<String> = days.iter().map(|d| d.iso()).collect();
        let at = |d: &str, h: u32| format!("{d}T{h:02}:00");
        let hours: Vec<String> = iso
            .iter()
            .flat_map(|d| (0..24).map(move |h| at(d, h)))
            .collect();
        let n = hours.len();
        let wave = |base: f64, amp: f64| -> Vec<f64> {
            (0..n)
                .map(|i| base + amp * ((i % 24) as f64 / 24.0 * std::f64::consts::TAU - 2.0).sin())
                .collect()
        };
        let codes = [0, 1, 2, 3, 61, 63, 71, 95];
        let slot = Local::from_unix(now - now.rem_euclid(900), offset);
        let doc = json!({
            "utc_offset_seconds": offset,
            "current": {"time": format!("{}T{:02}:{:02}", slot.date.iso(), slot.minute / 60, slot.minute % 60),
                "interval": 900, "temperature_2m": 7.2, "apparent_temperature": 4.9,
                "relative_humidity_2m": 81, "weather_code": 2, "wind_speed_10m": 6.5,
                "wind_direction_10m": 200, "pressure_msl": 1021.3, "dew_point_2m": -0.9,
                "visibility": 24140, "is_day": 1, "precipitation": 0.0, "uv_index": 1.2,
                "snow_depth": 0.0},
            "daily": {"time": iso, "weather_code": [2, 61, 3, 71, 0],
                "temperature_2m_max": [8.4, 6.0, 4.1, 1.0, 3.5],
                "temperature_2m_min": [1.2, 3.3, -0.5, -4.0, -2.1],
                "sunrise": days.iter().map(|d| format!("{}T07:58", d.iso())).collect::<Vec<_>>(),
                "sunset": days.iter().map(|d| format!("{}T17:21", d.iso())).collect::<Vec<_>>(),
                "precipitation_sum": [0.0, 5.2, 0.4, 2.0, 0.0], "snowfall_sum": [0.0, 0.0, 0.0, 1.4, 0.0],
                "precipitation_probability_max": [3, 80, 20, 60, 0],
                "wind_speed_10m_max": [12.1, 20.3, 15.0, 9.0, 7.5],
                "wind_direction_10m_dominant": [210, 190, 270, 320, 0],
                "uv_index_max": [2.6, 1.1, 1.9, 1.0, 2.2],
                "pressure_msl_mean": [1020.1, 1012.4, 1016.0, 1024.0, 1027.0],
                "visibility_mean": [24000, 9000, 18000, 6000, 24000]},
            "hourly": {"time": hours, "temperature_2m": wave(4.0, 4.0),
                "weather_code": (0..n).map(|i| codes[i / 9 % codes.len()]).collect::<Vec<_>>(),
                "wind_speed_10m": wave(10.0, 5.0), "wind_direction_10m": vec![200; n],
                "relative_humidity_2m": wave(80.0, 10.0),
                "precipitation_probability": (0..n).map(|i| (i * 7 % 100) as f64).collect::<Vec<_>>(),
                "precipitation": vec![0.0; n], "pressure_msl": wave(1018.0, 3.0),
                "visibility": vec![24000; n], "uv_index": wave(1.0, 1.0)}
        });
        Weather {
            location: Location {
                name: "Detroit".into(),
                latitude: 42.33,
                longitude: -83.05,
                ..Location::default()
            },
            units: crate::weather::Units {
                imperial: true,
                h12: true,
            },
            forecast: parse_forecast(&doc),
            updated_at: Some(now - 240),
            air: Some(AirQuality {
                slot: now,
                index: 15.0,
                pm10: 6.1,
                pm2_5: 3.2,
                no2: 9.0,
                so2: 1.1,
                o3: 52.0,
                co: 0.2,
                pollen: [f64::NAN; 6],
            }),
            space: Some(SpaceWeather {
                fetched_at: now,
                kp: 2.33,
                solar_wind: 415.0,
                bz: -1.0,
                xray_flux: 4.4e-7,
            }),
            model_name: Some("NOAA U.S."),
            ..Weather::default()
        }
    }

    #[test]
    fn the_tooltip_has_the_originals_rows() {
        let w = sample();
        let now = crate::weather::time::now();
        let t = tooltip(&w, now);
        assert_eq!(t.title, "Detroit");
        let lines: Vec<&str> = t.body.lines().collect();
        assert!(lines[0].starts_with("Updated"), "{lines:?}");
        assert!(lines[1].starts_with("Temperature: 45°"), "{lines:?}");
        for (line, label) in
            lines[2..]
                .iter()
                .zip(["Wind:", "Humidity:", "Pressure:", "Sunrise/Sunset:"])
        {
            assert!(line.starts_with(label), "{line}");
        }
        assert_eq!(
            tooltip(&Weather::default(), now).body,
            "",
            "nothing fetched yet"
        );
    }

    #[test]
    fn ages() {
        assert_eq!(age_text(Some(100), 130), "Updated just now");
        assert_eq!(age_text(Some(0), 60), "Updated 1 minute ago");
        assert_eq!(age_text(Some(0), 600), "Updated 10 minutes ago");
        assert_eq!(age_text(Some(0), 7300), "Updated 2 hours ago");
        assert_eq!(age_text(None, 10), "");
    }

    #[test]
    fn cards_toggle_from_their_defaults() {
        let mut s = PopupState::default();
        assert!(s.open("suntimes") && !s.open("wind"));
        s.update(&PopupMsg::Card("suntimes"), 0);
        s.update(&PopupMsg::Card("wind"), 0);
        assert!(!s.open("suntimes") && s.open("wind"));
        s.update(&PopupMsg::Day(0), 0);
        assert_eq!(s.day, None);
    }
}

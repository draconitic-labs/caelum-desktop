//! `clock`: the digital clock, with a calendar popup.
//!
//! As Plasma's digital clock on a thick horizontal panel: the time, and
//! the date below it in a smaller size, in the locale's short formats
//! (`5:31 PM` over `12/12/26` for en_US). Clicking it opens a month grid.
//!
//! Cost: one wakeup a minute, on the minute (`Need::every(60_000)`, aligned
//! to the wall clock by the sensor hub; minute boundaries are the same in
//! every zone with a whole-minute offset). One a second only with
//! `show_seconds`. Nothing is sampled. Ticks pause while the panel is
//! hidden or the session locked, and [`Widget::resumed`] refreshes the time
//! when they start again.
//!
//! Hovering shows Plasma's tooltip: the weekday over the long date (and
//! the time first with seconds shown), then "Middle-click to open …" when
//! a calendar application handles `text/calendar`; a middle click opens it.
//!
//! Options: `show_date` (default true), `show_seconds` (false), `use_24h`
//! (the locale's choice when absent), `date_format` (`short`, `long` or
//! `iso`; default `short`).

use crate::sensors::{Need, Snapshot};
use crate::theme::color;
use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx};
use jiff::civil::Date;
use serde::Deserialize;
use std::any::Any;
use wisp::prelude::*;
use wisp::ui::widgets::Align;

#[derive(Deserialize)]
#[serde(default)]
struct Options {
    show_date: bool,
    show_seconds: bool,
    use_24h: Option<bool>,
    date_format: DateFormat,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            show_date: true,
            show_seconds: false,
            use_24h: None,
            date_format: DateFormat::Short,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DateFormat {
    #[default]
    Short,
    Long,
    Iso,
}

/// The parts of the locale the clock uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Locale {
    h24: bool,
    /// Month before day in numeric dates (US).
    month_first: bool,
    /// Weeks start on Sunday (US, Canada, Japan and others), else Monday.
    sunday_first: bool,
}

impl Locale {
    /// From `LC_ALL`, `LC_TIME` or `LANG`, as glibc chooses.
    fn from_env() -> Locale {
        let var = ["LC_ALL", "LC_TIME", "LANG"]
            .iter()
            .filter_map(|v| std::env::var(v).ok())
            .find(|v| !v.is_empty())
            .unwrap_or_default();
        Locale::for_name(&var)
    }

    fn for_name(name: &str) -> Locale {
        let tag = name.split(['.', '@']).next().unwrap_or("");
        let territory = tag.split('_').nth(1).unwrap_or("");
        let us_style = matches!(territory, "US" | "PH" | "PR");
        let twelve_hour = matches!(
            territory,
            "US" | "CA" | "AU" | "NZ" | "IN" | "PH" | "PK" | "EG" | "SA" | "PR"
        ) || tag.is_empty()
            || tag == "C"
            || tag == "POSIX";
        let sunday = matches!(
            territory,
            "US" | "CA"
                | "JP"
                | "BR"
                | "IL"
                | "IN"
                | "MX"
                | "PH"
                | "PR"
                | "SA"
                | "ZA"
                | "KR"
                | "TW"
                | "HK"
        );
        Locale {
            h24: !twelve_hour,
            month_first: us_style || tag.is_empty(),
            sunday_first: sunday || tag.is_empty(),
        }
    }
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// The time text: `5:31 PM`, `17:31`, with `:05` seconds when asked.
fn format_time(hour: i8, minute: i8, second: Option<i8>, h24: bool) -> String {
    let secs = second.map(|s| format!(":{s:02}")).unwrap_or_default();
    if h24 {
        format!("{hour:02}:{minute:02}{secs}")
    } else {
        let h = match hour % 12 {
            0 => 12,
            h => h,
        };
        format!(
            "{h}:{minute:02}{secs} {}",
            if hour < 12 { "AM" } else { "PM" }
        )
    }
}

fn format_date(d: Date, f: DateFormat, loc: Locale) -> String {
    let (y, m, day) = (d.year(), d.month(), d.day());
    match f {
        DateFormat::Iso => format!("{y:04}-{m:02}-{day:02}"),
        DateFormat::Short if loc.month_first => format!("{m}/{day}/{:02}", y.rem_euclid(100)),
        DateFormat::Short => format!("{day:02}/{m:02}/{y:04}"),
        DateFormat::Long if loc.month_first => format!("{} {day}, {y}", MONTHS[m as usize - 1]),
        DateFormat::Long => format!("{day} {} {y}", MONTHS[m as usize - 1]),
    }
}

/// The 42 days of a month view (six weeks), starting on the week's first
/// day on or before the 1st.
fn month_grid(month: Date, sunday_first: bool) -> [Date; 42] {
    let first = month.first_of_month();
    let wd = first.weekday();
    let lead = if sunday_first {
        wd.to_sunday_zero_offset()
    } else {
        wd.to_monday_zero_offset()
    };
    let start = first - jiff::Span::new().days(i64::from(lead));
    let mut out = [start; 42];
    for (i, d) in out.iter_mut().enumerate() {
        *d = start + jiff::Span::new().days(i as i64);
    }
    out
}

/// The first of the month `delta` months from `month`'s.
fn shift_month(month: Date, delta: i32) -> Date {
    let index = i32::from(month.year()) * 12 + i32::from(month.month()) - 1 + delta;
    Date::new(
        (index.div_euclid(12)) as i16,
        (index.rem_euclid(12) + 1) as i8,
        1,
    )
    .unwrap_or(month)
}

/// Local wall-clock time for a Unix time in milliseconds.
fn local(ms: u64) -> jiff::ZonedDateTime {
    let ts =
        jiff::Timestamp::from_millisecond(ms as i64).unwrap_or_else(|_| jiff::Timestamp::now());
    ts.to_zoned_datetime(jiff::tz::TimeZone::system())
}

enum Message {
    Toggle,
    PrevMonth,
    NextMonth,
    Today,
    Select(Date),
}

pub struct Clock {
    options: Options,
    locale: Locale,
    hour: i8,
    minute: i8,
    second: i8,
    today: Date,
    /// The month the calendar shows (its first day) and the selected day.
    shown: Date,
    selected: Date,
    /// The calendar application (desktop id, name), looked up once the
    /// application index has loaded.
    calendar_app: std::cell::OnceCell<Option<(String, String)>>,
}

/// English weekday names, Monday first (jiff's `to_monday_zero_offset`).
const WEEKDAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// The application Plasma's clock opens on a middle click: the preferred
/// handler of `text/calendar`, if it lists that type itself
/// (`ApplicationIntegration::updateCalendarService`).
fn calendar_app() -> Option<(String, String)> {
    let idx = crate::apps::try_index()?;
    let id = crate::apps::default_for("text/calendar", &idx, &crate::apps::desktop_names())?;
    let e = idx.get(&id)?;
    e.mime_types
        .iter()
        .any(|m| m == "text/calendar")
        .then(|| (e.id.clone(), e.name.clone()))
}

/// The clock's tooltip (Plasma's `Tooltip.qml` with no extra time zones).
fn tooltip(today: Date, time: Option<String>, loc: Locale, calendar: Option<&str>) -> Tooltip {
    let weekday = WEEKDAYS[today.weekday().to_monday_zero_offset() as usize];
    let date = format_date(today, DateFormat::Long, loc);
    let mut body = match time {
        Some(t) => format!("{t}\n{date}"),
        None => date,
    };
    if let Some(name) = calendar {
        body.push_str(&format!("\nMiddle-click to open {name}"));
    }
    Tooltip::new(weekday, body)
}

struct OpenCalendar;

pub fn new(cx: &Context) -> Box<dyn Widget> {
    let mut locale = Locale::from_env();
    let options: Options = cx.options();
    if let Some(h24) = options.use_24h {
        locale.h24 = h24;
    }
    let mut c = Clock {
        options,
        locale,
        hour: 0,
        minute: 0,
        second: 0,
        today: Date::ZERO,
        shown: Date::ZERO,
        selected: Date::ZERO,
        calendar_app: std::cell::OnceCell::new(),
    };
    c.set_time(crate::sensors::schedule::now_ms());
    c.shown = c.today.first_of_month();
    c.selected = c.today;
    Box::new(c)
}

impl Clock {
    fn set_time(&mut self, ms: u64) {
        let now = local(ms);
        (self.hour, self.minute, self.second) = (now.hour(), now.minute(), now.second());
        let today = now.date();
        if today != self.today && self.shown.first_of_month() == self.today.first_of_month() {
            // The day changed while the calendar showed this month: follow it.
            self.shown = today.first_of_month();
            self.selected = today;
        }
        self.today = today;
    }

    fn time_text(&self) -> String {
        format_time(
            self.hour,
            self.minute,
            self.options.show_seconds.then_some(self.second),
            self.locale.h24,
        )
    }

    fn calendar(&self, v: &ViewCx) -> Element<Msg> {
        let p = v.palette;
        let fg = color(p.text);
        let muted = color(p.text_inactive);
        let accent = color(p.accent);
        let title = text(format!(
            "{} {}",
            MONTHS[self.shown.month() as usize - 1],
            self.shown.year()
        ))
        .size(crate::theme::pt_to_px(p.font_size) * 1.4)
        .color(fg);
        let nav = |icon: IconKind, m: Message| {
            button(Element::new(Icon::new(icon)))
                .ghost()
                .padding(4.0)
                .on_press(v.msg(m))
        };
        let header = row![
            title,
            spacer(),
            nav(IconKind::ChevronLeft, Message::PrevMonth),
            button("Today")
                .ghost()
                .padding((10.0, 4.0))
                .on_press(v.msg(Message::Today)),
            nav(IconKind::ChevronRight, Message::NextMonth)
        ]
        .gap(2.0)
        .align(Align::Center);

        let first = if self.locale.sunday_first { 0 } else { 1 };
        let names: Vec<Element<Msg>> = (0..7)
            .map(|i| {
                Element::new(container(text(DAYS[(first + i) % 7]).color(muted)).center())
                    .fill_width()
            })
            .collect();
        let mut rows = vec![row(names).fill_width()];
        let days = month_grid(self.shown, self.locale.sunday_first);
        for week in days.chunks(7) {
            let cells: Vec<Element<Msg>> = week
                .iter()
                .map(|&d| {
                    let in_month = d.month() == self.shown.month();
                    let label = text(d.day().to_string()).color(if d == self.today {
                        color(p.selection_text)
                    } else if in_month {
                        fg
                    } else {
                        muted
                    });
                    let mut b = button(label)
                        .padding(0.0)
                        .radius(p.corner_radius)
                        .on_press(v.msg(Message::Select(d)));
                    b = if d == self.today { b } else { b.ghost() };
                    let mut cell = container(b.fill()).padding(1.0);
                    if d == self.selected && d != self.today {
                        cell = cell.border(1.0, accent).radius(p.corner_radius);
                    }
                    Element::new(cell).fill()
                })
                .collect();
            rows.push(row(cells).align(Align::Stretch).fill());
        }
        col![header, column(rows).gap(2.0).fill()].gap(10.0).fill()
    }
}

impl Widget for Clock {
    fn needs(&self) -> Option<Need> {
        Some(Need::every(if self.options.show_seconds {
            1000
        } else {
            60_000
        }))
    }

    fn tick(&mut self, snapshot: &Snapshot, _cx: &mut WidgetCx) {
        self.set_time(snapshot.at_ms);
    }

    fn resumed(&mut self, _cx: &mut WidgetCx) {
        self.set_time(crate::sensors::schedule::now_ms());
    }

    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let fg = color(v.palette.text);
        let t = v.thickness;
        let time = text(self.time_text())
            .size((t * 0.35).round())
            .color(fg)
            .no_wrap();
        let content: Element<Msg> = if self.options.show_date {
            let date = text(format_date(
                self.today,
                self.options.date_format,
                self.locale,
            ))
            .size((t * 0.26).round())
            .color(fg)
            .no_wrap();
            col![time, date].gap(0.0).align(Align::Center).into()
        } else {
            time.into()
        };
        let b = button(content)
            .padding((8.0, 0.0))
            .on_press(v.msg(Message::Toggle));
        let b = if v.popup_open {
            b.secondary()
        } else {
            b.ghost()
        };
        if self.calendar_app.get().is_none() && crate::apps::try_index().is_some() {
            let _ = self.calendar_app.set(calendar_app());
        }
        let calendar = self.calendar_app.get().cloned().flatten();
        let tip = tooltip(
            self.today,
            self.options.show_seconds.then(|| self.time_text()),
            self.locale,
            calendar.as_ref().map(|(_, name)| name.as_str()),
        );
        let el = b.fill_height().tooltip(tip);
        let middle = calendar.is_some().then(|| v.msg(OpenCalendar));
        crate::press::OtherButtons::wrap(el, middle, None)
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        if msg.is::<OpenCalendar>() {
            if let Some((id, _)) = self.calendar_app.get().cloned().flatten() {
                if crate::desktop_icons::actions::dry_run() {
                    println!("caelum-shell: launch {id}");
                    return;
                }
                cx.spawn(move || {
                    let entry = crate::apps::try_index().and_then(|i| i.get(&id).cloned());
                    if let Some(e) = entry
                        && let Err(err) = crate::apps::launch(&e, &crate::apps::Launch::default())
                    {
                        eprintln!("caelum-shell: {id}: {err}");
                    }
                });
            }
            return;
        }
        let Some(m) = msg.downcast_ref::<Message>() else {
            return;
        };
        match m {
            Message::Toggle => cx.toggle_popup(),
            Message::PrevMonth => self.shown = shift_month(self.shown, -1),
            Message::NextMonth => self.shown = shift_month(self.shown, 1),
            Message::Today => {
                self.shown = self.today.first_of_month();
                self.selected = self.today;
            }
            Message::Select(d) => {
                self.selected = *d;
                self.shown = d.first_of_month();
            }
        }
    }

    fn popup(&self, v: &ViewCx) -> Option<Element<Msg>> {
        Some(self.calendar(v))
    }

    fn popup_size(&self) -> (f32, f32) {
        // The size of the user's Plasma clock popup.
        (560.0, 451.0)
    }

    fn popup_closed(&mut self) {
        self.shown = self.today.first_of_month();
        self.selected = self.today;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    #[test]
    fn the_tooltip_is_plasmas_weekday_over_the_long_date() {
        let us = Locale::for_name("en_US.UTF-8");
        let t = tooltip(date(2026, 12, 23), None, us, Some("KOrganizer View"));
        assert_eq!(t.title, "Wednesday");
        assert_eq!(
            t.body,
            "December 23, 2026\nMiddle-click to open KOrganizer View"
        );
        let t = tooltip(date(2026, 12, 27), Some("5:31:07 PM".into()), us, None);
        assert_eq!(
            (t.title.as_str(), t.body.as_str()),
            ("Sunday", "5:31:07 PM\nDecember 27, 2026")
        );
    }

    #[test]
    fn times_follow_the_locale() {
        assert_eq!(format_time(17, 5, None, false), "5:05 PM");
        assert_eq!(format_time(0, 0, None, false), "12:00 AM");
        assert_eq!(format_time(12, 30, Some(9), false), "12:30:09 PM");
        assert_eq!(format_time(7, 3, None, true), "07:03");
        let us = Locale::for_name("en_US.UTF-8");
        assert_eq!(
            us,
            Locale {
                h24: false,
                month_first: true,
                sunday_first: true
            }
        );
        let de = Locale::for_name("de_DE.UTF-8");
        assert_eq!(
            de,
            Locale {
                h24: true,
                month_first: false,
                sunday_first: false
            }
        );
        assert_eq!(
            format_date(date(2026, 12, 3), DateFormat::Short, us),
            "12/3/26"
        );
        assert_eq!(
            format_date(date(2026, 12, 3), DateFormat::Long, us),
            "December 3, 2026"
        );
        assert_eq!(
            format_date(date(2026, 12, 3), DateFormat::Short, de),
            "03/12/2026"
        );
        assert_eq!(
            format_date(date(2026, 12, 3), DateFormat::Iso, de),
            "2026-12-03"
        );
    }

    #[test]
    fn the_month_grid_starts_on_the_weeks_first_day() {
        // 1 December 2026 is a Tuesday.
        let g = month_grid(date(2026, 12, 17), true);
        assert_eq!(g[0], date(2026, 11, 29), "the Sunday before");
        assert_eq!(g[2], date(2026, 12, 1));
        assert_eq!(g[41], date(2027, 1, 9));
        assert_eq!(
            month_grid(date(2026, 12, 17), false)[0],
            date(2026, 11, 30),
            "the Monday before"
        );
        // A month starting on the week's first day starts the grid.
        assert_eq!(month_grid(date(2026, 11, 5), true)[0], date(2026, 11, 1));
    }

    #[test]
    fn months_shift_across_years() {
        assert_eq!(shift_month(date(2026, 12, 12), 1), date(2027, 1, 1));
        assert_eq!(shift_month(date(2026, 1, 31), -1), date(2025, 12, 1));
        assert_eq!(shift_month(date(2026, 3, 1), -15), date(2024, 12, 1));
    }

    #[test]
    fn a_tick_sets_the_local_time() {
        let mut c = Clock {
            options: Options::default(),
            locale: Locale::for_name("en_US"),
            hour: 0,
            minute: 0,
            second: 0,
            today: Date::ZERO,
            shown: Date::ZERO,
            selected: Date::ZERO,
            calendar_app: std::cell::OnceCell::new(),
        };
        let now = crate::sensors::schedule::now_ms();
        c.set_time(now);
        let z = local(now);
        assert_eq!(
            (c.hour, c.minute, c.today),
            (z.hour(), z.minute(), z.date())
        );
    }
}

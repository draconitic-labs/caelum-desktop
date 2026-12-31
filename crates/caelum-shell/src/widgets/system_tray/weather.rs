//! `weather`: the tray's Weather item (in place of Plasma's
//! `org.kde.plasma.weather`).
//!
//! It shows the same snapshot as the panel's weather widget (one fetch
//! thread serves both): the condition icon, a tooltip with the conditions
//! and, on click, the same popup. As Plasma's, it sits behind the arrow
//! (`PassiveStatus`, Plasma's "needs configuration") unless the tray's own
//! `weather` table names a location; the panel's weather is shown anyway.

use super::{Category, Icon, ItemContext, ItemCx, ItemView, Status, Tooltip, TrayItem};
use crate::weather::radar::RadarMsg;
use crate::weather::view::{self, Job, PopupMsg, PopupState};
use crate::weather::{self as wx, Options, Update, Weather, time};
use crate::widget::Msg;
use std::any::Any;
use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;
use wisp::prelude::*;

pub fn new(cx: &ItemContext) -> Box<dyn TrayItem> {
    let own = cx
        .widget
        .options
        .get("weather")
        .cloned()
        .and_then(|v| v.try_into::<Options>().ok())
        .filter(|o| o.location.is_set());
    let configured = own.is_some();
    let options = own.unwrap_or_else(|| Options::from_config(cx.config));
    Box::new(WeatherItem {
        popup: PopupState::new(&options, view::dark_theme(cx.config)),
        options,
        configured,
        weather: Arc::default(),
        open: false,
        drawn: Cell::new(0),
    })
}

struct WeatherItem {
    options: Options,
    /// The tray's own entry names a location.
    configured: bool,
    weather: Arc<Weather>,
    popup: PopupState,
    open: bool,
    /// When the popup was last drawn: the tray can swap another item's
    /// popup in without closing ours, and the minute tick stops then.
    drawn: Cell<i64>,
}

/// The popup's wall-clock minute.
struct Minute;

fn to_next_minute() -> Duration {
    Duration::from_millis((60_000 - time::now_ms().rem_euclid(60_000)) as u64 + 5)
}

fn run(jobs: Vec<Job>, cx: &mut ItemCx) {
    for j in jobs {
        match j {
            Job::Spawn(f) => cx.spawn(f),
            Job::After(d, m) => cx.after(d, m),
        }
    }
}

impl TrayItem for WeatherItem {
    fn title(&self) -> String {
        "Weather".into()
    }

    /// The condition's symbolic icon (the shared lookup does KDE's
    /// dash-shortened fallback).
    fn icon(&self) -> Icon {
        Icon::name(view::condition_icon(&self.weather, time::now(), true))
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    fn status(&self) -> Status {
        if self.configured {
            Status::Active
        } else {
            Status::Passive
        }
    }

    fn tooltip(&self) -> Option<Tooltip> {
        let w = &self.weather;
        let title = if w.location.name.is_empty() {
            "Weather".to_owned()
        } else {
            w.location.name.clone()
        };
        Some(Tooltip {
            title,
            text: view::summary(w, time::now()),
        })
    }

    fn init(&mut self, cx: &mut ItemCx) {
        let proxy = cx.proxy();
        wx::subscribe(&self.options, Box::new(move |u| proxy.send(u)));
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        if let Some(Update(w)) = msg.downcast_ref::<Update>() {
            self.weather = w.clone();
        } else if let Some(m) = msg.downcast_ref::<PopupMsg>() {
            // The tray can show another item's popup without closing ours;
            // an animation tick finds it undrawn and stops.
            if matches!(m, PopupMsg::Radar(RadarMsg::Tick(_))) && time::now() - self.drawn.get() > 2
            {
                self.popup.closed();
                return;
            }
            let jobs = self.popup.update(m, time::now());
            run(jobs, cx);
        } else if msg.is::<Minute>() && self.open {
            if time::now() - self.drawn.get() <= 70 {
                cx.after(to_next_minute(), Minute);
                run(self.popup.minute(time::now()), cx);
            } else {
                self.open = false;
                self.popup.closed();
            }
        }
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        if !self.open {
            self.open = true;
            self.popup.reset();
            wx::want_details();
            cx.after(to_next_minute(), Minute);
        }
        cx.toggle_popup();
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        let msg = |m: PopupMsg| v.msg(m);
        self.drawn.set(time::now());
        Some(view::popup(
            &self.weather,
            v,
            &self.popup,
            time::now(),
            &msg,
        ))
    }

    /// The Radar tab's height throughout: the tray ignores an item's
    /// open request while its popup is shown, so the size never changes.
    fn popup_size(&self) -> Option<(f32, f32)> {
        Some(if self.popup.radar_tab {
            (view::POPUP_SIZE.0, 680.0)
        } else {
            view::POPUP_SIZE
        })
    }

    fn popup_closed(&mut self) {
        self.open = false;
        self.popup.closed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::weather::view::tests::sample;

    #[test]
    fn icon_and_tooltip_follow_the_snapshot() {
        let mut item = WeatherItem {
            options: Options::default(),
            configured: false,
            weather: Arc::default(),
            popup: PopupState::default(),
            open: false,
            drawn: Cell::new(0),
        };
        assert_eq!(
            item.status(),
            Status::Passive,
            "no location: behind the arrow"
        );
        item.weather = Arc::new(sample());
        assert_eq!(
            item.status(),
            Status::Passive,
            "the panel's weather alone keeps it behind the arrow"
        );
        let Icon::Name(name) = item.icon() else {
            panic!("a themed icon")
        };
        assert!(name.starts_with("weather-"), "{name}");
        let t = item.tooltip().unwrap();
        assert_eq!(t.title, "Detroit");
        assert!(
            t.text.contains("45°") && t.text.contains("Partly cloudy"),
            "{}",
            t.text
        );
    }
}

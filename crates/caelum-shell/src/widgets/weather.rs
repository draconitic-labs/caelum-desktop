//! `weather`: the condition icon and temperature for the configured
//! `location`, with the forecast popup.
//!
//! Every view reads one snapshot from `crate::weather`'s fetch thread, so
//! the panel redraws only when a fetch changes something. While the popup
//! is open it also redraws on each wall-clock minute, for its "Updated N
//! minutes ago" line and the date and time card.

use crate::theme::color;
use crate::weather::view::{self, Job, PopupMsg, PopupState};
use crate::weather::{self as wx, Options, Update, Weather, time};
use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx};
use std::any::Any;
use std::sync::Arc;
use std::time::Duration;
use wisp::prelude::*;

struct WeatherWidget {
    options: Options,
    weather: Arc<Weather>,
    popup: PopupState,
    open: bool,
    /// A resize reopens the popup, and the shell reports that as a close.
    reopening: bool,
}

/// The widget's own messages.
enum Message {
    Clicked,
    /// The popup's wall-clock minute.
    Minute,
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    Box::new(WeatherWidget {
        popup: PopupState::new(
            &Options::from_widget(cx.widget),
            view::dark_theme(cx.config),
        ),
        options: Options::from_widget(cx.widget),
        weather: Arc::default(),
        open: false,
        reopening: false,
    })
}

/// Milliseconds to the next wall-clock minute.
fn to_next_minute() -> Duration {
    let ms = time::now_ms();
    Duration::from_millis((60_000 - ms.rem_euclid(60_000)) as u64 + 5)
}

fn run(jobs: Vec<Job>, cx: &mut WidgetCx) {
    for j in jobs {
        match j {
            Job::Spawn(f) => cx.spawn(f),
            Job::After(d, m) => cx.after(d, m),
        }
    }
}

impl Widget for WeatherWidget {
    fn init(&mut self, cx: &mut WidgetCx) {
        let proxy = cx.proxy();
        wx::subscribe(&self.options, Box::new(move |u| proxy.send(u)));
    }

    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let content = view::compact(&self.weather, v, time::now(), color(v.palette.window));
        button(content)
            .ghost()
            .padding((0.0, 4.0))
            .on_press(v.msg(Message::Clicked))
            .tooltip(view::tooltip(&self.weather, time::now()))
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        if let Some(Update(w)) = msg.downcast_ref::<Update>() {
            self.weather = w.clone();
        } else if let Some(m) = msg.downcast_ref::<PopupMsg>() {
            let size = self.popup.size();
            let jobs = self.popup.update(m, time::now());
            run(jobs, cx);
            if self.open && self.popup.size() != size {
                self.reopening = true;
                cx.reopen_popup();
            }
        } else if let Some(m) = msg.downcast_ref::<Message>() {
            match m {
                Message::Clicked => {
                    if !self.open {
                        self.open = true;
                        self.popup.reset();
                        wx::want_details();
                        cx.after(to_next_minute(), Message::Minute);
                    }
                    cx.toggle_popup();
                }
                Message::Minute if self.open => {
                    cx.after(to_next_minute(), Message::Minute);
                    run(self.popup.minute(time::now()), cx);
                }
                Message::Minute => {}
            }
        }
    }

    fn popup(&self, v: &ViewCx) -> Option<Element<Msg>> {
        let msg = |m: PopupMsg| v.msg(m);
        Some(view::popup(
            &self.weather,
            v,
            &self.popup,
            time::now(),
            &msg,
        ))
    }

    fn popup_size(&self) -> (f32, f32) {
        self.popup.size()
    }

    fn popup_closed(&mut self) {
        if std::mem::take(&mut self.reopening) {
            return;
        }
        self.open = false;
        self.popup.closed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Shell;
    use crate::weather::radar::{Camera, Index, Loaded, RadarMsg, Source, TileKey};
    use crate::weather::view::Tab;
    use crate::weather::view::tests::sample;
    use caelum_config::{Config, Panel, WidgetConfig};
    use wisp::ui::access::Role;
    use wisp::{Headless, Point};

    /// The panel with a weather widget that has no location, so no fetch
    /// thread starts; the test hands it a snapshot instead.
    fn shell() -> Headless<Shell> {
        let config = Config {
            panels: vec![Panel {
                thickness: 46,
                background: caelum_config::Color::rgb(0x20, 0x23, 0x26),
                widgets: vec![
                    WidgetConfig::new("spacer").with("expand", true),
                    WidgetConfig::new("weather"),
                ],
                ..Panel::default()
            }],
            ..Config::default()
        };
        Headless::without_window(Shell::new(config, None), 1.0)
    }

    /// `CAELUM_WEATHER_SHOTS=<dir>` also saves the panel and both tabs.
    #[test]
    fn panel_and_popup_render_a_snapshot() {
        let mut h = shell();
        let panel = h.app().panel_windows()[0].unwrap();
        let before = h.app().slot_rect(1).unwrap();
        h.send(Msg::Widget(1, Arc::new(Update(Arc::new(sample())))));
        let r = h.app().slot_rect(1).unwrap();
        assert!(
            r.w > before.w && r.w >= 46.0 + 8.0 + 20.0,
            "icon, gap and temperature: {r:?}"
        );
        let shots = std::env::var_os("CAELUM_WEATHER_SHOTS").map(std::path::PathBuf::from);
        let save = |h: &Headless<Shell>, w, name: &str| {
            if let Some(dir) = &shots {
                h.save_png(w, dir.join(name)).unwrap();
            }
        };
        save(&h, panel, "panel.png");

        h.click(panel, Point::new(r.x + r.w / 2.0, 23.0));
        let (slot, popup, _) = h.app().open_popup().expect("the popup opens");
        assert_eq!(slot, 1);
        let px = h.pixmap(popup).unwrap();
        assert_eq!((px.width, px.height), (540, 550));
        save(&h, popup, "details.png");

        // The tab bar sits under the header and the hero, whose height
        // follows the font (WISP_FONT_FAMILY in a Caelum session): find the
        // Forecast tab where assistive technology sees it.
        let pixels = |h: &Headless<Shell>| h.pixmap(popup).unwrap().data.clone();
        let details = pixels(&h);
        let tree = h.access_tree(popup).expect("the popup's access tree");
        let tab = tree
            .nodes
            .values()
            .find(|n| n.access.name == "Forecast")
            .map(|n| n.bounds)
            .expect("the Forecast tab is exposed");
        h.click(popup, Point::new(tab.x + tab.w / 2.0, tab.y + tab.h / 2.0));
        let forecast = pixels(&h);
        assert_ne!(details, forecast, "the Forecast tab is shown");
        save(&h, popup, "forecast.png");
        // Page through tomorrow: all 24 hours, more than one page at any
        // time of day (today's cards run from an hour ago to midnight, so
        // in the evening they fit on one page). Close today first: under its
        // open hours, tomorrow's row can lie below the visible list.
        let rows = |h: &Headless<Shell>| {
            let tree = h.access_tree(popup).expect("the popup's access tree");
            let mut days: Vec<_> = tree
                .nodes
                .values()
                .filter(|n| n.access.role == Role::Button && n.bounds.h == 52.0)
                .map(|n| n.bounds)
                .collect();
            days.sort_by(|a, b| a.y.total_cmp(&b.y));
            assert_eq!(days.len(), 5, "each day is a row to press");
            days
        };
        for day in 0..2 {
            let r = rows(&h)[day];
            h.click(popup, Point::new(r.x + r.w / 2.0, r.y + r.h / 2.0));
        }
        let days = rows(&h);
        assert!(days[1].y - days[0].y < 100.0, "today is closed: {days:?}");
        assert!(days[2].y - days[1].y > 200.0, "tomorrow is open: {days:?}");
        let tomorrow = pixels(&h);
        h.send(Msg::Widget(1, Arc::new(PopupMsg::Hours(1))));
        assert_ne!(tomorrow, pixels(&h), "the next hours are shown");
        save(&h, popup, "forecast-next.png");

        // The Radar tab grows the popup to the original's 680 and draws
        // fixture tiles (no network in tests).
        h.send(Msg::Widget(1, Arc::new(PopupMsg::Tab(Tab::Radar))));
        let (_, popup, _) = h.app().open_popup().expect("still open");
        let px = h.pixmap(popup).unwrap();
        assert_eq!((px.width, px.height), (540, 680));
        let index = crate::weather::radar::tests::index();
        h.send(Msg::Widget(
            1,
            Arc::new(PopupMsg::Radar(RadarMsg::Index(Some(index.clone())))),
        ));
        h.send(Msg::Widget(
            1,
            Arc::new(PopupMsg::Radar(RadarMsg::Tiles(fixture_tiles(&index)))),
        ));
        save(&h, popup, "radar.png");

        h.click(panel, Point::new(r.x + r.w / 2.0, 23.0));
        assert!(h.app().open_popup().is_none(), "a second click closes it");
    }

    /// One manual live run of the Radar tab at the user's location (public
    /// weather and map servers only): `CAELUM_RADAR_LIVE=1
    /// CAELUM_WEATHER_SHOTS=<dir> cargo test -p caelum-shell --lib
    /// radar_live -- --ignored`, with scratch `XDG_CACHE_HOME` and
    /// `XDG_STATE_HOME` and an unusable `DBUS_SESSION_BUS_ADDRESS`.
    #[test]
    #[ignore]
    fn radar_live() {
        let weather = WidgetConfig::new("weather").with(
            "location",
            crate::weather::model::Location {
                name: "Detroit".into(),
                latitude: 42.3314,
                longitude: -83.0458,
                altitude: 246.0,
                timezone: "America/Detroit".into(),
                country: "US".into(),
            },
        );
        let config = Config {
            panels: vec![Panel {
                thickness: 46,
                widgets: vec![WidgetConfig::new("spacer").with("expand", true), weather],
                ..Panel::default()
            }],
            ..Config::default()
        };
        let mut h = Headless::without_window(Shell::new(config, None), 1.0);
        let panel = h.app().panel_windows()[0].unwrap();
        let r = h.app().slot_rect(1).unwrap();
        h.click(panel, Point::new(r.x + r.w / 2.0, 23.0));
        h.send(Msg::Widget(1, Arc::new(PopupMsg::Tab(Tab::Radar))));
        h.send(Msg::Widget(
            1,
            Arc::new(PopupMsg::Radar(RadarMsg::Layer(
                crate::weather::radar::Layer::Both,
            ))),
        ));
        for _ in 0..60 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            h.settle();
        }
        let (_, popup, _) = h.app().open_popup().expect("open");
        if let Some(dir) = std::env::var_os("CAELUM_WEATHER_SHOTS") {
            h.save_png(popup, std::path::PathBuf::from(dir).join("radar-live.png"))
                .unwrap();
        }
    }

    /// Base tiles with a grid and radar tiles with a rain band, for the
    /// map in view at the test's location (0°, 0°).
    fn fixture_tiles(index: &Index) -> Vec<Loaded> {
        let cam = Camera::at(0.0, 0.0, 9);
        let frame = &index.past[index.past.len() - 1];
        let mut out = Vec::new();
        for (_, x, y) in cam.tiles(540.0, 520.0, 9) {
            let base: Vec<u8> = (0..256 * 256)
                .flat_map(|i| {
                    let (px, py) = (i % 256, i / 256);
                    let line = px % 64 == 0 || py % 64 == 0;
                    let v = if line { 0x3a } else { 0x22 };
                    [v, v, v + 6, 255]
                })
                .collect();
            let rain: Vec<u8> = (0..256 * 256)
                .flat_map(|i| {
                    let (px, py) = (f64::from(i % 256 + x * 256), f64::from(i / 256 + y * 256));
                    let d = ((px - 65_536.0) * 0.6 + (py - 65_536.0)).abs();
                    if d < 90.0 {
                        let a = (255.0 * (1.0 - d / 90.0)) as u8;
                        if d < 30.0 {
                            [255, 230, 0, a]
                        } else {
                            [0, 200, 90, a]
                        }
                    } else {
                        [0, 0, 0, 0]
                    }
                })
                .collect();
            for (source, rgba) in [
                (Source::Dark, base),
                (
                    Source::Radar {
                        path: frame.path.clone(),
                        scheme: 2,
                        arrows: None,
                    },
                    rain,
                ),
            ] {
                out.push(Loaded {
                    key: TileKey { source, z: 9, x, y },
                    bytes: None,
                    image: Some(Image::from_rgba(256, 256, &rgba)),
                    labels: Default::default(),
                    versatiles: false,
                });
            }
        }
        out
    }
}

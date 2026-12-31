//! Weather data shared by the panel weather widget and the tray weather
//! item: one schedule, one set of requests, one snapshot every view reads.
//!
//! The forecast is
//! fetched once per 15 min slot of Open-Meteo's `current` block, just after
//! the slot starts; air quality and space weather only when a popup shows
//! them; CAP alert documents once per id; notifications are evaluated after
//! each fetch.

pub mod astro;
pub mod cap;
pub mod clock;
pub mod fetch;
pub mod icon;
pub mod model;
pub mod notify;
pub mod radar;
pub mod sender;
pub mod service;
pub mod text;
pub mod time;
pub mod view;

pub use model::{
    AirQuality, Alert, Current, Day, Forecast, Hour, KpPeriod, Location, SpaceWeather,
};
pub use service::{Subscriber, Update, refresh, subscribe, want_details};
pub use text::Units;

use caelum_config::{Config, WidgetConfig};
use serde::Deserialize;
use std::collections::BTreeMap;

/// Everything the views show, as one immutable snapshot.
#[derive(Clone, Debug, Default)]
pub struct Weather {
    pub location: Location,
    pub units: Units,
    pub forecast: Option<Forecast>,
    /// When the forecast was fetched (Unix seconds).
    pub updated_at: Option<i64>,
    pub air: Option<AirQuality>,
    pub space: Option<SpaceWeather>,
    pub kp_forecast: Vec<KpPeriod>,
    pub alerts: Vec<Alert>,
    pub status: Status,
    /// The Open-Meteo model's issuing service for the footer ("NOAA U.S.").
    pub model_name: Option<&'static str>,
}

/// What the fetcher is doing.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Status {
    #[default]
    Idle,
    Loading,
    /// The last forecast fetch failed; the previous data stays shown.
    Failed(String),
}

impl Weather {
    /// The original's `isNightTime`: the provider's `is_day`, else from
    /// today's sunrise and sunset.
    pub fn is_night(&self, now: i64) -> bool {
        let Some(f) = &self.forecast else {
            return false;
        };
        if let Some(day) = f.current.is_day {
            return !day;
        }
        let local = time::Local::from_unix(now, f.utc_offset);
        let today = f.days.iter().find(|d| d.date == local.date);
        match today.and_then(|d| Some((d.sunrise?, d.sunset?))) {
            Some((rise, set)) => local.minute < rise.minute || local.minute >= set.minute,
            None => false,
        }
    }

    /// The highest-priority active alert, else the first.
    pub fn primary_alert(&self, now: i64) -> Option<&Alert> {
        self.alerts
            .iter()
            .filter(|a| a.active(now))
            .max_by_key(|a| a.priority())
            .or_else(|| self.alerts.first())
    }
}

/// The widget's options as the importer writes them: the location, plus
/// the Plasma widget's own settings under `plasma_config` (`General/<key>`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Options {
    pub location: Location,
    pub plasma_config: BTreeMap<String, String>,
    /// `auto` (the locale's), `metric` or `imperial`.
    pub units: Option<String>,
    /// Minutes between forecast fetches (the original's
    /// `refreshIntervalMinutes`, 5–180, default 15).
    pub refresh_minutes: Option<u32>,
    /// A CARTO Basemaps key for the radar's dark map (free, requested by a
    /// person at carto.com/basemaps/apikey); without one the dark map is
    /// OpenStreetMap's, drawn dark.
    pub carto_key: Option<String>,
}

impl Options {
    /// The first `weather` widget's options in the config (the tray item
    /// has no location of its own and shows the panel widget's).
    pub fn from_config(config: &Config) -> Options {
        config
            .panels
            .iter()
            .flat_map(|p| &p.widgets)
            .find(|w| w.kind == "weather")
            .map(Options::from_widget)
            .unwrap_or_default()
    }

    /// One widget entry's options (defaults where they do not parse).
    pub fn from_widget(widget: &WidgetConfig) -> Options {
        widget.parse().unwrap_or_else(|e| {
            eprintln!("caelum-shell: weather options: {e}; using defaults");
            Options::default()
        })
    }

    /// A Plasma setting (`General/<key>`), if the importer copied it.
    pub fn plasma(&self, key: &str) -> Option<&str> {
        self.plasma_config
            .get(&format!("General/{key}"))
            .map(String::as_str)
    }

    fn plasma_bool(&self, key: &str, default: bool) -> bool {
        self.plasma(key).map_or(default, |v| v == "true")
    }

    fn plasma_time(&self, key: &str, default: u16) -> u16 {
        self.plasma(key).and_then(parse_hhmm).unwrap_or(default)
    }

    pub fn units(&self) -> Units {
        let mut u = Units::from_env();
        let mode = self
            .units
            .clone()
            .or_else(|| self.plasma("unitsMode").map(str::to_owned))
            .unwrap_or_default();
        match mode.as_str() {
            "metric" => u.imperial = false,
            "imperial" => u.imperial = true,
            "custom" => u.imperial = self.plasma("temperatureUnit") == Some("F"),
            _ => {}
        }
        u
    }

    /// Seconds between forecast fetches, a whole number of 15 min slots.
    pub fn period(&self) -> i64 {
        let m = self
            .refresh_minutes
            .or_else(|| {
                self.plasma("refreshIntervalMinutes")
                    .and_then(|v| v.parse().ok())
            })
            .unwrap_or(15)
            .clamp(5, 180);
        // Rounded to the slot grid (900 s) so every fetch starts a slot;
        // 5 and 10 minutes still fetch once per slot (the data cannot
        // change faster).
        i64::from(m.div_ceil(15).max(1)) * 900
    }

    pub fn forecast_days(&self) -> u32 {
        self.plasma("forecastDays")
            .and_then(|v| v.parse().ok())
            .unwrap_or(5u32)
            .clamp(3, 16)
    }

    pub fn alert_server(&self) -> String {
        let u = self
            .plasma("fossAlertUrl")
            .unwrap_or("https://alerts.kde.org")
            .trim();
        let u = u.trim_end_matches('/');
        if u.is_empty() {
            "https://alerts.kde.org".into()
        } else {
            u.into()
        }
    }

    pub fn notifications(&self) -> NotifySettings {
        NotifySettings {
            alerts: self.plasma_bool("alertNotificationsEnabled", true),
            alert_yellow: self.plasma_bool("alertNotificationsYellowEnabled", true),
            alert_orange: self.plasma_bool("alertNotificationsOrangeEnabled", true),
            alert_red: self.plasma_bool("alertNotificationsRedEnabled", true),
            alert_purple: self.plasma_bool("alertNotificationsPurpleEnabled", true),
            alert_critical: self.plasma_bool("alertNotificationsCriticalEnabled", true),
            alert_repeat: self.plasma_bool("alertNotificationsRepeatEnabled", true),
            alert_types: self
                .plasma("alertNotificationsTypeSettings")
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default(),
            today: self
                .plasma_bool("notificationTodayEnabled", true)
                .then(|| self.plasma_time("notificationTodayTime", 8 * 60)),
            tomorrow: self
                .plasma_bool("notificationTomorrowEnabled", true)
                .then(|| self.plasma_time("notificationTomorrowTime", 20 * 60)),
            rain: self.plasma_bool("notificationRainEnabled", true),
            snow: self.plasma_bool("notificationSnowEnabled", true),
            uv: self
                .plasma_bool("notificationUvEnabled", true)
                .then(|| self.plasma_time("notificationUvTime", 8 * 60)),
            space: self
                .plasma_bool("notificationSpaceWeatherEnabled", true)
                .then(|| self.plasma_time("notificationSpaceWeatherTime", 8 * 60)),
        }
    }
}

/// `HH:MM` → minute of the day.
pub fn parse_hhmm(s: &str) -> Option<u16> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60 && !s.trim().ends_with(':')).then_some(h * 60 + m)
}

/// Which notifications to send, and when (minute of the local day).
#[derive(Clone, Debug, PartialEq)]
pub struct NotifySettings {
    pub alerts: bool,
    pub alert_yellow: bool,
    pub alert_orange: bool,
    pub alert_red: bool,
    pub alert_purple: bool,
    pub alert_critical: bool,
    pub alert_repeat: bool,
    /// Awareness type (1–12) → `{enabled, minutes}`.
    pub alert_types: BTreeMap<String, AlertType>,
    pub today: Option<u16>,
    pub tomorrow: Option<u16>,
    pub rain: bool,
    pub snow: bool,
    pub uv: Option<u16>,
    pub space: Option<u16>,
}

impl Default for NotifySettings {
    fn default() -> Self {
        Options::default().notifications()
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct AlertType {
    pub enabled: Option<bool>,
    pub minutes: Option<serde_json::Value>,
}

/// The Open-Meteo `models=` value for a country under the original's
/// "auto" setting (national high-resolution models), with the issuing
/// service's name for the footer.
pub fn open_meteo_model(setting: &str, country: &str) -> Option<(String, Option<&'static str>)> {
    let s = setting.trim();
    if s == "default" || s == "best_match" {
        return None;
    }
    if !s.is_empty() && s != "auto" {
        return Some((s.to_owned(), model_name(s)));
    }
    let id = match country.to_ascii_uppercase().as_str() {
        "DE" | "AT" | "PL" | "CZ" | "BE" | "LU" => "dwd_icon_seamless",
        "FR" => "meteofrance_seamless",
        "GB" | "IE" => "ukmo_seamless",
        "US" => "gfs_seamless",
        "CH" | "LI" => "meteoswiss_icon_seamless",
        "NO" | "SE" | "FI" => "metno_seamless",
        "CA" => "gem_seamless",
        "CN" => "cma_grapes_global",
        "JP" => "jma_seamless",
        "NL" => "knmi_seamless",
        "DK" => "dmi_seamless",
        "IT" => "italia_meteo_arpae_icon_2i",
        _ => return None,
    };
    Some((id.to_owned(), model_name(id)))
}

fn model_name(id: &str) -> Option<&'static str> {
    Some(match id {
        "dwd_icon_seamless" => "DWD",
        "meteofrance_seamless" => "Météo-France",
        "ukmo_seamless" => "UK Met Office",
        "gfs_seamless" => "NOAA U.S.",
        "meteoswiss_icon_seamless" => "MeteoSwiss",
        "metno_seamless" => "MET Norway",
        "gem_seamless" => "GEM Canada",
        "cma_grapes_global" => "CMA",
        "jma_seamless" => "JMA",
        "knmi_seamless" => "KNMI Nederlands",
        "dmi_seamless" => "DMI Danmark",
        "italia_meteo_arpae_icon_2i" => "ItaliaMeteo",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Options {
        let toml = r#"
            kind = "weather"
            plasma_plugin = "org.kde.plasma.advanced-weather-widget"
            [location]
            altitude = 183.0
            country = "US"
            latitude = 42.3314
            longitude = -83.0458
            name = "Detroit, United States"
            timezone = "America/Detroit"
            [plasma_config]
            "General/librewxrLayer" = "both"
            "General/notificationUvLastValue" = "2.6"
        "#;
        let w: caelum_config::WidgetConfig = toml::from_str(toml).unwrap();
        w.parse().unwrap()
    }

    #[test]
    fn options_resolve() {
        let o = sample();
        assert!(o.location.is_set());
        assert_eq!(o.location.name, "Detroit, United States");
        assert_eq!(o.period(), 900);
        assert_eq!(o.forecast_days(), 5);
        assert_eq!(o.alert_server(), "https://alerts.kde.org");
        let n = o.notifications();
        assert_eq!(n.today, Some(480));
        assert_eq!(n.tomorrow, Some(1200));
        assert!(n.rain && n.alerts && n.alert_repeat);
        let (model, name) = open_meteo_model("auto", &o.location.country).unwrap();
        assert_eq!((model.as_str(), name), ("gfs_seamless", Some("NOAA U.S.")));
        assert_eq!(parse_hhmm("08:00"), Some(480));
        assert_eq!(parse_hhmm("8:5"), Some(485));
        assert_eq!(parse_hhmm("24:00"), None);
    }

    #[test]
    fn refresh_rounds_to_slots() {
        let mut o = Options::default();
        for (m, p) in [
            (5, 900),
            (15, 900),
            (16, 1800),
            (30, 1800),
            (180, 10_800),
            (999, 10_800),
        ] {
            o.refresh_minutes = Some(m);
            assert_eq!(o.period(), p, "{m} min");
        }
    }
}

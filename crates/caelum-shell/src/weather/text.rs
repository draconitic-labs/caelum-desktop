//! Words and numbers as the original shows them: condition names, icon
//! names, and values in the locale's units.

use super::model::{AirQuality, POLLEN_NAMES, SpaceWeather, g_scale};

/// The original's "kde" units mode: imperial where the locale's
/// measurement system is (US, Liberia, Myanmar), and the clock style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Units {
    pub imperial: bool,
    pub h12: bool,
}

impl Default for Units {
    fn default() -> Self {
        Units::from_env()
    }
}

impl Units {
    /// From `LC_ALL`, then `LC_MEASUREMENT` / `LC_TIME`, then `LANG`.
    pub fn from_env() -> Units {
        let var = |names: &[&str]| {
            names
                .iter()
                .filter_map(|n| std::env::var(n).ok())
                .find(|v| !v.is_empty())
                .unwrap_or_default()
        };
        Units::from_locales(
            &var(&["LC_ALL", "LC_MEASUREMENT", "LANG"]),
            &var(&["LC_ALL", "LC_TIME", "LANG"]),
        )
    }

    pub fn from_locales(measurement: &str, time: &str) -> Units {
        let country = |l: &str| {
            l.split(['.', '@'])
                .next()
                .and_then(|l| l.split('_').nth(1))
                .unwrap_or("")
                .to_ascii_uppercase()
        };
        let m = country(measurement);
        let t = country(time);
        Units {
            imperial: matches!(m.as_str(), "US" | "LR" | "MM"),
            // Locales whose short time format is 12-hour (Qt/CLDR "h:mm a").
            h12: matches!(
                t.as_str(),
                "US" | "CA" | "AU" | "NZ" | "PH" | "IN" | "PK" | "EG" | "SA" | "MX" | "CO" | "KR"
            ),
        }
    }

    /// `45°` (rounded, no unit letter: the user's `roundValues`,
    /// `showTempUnit=false`).
    pub fn temp(self, celsius: f64) -> String {
        if celsius.is_nan() {
            return "--".into();
        }
        let v = if self.imperial {
            celsius * 9.0 / 5.0 + 32.0
        } else {
            celsius
        };
        format!("{}°", round_js(v))
    }

    pub fn wind(self, kmh: f64) -> String {
        if kmh.is_nan() {
            return "--".into();
        }
        if self.imperial {
            format!("{:.1} mph", kmh * 0.621371)
        } else {
            format!("{} km/h", round_js(kmh))
        }
    }

    pub fn pressure(self, hpa: f64) -> String {
        if hpa.is_nan() {
            return "--".into();
        }
        if self.imperial {
            format!("{:.2} inHg", hpa * 0.02953)
        } else {
            format!("{} hPa", round_js(hpa))
        }
    }

    /// Precipitation rate.
    pub fn precip_rate(self, mmh: f64) -> String {
        if mmh.is_nan() {
            "--".into()
        } else if self.imperial {
            format!("{:.2} in/h", mmh / 25.4)
        } else {
            format!("{mmh:.1} mm/h")
        }
    }

    /// Precipitation amount.
    pub fn precip_sum(self, mm: f64) -> String {
        if mm.is_nan() {
            "--".into()
        } else if self.imperial {
            format!("{:.2} in", mm / 25.4)
        } else {
            format!("{mm:.1} mm")
        }
    }

    pub fn snow_depth(self, cm: f64) -> String {
        if cm.is_nan() {
            "--".into()
        } else if self.imperial {
            format!("{:.1} in", cm / 2.54)
        } else {
            format!("{cm:.1} cm")
        }
    }

    pub fn distance(self, km: f64) -> String {
        if km.is_nan() {
            "--".into()
        } else if self.imperial {
            format!("{:.1} mi", km * 0.621371)
        } else {
            format!("{km:.1} km")
        }
    }

    pub fn clock(self, minute: u16) -> String {
        super::time::clock(minute, self.h12)
    }
}

/// JavaScript's `Math.round` (halves toward +∞), so values match the
/// original exactly at .5.
pub fn round_js(v: f64) -> i64 {
    (v + 0.5).floor() as i64
}

/// The WMO code's description (Open-Meteo's table, the original's words).
pub fn condition(code: i32, night: bool) -> &'static str {
    match code {
        0 if night => "Clear night",
        0 => "Clear sky",
        1 => "Mainly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 => "Fog",
        48 => "Rime fog",
        51 => "Light drizzle",
        53 => "Drizzle",
        55 => "Heavy drizzle",
        56 => "Light freezing drizzle",
        57 => "Freezing drizzle",
        61 => "Light rain",
        63 => "Rain",
        65 => "Heavy rain",
        66 => "Light freezing rain",
        67 => "Freezing rain",
        71 => "Light snow",
        73 => "Snow",
        75 => "Heavy snow",
        77 => "Snow grains",
        80 => "Light showers",
        81 => "Showers",
        82 => "Heavy showers",
        85 => "Light snow showers",
        86 => "Snow showers",
        95 => "Thunderstorm",
        96 => "Thunderstorm with hail",
        99 => "Heavy thunderstorm with hail",
        _ => "Partly cloudy",
    }
}

/// The freedesktop/Breeze icon name for a WMO code (`-symbolic` variant on
/// request), as the original maps them.
pub fn icon_name(code: i32, night: bool, symbolic: bool) -> String {
    let d = if night { "night" } else { "day" };
    let base = match code {
        c if c < 0 => return "weather-none-available".into(),
        0 => (if night {
            "weather-clear-night"
        } else {
            "weather-clear"
        })
        .to_owned(),
        1 => (if night {
            "weather-few-clouds-night"
        } else {
            "weather-few-clouds"
        })
        .to_owned(),
        2 => format!("weather-clouds-{d}"),
        3 => "weather-many-clouds".to_owned(),
        45 | 48 => "weather-fog".to_owned(),
        51 | 53 | 55 | 61 | 80 => format!("weather-showers-scattered-{d}"),
        56 | 66 => format!("weather-freezing-scattered-rain-{d}"),
        57 | 67 => format!("weather-freezing-rain-{d}"),
        63 | 65 | 81 | 82 => format!("weather-showers-{d}"),
        71 | 77 | 85 => format!("weather-snow-scattered-{d}"),
        73 | 75 | 86 => format!("weather-snow-{d}"),
        95 => format!("weather-storm-{d}"),
        96 => format!("weather-showers-scattered-storm-{d}"),
        99 => format!("weather-snow-scattered-storm-{d}"),
        _ => "weather-few-clouds-night".to_owned(),
    };
    if symbolic { base + "-symbolic" } else { base }
}

/// The weather-icons (`wi-*.svg`) stem the original uses for a code.
pub fn wi_stem(code: i32, night: bool) -> &'static str {
    let (day, nite) = if code == 0 {
        ("day-sunny", "night-clear")
    } else if code <= 2 {
        ("day-cloudy", "night-alt-partly-cloudy")
    } else if code == 3 {
        ("cloudy", "cloudy")
    } else if code <= 48 {
        ("day-fog", "night-fog")
    } else if code <= 65 {
        ("day-rain", "night-alt-rain")
    } else if code <= 75 {
        ("day-snow", "night-alt-snow")
    } else {
        ("day-thunderstorm", "night-alt-thunderstorm")
    };
    if night { nite } else { day }
}

/// 16-point compass name for a wind direction.
pub fn compass(deg: f64) -> &'static str {
    if deg.is_nan() {
        return "";
    }
    const N: [&str; 16] = [
        "N", "NNE", "NE", "ENE", "E", "ESE", "SE", "SSE", "S", "SSW", "SW", "WSW", "W", "WNW",
        "NW", "NNW",
    ];
    N[(((deg + 11.25).rem_euclid(360.0)) / 22.5) as usize % 16]
}

pub fn uv(uv: f64) -> String {
    if uv.is_nan() {
        return "--".into();
    }
    let v = (uv * 10.0).round() / 10.0;
    let level = if v <= 2.0 {
        "Low"
    } else if v <= 5.0 {
        "Moderate"
    } else if v <= 7.0 {
        "High"
    } else if v <= 10.0 {
        "Very High"
    } else {
        "Extreme"
    };
    format!("{} ({level})", js_number(v))
}

/// A number the way JavaScript prints it (`2`, `2.6`).
pub fn js_number(v: f64) -> String {
    if v == v.trunc() && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// European AQI band name and its colour marker.
pub fn aqi_band(aqi: f64) -> (&'static str, &'static str) {
    if aqi < 25.0 {
        ("Good", "🟢")
    } else if aqi < 50.0 {
        ("Fair", "🟡")
    } else if aqi < 75.0 {
        ("Moderate", "🟠")
    } else if aqi < 100.0 {
        ("Poor", "🔴")
    } else if aqi < 150.0 {
        ("Very Poor", "🟣")
    } else {
        ("Extremely Poor", "🟤")
    }
}

/// "🟢 Good · AQI: 15 | AQHI: 2".
pub fn air_quality(a: Option<&AirQuality>) -> String {
    let Some(a) = a.filter(|a| !a.index.is_nan()) else {
        return "--".into();
    };
    let aqi = a.index;
    let (label, mark) = aqi_band(aqi);
    let aqhi = if aqi <= 0.0 {
        1.0
    } else if aqi <= 25.0 {
        1.0 + aqi / 25.0 * 2.0
    } else if aqi <= 50.0 {
        4.0 + (aqi - 25.0) / 25.0 * 2.0
    } else if aqi <= 75.0 {
        7.0
    } else if aqi <= 100.0 {
        8.0 + (aqi - 75.0) / 25.0
    } else {
        10.0
    };
    format!(
        "{mark} {label} · AQI: {} | AQHI: {}",
        round_js(aqi),
        round_js(aqhi)
    )
}

pub fn pollen_level(v: f64) -> &'static str {
    if v < 2.5 {
        "Low"
    } else if v < 4.9 {
        "Moderate"
    } else if v < 7.3 {
        "High"
    } else {
        "Very High"
    }
}

/// The strongest pollen: "Ragweed · Low".
pub fn pollen(a: Option<&AirQuality>) -> String {
    let Some(a) = a else {
        return "--".into();
    };
    let best = a
        .pollen
        .iter()
        .enumerate()
        .filter(|(_, v)| !v.is_nan())
        .max_by(|x, y| x.1.total_cmp(y.1));
    match best {
        Some((i, v)) => format!("{} · {}", POLLEN_NAMES[i], pollen_level(*v)),
        None => "--".into(),
    }
}

/// "Kp 1.3 · G0".
pub fn space_weather(s: Option<&SpaceWeather>) -> String {
    match s.filter(|s| !s.kp.is_nan()) {
        Some(s) => format!("Kp {:.1} · {}", s.kp, g_scale(s.kp)),
        None => "--".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn us_locale_is_imperial_12h() {
        let u = Units::from_locales("en_US.UTF-8", "en_US.UTF-8");
        assert!(u.imperial && u.h12);
        assert_eq!(u.temp(2.1), "36°");
        assert_eq!(u.temp(-17.5), "1°"); // 0.5 °F, rounded half up as JavaScript does
        assert_eq!(u.wind(6.5), "4.0 mph");
        assert_eq!(u.pressure(1021.3), "30.16 inHg");
        let m = Units::from_locales("de_DE.UTF-8", "de_DE.UTF-8");
        assert!(!m.imperial && !m.h12);
        assert_eq!(m.temp(2.5), "3°");
        assert_eq!(m.temp(-2.5), "-2°");
        assert_eq!(m.wind(6.5), "7 km/h");
    }

    #[test]
    fn icons_and_words() {
        assert_eq!(icon_name(2, true, true), "weather-clouds-night-symbolic");
        assert_eq!(icon_name(0, false, false), "weather-clear");
        assert_eq!(wi_stem(63, false), "day-rain");
        assert_eq!(wi_stem(2, true), "night-alt-partly-cloudy");
        assert_eq!(condition(0, true), "Clear night");
        assert_eq!(compass(200.0), "SSW");
        assert_eq!(uv(2.6), "2.6 (Moderate)");
        assert_eq!(uv(2.0), "2 (Low)");
    }
}

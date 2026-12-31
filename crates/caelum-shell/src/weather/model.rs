//! The weather data every view reads, and parsing of the providers' JSON.
//!
//! Missing numbers are `NaN` (as in the original), so a view prints `--`
//! for them without a second representation of "absent".

use super::time::{Date, Local, parse_instant};
use serde_json::Value;

/// Where the weather is for, from the widget's config.
#[derive(Clone, Debug, PartialEq, Default, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct Location {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub altitude: f64,
    pub timezone: String,
    pub country: String,
}

impl Location {
    pub fn is_set(&self) -> bool {
        !(self.latitude == 0.0 && self.longitude == 0.0)
            && self.latitude.is_finite()
            && self.longitude.is_finite()
    }
}

/// Conditions now (Open-Meteo `current`, one 15 min slot).
#[derive(Clone, Debug, PartialEq)]
pub struct Current {
    /// Start of the slot, Unix seconds.
    pub slot: i64,
    /// Slot length in seconds (900).
    pub interval: i64,
    pub temperature: f64,
    pub apparent: f64,
    pub humidity: f64,
    pub code: i32,
    pub wind_kmh: f64,
    pub wind_dir: f64,
    pub pressure_hpa: f64,
    pub dew_point: f64,
    pub visibility_km: f64,
    /// `None` when the provider did not say.
    pub is_day: Option<bool>,
    pub precip_mm: f64,
    pub uv: f64,
    pub snow_depth_cm: f64,
}

/// One forecast day.
#[derive(Clone, Debug, PartialEq)]
pub struct Day {
    pub date: Date,
    pub max: f64,
    pub min: f64,
    pub code: i32,
    pub sunrise: Option<Local>,
    pub sunset: Option<Local>,
    pub precip_mm: f64,
    pub snow_cm: f64,
    pub precip_prob: f64,
    pub wind_kmh: f64,
    pub wind_dir: f64,
    pub uv_max: f64,
    pub pressure_hpa: f64,
    pub visibility_km: f64,
}

/// One forecast hour.
#[derive(Clone, Debug, PartialEq)]
pub struct Hour {
    pub local: Local,
    /// Unix seconds.
    pub time: i64,
    pub temperature: f64,
    pub code: i32,
    pub wind_kmh: f64,
    pub wind_dir: f64,
    pub humidity: f64,
    pub precip_prob: f64,
    pub precip_mm: f64,
    pub pressure_hpa: f64,
    pub visibility_km: f64,
    pub uv: f64,
}

/// The forecast request's answer: now, the days and the hours.
#[derive(Clone, Debug, PartialEq)]
pub struct Forecast {
    /// Seconds east of UTC at the location (from the response).
    pub utc_offset: i32,
    pub current: Current,
    pub days: Vec<Day>,
    pub hours: Vec<Hour>,
}

impl Forecast {
    /// The hours of one local date.
    pub fn hours_on(&self, date: Date) -> impl Iterator<Item = &Hour> {
        self.hours.iter().filter(move |h| h.local.date == date)
    }

    /// Today at the location, from the clock.
    pub fn today(&self, now: i64) -> Date {
        Local::from_unix(now, self.utc_offset).date
    }
}

/// European AQI and pollutants (Open-Meteo air quality, hourly).
#[derive(Clone, Debug, PartialEq)]
pub struct AirQuality {
    pub slot: i64,
    pub index: f64,
    pub pm10: f64,
    pub pm2_5: f64,
    pub no2: f64,
    pub so2: f64,
    pub o3: f64,
    /// mg/m³ (the API gives µg/m³; the original divides by 1000).
    pub co: f64,
    /// Grains/m³ for alder, birch, grass, mugwort, olive, ragweed.
    pub pollen: [f64; 6],
}

pub const POLLEN_KEYS: [&str; 6] = ["alder", "birch", "grass", "mugwort", "olive", "ragweed"];
pub const POLLEN_NAMES: [&str; 6] = ["Alder", "Birch", "Grass", "Mugwort", "Olive", "Ragweed"];

/// NOAA SWPC readings, assembled from four feeds.
#[derive(Clone, Debug, PartialEq)]
pub struct SpaceWeather {
    pub fetched_at: i64,
    pub kp: f64,
    pub solar_wind: f64,
    pub bz: f64,
    pub xray_flux: f64,
}

/// One 3-hour period of NOAA's Kp forecast.
#[derive(Clone, Debug, PartialEq)]
pub struct KpPeriod {
    pub start: i64,
    pub kp: f64,
    pub g_scale: String,
}

/// A public alert (CAP), in the shape the original's views expect.
#[derive(Clone, Debug, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Alert {
    pub headline: String,
    pub display_name: String,
    pub severity: String,
    pub description: String,
    pub event: String,
    pub area: String,
    pub color: String,
    pub awareness_type: u8,
    pub onset: String,
    pub effective: String,
    pub expires: String,
    pub instruction: String,
    pub web: String,
    pub source: String,
    pub action: String,
    pub sender_name: String,
}

impl Alert {
    pub fn onset_unix(&self) -> Option<i64> {
        (!self.onset.is_empty())
            .then(|| parse_instant(&self.onset))
            .flatten()
    }

    pub fn expires_unix(&self) -> Option<i64> {
        (!self.expires.is_empty())
            .then(|| parse_instant(&self.expires))
            .flatten()
    }

    /// Within `[onset, expires]` (open ends count as active).
    pub fn active(&self, now: i64) -> bool {
        self.onset_unix().is_none_or(|o| o <= now) && self.expires_unix().is_none_or(|e| e >= now)
    }

    /// red 3, orange 2, yellow 1, otherwise 0.
    pub fn priority(&self) -> u8 {
        color_priority(&self.color)
    }

    /// The original's identity of an alert for dismiss/postpone state:
    /// name, source, onset, expires.
    pub fn fingerprint(&self) -> String {
        let name = if self.display_name.is_empty() {
            &self.headline
        } else {
            &self.display_name
        };
        format!(
            "{}|{}|{}|{}",
            name.trim().to_lowercase(),
            self.source.trim().to_lowercase(),
            self.onset,
            self.expires
        )
    }
}

pub fn color_priority(color: &str) -> u8 {
    match color.to_ascii_lowercase().as_str() {
        "red" => 3,
        "orange" => 2,
        "yellow" => 1,
        _ => 0,
    }
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

fn at(v: &Value, key: &str, i: usize) -> f64 {
    v.get(key).and_then(|a| a.get(i)).map_or(f64::NAN, num)
}

fn code_at(v: &Value, key: &str, i: usize) -> i32 {
    v.get(key)
        .and_then(|a| a.get(i))
        .and_then(Value::as_i64)
        .map_or(-1, |c| c as i32)
}

/// Parses the combined forecast request (`current`, `daily`, `hourly`).
pub fn parse_forecast(doc: &Value) -> Option<Forecast> {
    let utc_offset = doc
        .get("utc_offset_seconds")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let c = doc.get("current")?;
    let slot = Local::parse(c.get("time")?.as_str()?)?.to_unix(utc_offset);
    let current = Current {
        slot,
        interval: c.get("interval").and_then(Value::as_i64).unwrap_or(900),
        temperature: num(c.get("temperature_2m")?),
        apparent: c.get("apparent_temperature").map_or(f64::NAN, num),
        humidity: c.get("relative_humidity_2m").map_or(f64::NAN, num),
        code: c
            .get("weather_code")
            .and_then(Value::as_i64)
            .map_or(-1, |v| v as i32),
        wind_kmh: c.get("wind_speed_10m").map_or(f64::NAN, num),
        wind_dir: c.get("wind_direction_10m").map_or(f64::NAN, num),
        pressure_hpa: c.get("pressure_msl").map_or(f64::NAN, num),
        dew_point: c.get("dew_point_2m").map_or(f64::NAN, num),
        visibility_km: c.get("visibility").map_or(f64::NAN, num) / 1000.0,
        is_day: c.get("is_day").and_then(Value::as_i64).map(|d| d != 0),
        precip_mm: c.get("precipitation").map_or(f64::NAN, num),
        uv: c.get("uv_index").map_or(f64::NAN, num),
        snow_depth_cm: c.get("snow_depth").map_or(f64::NAN, num) * 100.0,
    };
    let mut days = Vec::new();
    if let Some(d) = doc.get("daily") {
        let times = d
            .get("time")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        for (i, t) in times.iter().enumerate() {
            let Some(date) = t.as_str().and_then(Date::parse) else {
                continue;
            };
            let local = |key: &str| {
                d.get(key)
                    .and_then(|a| a.get(i))
                    .and_then(Value::as_str)
                    .and_then(Local::parse)
            };
            days.push(Day {
                date,
                max: at(d, "temperature_2m_max", i),
                min: at(d, "temperature_2m_min", i),
                code: code_at(d, "weather_code", i),
                sunrise: local("sunrise"),
                sunset: local("sunset"),
                precip_mm: at(d, "precipitation_sum", i),
                snow_cm: at(d, "snowfall_sum", i),
                precip_prob: at(d, "precipitation_probability_max", i),
                wind_kmh: at(d, "wind_speed_10m_max", i),
                wind_dir: at(d, "wind_direction_10m_dominant", i),
                uv_max: at(d, "uv_index_max", i),
                pressure_hpa: at(d, "pressure_msl_mean", i),
                visibility_km: at(d, "visibility_mean", i) / 1000.0,
            });
        }
    }
    let mut hours = Vec::new();
    if let Some(h) = doc.get("hourly") {
        let times = h
            .get("time")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        for (i, t) in times.iter().enumerate() {
            let Some(local) = t.as_str().and_then(Local::parse) else {
                continue;
            };
            hours.push(Hour {
                local,
                time: local.to_unix(utc_offset),
                temperature: at(h, "temperature_2m", i),
                code: code_at(h, "weather_code", i),
                wind_kmh: at(h, "wind_speed_10m", i),
                wind_dir: at(h, "wind_direction_10m", i),
                humidity: at(h, "relative_humidity_2m", i),
                precip_prob: at(h, "precipitation_probability", i),
                precip_mm: at(h, "precipitation", i),
                pressure_hpa: at(h, "pressure_msl", i),
                visibility_km: at(h, "visibility", i) / 1000.0,
                uv: at(h, "uv_index", i),
            });
        }
    }
    Some(Forecast {
        utc_offset,
        current,
        days,
        hours,
    })
}

/// Parses the air-quality request (`current` with the pollutants and pollen).
pub fn parse_air(doc: &Value) -> Option<AirQuality> {
    let offset = doc
        .get("utc_offset_seconds")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let c = doc.get("current")?;
    let slot = Local::parse(c.get("time")?.as_str()?)?.to_unix(offset);
    let f = |k: &str| c.get(k).map_or(f64::NAN, num);
    let mut pollen = [f64::NAN; 6];
    for (p, k) in pollen.iter_mut().zip(POLLEN_KEYS) {
        *p = f(&format!("{k}_pollen"));
    }
    Some(AirQuality {
        slot,
        index: f("european_aqi"),
        pm10: f("pm10"),
        pm2_5: f("pm2_5"),
        no2: f("nitrogen_dioxide"),
        so2: f("sulphur_dioxide"),
        o3: f("ozone"),
        co: f("carbon_monoxide") / 1000.0,
        pollen,
    })
}

/// The last valid `field` of an array of objects, as a number (SWPC feeds
/// mix numbers and numeric strings).
fn last_number(doc: &Value, field: &str, pick: impl Fn(&Value) -> bool) -> f64 {
    doc.as_array()
        .into_iter()
        .flatten()
        .rev()
        .filter(|e| pick(e))
        .find_map(|e| match e.get(field)? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        })
        .unwrap_or(f64::NAN)
}

/// `planetary_k_index_1m.json`: the last `estimated_kp`.
pub fn parse_kp_1m(doc: &Value) -> f64 {
    last_number(doc, "estimated_kp", |_| true)
}

/// `noaa-planetary-k-index.json` (the 3-hourly fallback): the last `Kp`.
pub fn parse_kp_3h(doc: &Value) -> f64 {
    last_number(doc, "Kp", |_| true)
}

/// The summary feeds are an array whose first entry is the latest.
pub fn parse_summary(doc: &Value, field: &str) -> f64 {
    let entry = doc.as_array().and_then(|a| a.first()).unwrap_or(doc);
    match entry.get(field) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

/// GOES X-ray: the last long-channel (0.1–0.8 nm) flux, else the last flux.
pub fn parse_xray(doc: &Value) -> f64 {
    let long = last_number(doc, "flux", |e| {
        e.get("energy")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("0.1"))
    });
    if long.is_nan() {
        last_number(doc, "flux", |_| true)
    } else {
        long
    }
}

/// NOAA's 3-day Kp forecast: every period with its Kp and G scale.
pub fn parse_kp_forecast(doc: &Value) -> Vec<KpPeriod> {
    let mut out: Vec<KpPeriod> = doc
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let tag = e.get("time_tag")?.as_str()?;
            let kp = match e.get("kp")? {
                Value::Number(n) => n.as_f64()?,
                Value::String(s) => s.trim().parse().ok()?,
                _ => return None,
            };
            let g_scale = e
                .get("noaa_scale")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map_or_else(|| g_scale(kp).to_owned(), str::to_owned);
            Some(KpPeriod {
                start: parse_instant(tag)?,
                kp,
                g_scale,
            })
        })
        .collect();
    out.sort_by_key(|p| p.start);
    out
}

/// The highest forecast Kp (with its G scale) for a UTC date, as the
/// original keys the forecast by the `time_tag` date.
pub fn kp_for_date(periods: &[KpPeriod], date: Date) -> Option<(f64, &str)> {
    periods
        .iter()
        .filter(|p| Date::from_days(p.start.div_euclid(86_400)) == date)
        .fold(None, |best: Option<&KpPeriod>, p| match best {
            Some(b) if b.kp >= p.kp => Some(b),
            _ => Some(p),
        })
        .map(|p| (p.kp, p.g_scale.as_str()))
}

/// NOAA's G scale from Kp, thresholds at n − 1/3 (NOAA's thirds rounding).
pub fn g_scale(kp: f64) -> &'static str {
    if kp.is_nan() {
        "G0"
    } else if kp >= 9.0 {
        "G5"
    } else if kp >= 7.67 {
        "G4"
    } else if kp >= 6.67 {
        "G3"
    } else if kp >= 5.67 {
        "G2"
    } else if kp >= 4.67 {
        "G1"
    } else {
        "G0"
    }
}

/// `C9.7`-style X-ray class, or `--`.
pub fn xray_class(flux: f64) -> String {
    if flux.is_nan() || flux <= 0.0 {
        return "--".into();
    }
    let (class, base) = if flux < 1e-8 {
        ('A', 1e-9)
    } else if flux < 1e-7 {
        ('B', 1e-8)
    } else if flux < 1e-6 {
        ('C', 1e-7)
    } else if flux < 1e-5 {
        ('M', 1e-6)
    } else {
        ('X', 1e-5)
    };
    format!("{class}{:.1}", flux / base)
}

/// Chance of seeing aurora, the original's rough model of the auroral oval.
pub fn aurora_percent(kp: f64, latitude: f64) -> f64 {
    if kp.is_nan() || latitude.is_nan() {
        return 0.0;
    }
    let lat = latitude.abs();
    let oval = if kp >= 9.0 { 30.0 } else { 65.0 - kp / 2.0 };
    let mut v = (100.0 - (lat - oval).abs() * 2.5).max(0.0);
    if kp >= 7.0 && lat >= 40.0 {
        v = v.max(50.0);
    }
    if kp >= 8.0 && lat >= 35.0 {
        v = v.max(60.0);
    }
    if kp >= 9.0 && lat >= 30.0 {
        v = v.max(70.0);
    }
    v.round()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A trimmed real response (Detroit, 2026-12-12, `models=gfs_seamless`).
    pub const FORECAST: &str = r#"{"latitude":42.332344,"longitude":-83.05186,"utc_offset_seconds":-18000,
      "timezone":"America/Detroit",
      "current":{"time":"2026-12-12T05:15","interval":900,"temperature_2m":2.1,"apparent_temperature":-1.4,
        "relative_humidity_2m":81,"weather_code":0,"wind_speed_10m":6.5,"wind_direction_10m":200,
        "pressure_msl":1021.3,"dew_point_2m":-0.9,"visibility":24140,"is_day":0,"precipitation":0.0,
        "uv_index":0.0,"snow_depth":0.0},
      "daily":{"time":["2026-12-12","2026-12-13"],"weather_code":[3,61],"temperature_2m_max":[8.4,6.0],
        "temperature_2m_min":[1.2,3.3],"sunrise":["2026-12-12T07:58","2026-12-13T07:59"],
        "sunset":["2026-12-12T17:21","2026-12-13T17:21"],"precipitation_sum":[0.0,5.2],
        "snowfall_sum":[0.0,0.0],"precipitation_probability_max":[3,80],"wind_speed_10m_max":[12.1,20.3],
        "wind_direction_10m_dominant":[210,190],"uv_index_max":[2.6,1.1],"pressure_msl_mean":[1020.1,1012.4],
        "visibility_mean":[24000,9000]},
      "hourly":{"time":["2026-12-12T05:00","2026-12-12T06:00","2026-12-13T14:00"],
        "temperature_2m":[2.0,1.8,5.5],"weather_code":[0,1,63],"wind_speed_10m":[6,7,20],
        "wind_direction_10m":[200,205,190],"relative_humidity_2m":[80,82,95],
        "precipitation_probability":[0,0,85],"precipitation":[0,0,1.2],"pressure_msl":[1021,1021,1010],
        "visibility":[24000,24000,5000],"uv_index":[0,0,0.5]}}"#;

    #[test]
    fn forecast_parses() {
        let f = parse_forecast(&serde_json::from_str(FORECAST).unwrap()).unwrap();
        assert_eq!(f.utc_offset, -18_000);
        assert_eq!(
            f.current.slot,
            parse_instant("2026-12-12T10:15:00Z").unwrap()
        );
        assert_eq!(f.current.interval, 900);
        assert_eq!(f.current.is_day, Some(false));
        assert!((f.current.visibility_km - 24.14).abs() < 1e-9);
        assert_eq!(f.days.len(), 2);
        assert_eq!(f.days[1].code, 61);
        assert_eq!(f.days[0].sunset.unwrap().minute, 17 * 60 + 21);
        assert_eq!(f.hours.len(), 3);
        let d = Date::parse("2026-12-13").unwrap();
        assert_eq!(f.hours_on(d).count(), 1);
        assert_eq!(f.today(f.current.slot), Date::parse("2026-12-12").unwrap());
    }

    #[test]
    fn space_weather_feeds() {
        let kp: Value = serde_json::from_str(
            r#"[{"time_tag":"2026-12-12T10:19:00","estimated_kp":1.0},{"time_tag":"2026-12-12T10:20:00","estimated_kp":1.33}]"#,
        )
        .unwrap();
        assert_eq!(parse_kp_1m(&kp), 1.33);
        let speed: Value =
            serde_json::from_str(r#"[{"proton_speed":412.3,"time_tag":"x"}]"#).unwrap();
        assert_eq!(parse_summary(&speed, "proton_speed"), 412.3);
        let xr: Value = serde_json::from_str(
            r#"[{"flux":1e-8,"energy":"0.05-0.4nm"},{"flux":4.5e-7,"energy":"0.1-0.8nm"},{"flux":2e-8,"energy":"0.05-0.4nm"}]"#,
        )
        .unwrap();
        assert_eq!(xray_class(parse_xray(&xr)), "C4.5");
        assert_eq!(xray_class(9.7e-6), "M9.7");
        assert_eq!(g_scale(5.0), "G1");
        let fc: Value = serde_json::from_str(
            r#"[{"time_tag":"2026-12-12T00:00:00","kp":2.33,"noaa_scale":null},
                {"time_tag":"2026-12-12T03:00:00","kp":5.0,"noaa_scale":"G1"},
                {"time_tag":"2026-12-13T00:00:00","kp":3.0,"noaa_scale":null}]"#,
        )
        .unwrap();
        let p = parse_kp_forecast(&fc);
        assert_eq!(p.len(), 3);
        let (kp, g) = kp_for_date(&p, Date::parse("2026-12-12").unwrap()).unwrap();
        assert_eq!((kp, g), (5.0, "G1"));
        assert_eq!(aurora_percent(1.0, 39.58), 38.0); // 100 − 2.5·|39.58 − 64.5|
    }

    #[test]
    fn air_quality_parses() {
        let a: Value = serde_json::from_str(
            r#"{"utc_offset_seconds":-18000,"current":{"time":"2026-12-12T05:00","interval":3600,
            "european_aqi":15,"pm2_5":2.3,"carbon_monoxide":180,"grass_pollen":null,"ragweed_pollen":1.5}}"#,
        )
        .unwrap();
        let a = parse_air(&a).unwrap();
        assert_eq!(a.index, 15.0);
        assert!((a.co - 0.18).abs() < 1e-12);
        assert!(a.pollen[2].is_nan());
        assert_eq!(a.pollen[5], 1.5);
    }
}

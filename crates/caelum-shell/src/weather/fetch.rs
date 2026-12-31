//! The providers' URLs and one HTTP client for them.

use super::time::Date;
use super::{Location, Options};
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FORECAST: &str = "https://api.open-meteo.com/v1/forecast";
const AIR: &str = "https://air-quality-api.open-meteo.com/v1/air-quality";
const SWPC: &str = "https://services.swpc.noaa.gov/";

/// The four real-time space-weather feeds, then the 3-hourly Kp fallback.
pub const SWPC_KP_1M: &str = "json/planetary_k_index_1m.json";
pub const SWPC_KP_3H: &str = "products/noaa-planetary-k-index.json";
pub const SWPC_WIND: &str = "products/summary/solar-wind-speed.json";
pub const SWPC_MAG: &str = "products/summary/solar-wind-mag-field.json";
/// Six hours of GOES X-ray flux: the latest reading is all the views use,
/// and this file is 25 kB against the 1-day file's 650 kB.
pub const SWPC_XRAY: &str = "json/goes/primary/xrays-6-hour.json";
pub const SWPC_KP_FORECAST: &str = "products/noaa-planetary-k-index-forecast.json";

pub fn swpc(path: &str) -> String {
    format!("{SWPC}{path}")
}

/// Percent-encodes a query value.
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn tz(loc: &Location) -> String {
    if loc.timezone.is_empty() {
        "auto".into()
    } else {
        encode(&loc.timezone)
    }
}

/// One request for now, the days and the hours (the original makes the
/// same request; it is Open-Meteo's whole answer for the location).
pub fn forecast_url(o: &Options) -> String {
    let loc = &o.location;
    let mut url = format!(
        "{FORECAST}?latitude={}&longitude={}&timezone={}&forecast_days={}\
         &current=temperature_2m,apparent_temperature,relative_humidity_2m,weather_code,\
         wind_speed_10m,wind_direction_10m,pressure_msl,dew_point_2m,visibility,is_day,\
         precipitation,uv_index,snow_depth\
         &daily=weather_code,temperature_2m_max,temperature_2m_min,sunrise,sunset,\
         precipitation_sum,snowfall_sum,precipitation_probability_max,wind_speed_10m_max,\
         wind_direction_10m_dominant,uv_index_max,pressure_msl_mean,visibility_mean\
         &hourly=temperature_2m,weather_code,wind_speed_10m,wind_direction_10m,\
         relative_humidity_2m,precipitation_probability,precipitation,pressure_msl,\
         visibility,uv_index",
        loc.latitude,
        loc.longitude,
        tz(loc),
        o.forecast_days()
    );
    if let Some((model, _)) = model(o) {
        url.push_str("&models=");
        url.push_str(&encode(&model));
    }
    url
}

pub fn model(o: &Options) -> Option<(String, Option<&'static str>)> {
    super::open_meteo_model(
        o.plasma("openMeteoModel").unwrap_or("auto"),
        &o.location.country,
    )
}

pub fn air_url(loc: &Location) -> String {
    format!(
        "{AIR}?latitude={}&longitude={}\
         &current=european_aqi,pm10,pm2_5,carbon_monoxide,nitrogen_dioxide,sulphur_dioxide,\
         ozone,alder_pollen,birch_pollen,grass_pollen,mugwort_pollen,olive_pollen,ragweed_pollen\
         &timezone={}",
        loc.latitude,
        loc.longitude,
        tz(loc)
    )
}

/// Why a request produced nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    Network,
    Status(u16),
    Parse,
    /// A 429 or 503 whose `Retry-After` asks the client to wait this long.
    RetryAfter(u16, Duration),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Failure::Network => f.write_str("Network error"),
            Failure::Status(s) | Failure::RetryAfter(s, _) => write!(f, "HTTP {s}"),
            Failure::Parse => f.write_str("Unexpected response"),
        }
    }
}

/// An HTTP client: rustls with the Mozilla roots, gzip, 20 s per request.
/// Clones share one connection pool.
#[derive(Clone)]
pub struct Http {
    agent: ureq::Agent,
}

impl Default for Http {
    fn default() -> Self {
        Http::new()
    }
}

impl Http {
    pub fn new() -> Http {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .https_only(true)
            .build()
            .new_agent();
        Http { agent }
    }

    /// With its own User-Agent (servers that refuse library defaults).
    pub fn named(user_agent: &str) -> Http {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .https_only(true)
            .user_agent(user_agent)
            .build()
            .new_agent();
        Http { agent }
    }

    /// A GET's response, or why there is none: a status of 400 or more
    /// fails, and a 429 or 503 carries its `Retry-After`.
    fn call(&self, url: &str) -> Result<ureq::http::Response<ureq::Body>, Failure> {
        let r = self
            .agent
            .get(url)
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .map_err(|_| Failure::Network)?;
        let status = r.status().as_u16();
        if status < 400 {
            return Ok(r);
        }
        let wait = r
            .headers()
            .get("retry-after")
            .filter(|_| matches!(status, 429 | 503))
            .and_then(|v| v.to_str().ok())
            .and_then(|v| retry_after(v, SystemTime::now()));
        Err(wait.map_or(Failure::Status(status), |w| Failure::RetryAfter(status, w)))
    }

    pub fn text(&self, url: &str) -> Result<String, Failure> {
        self.call(url)?
            .body_mut()
            .read_to_string()
            .map_err(|_| Failure::Network)
    }

    /// A body up to 2 MB (map tiles).
    pub fn bytes(&self, url: &str) -> Result<Vec<u8>, Failure> {
        self.call(url)?
            .body_mut()
            .with_config()
            .limit(2 << 20)
            .read_to_vec()
            .map_err(|_| Failure::Network)
    }

    pub fn json(&self, url: &str) -> Result<Value, Failure> {
        serde_json::from_str(&self.text(url)?).map_err(|_| Failure::Parse)
    }
}

/// `Retry-After` (RFC 9110 §10.2.3) as a wait from `now`: delay-seconds,
/// or an HTTP-date in any of the three forms a recipient must accept
/// (§5.6.7). A date already past waits nothing.
pub fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let v = value.trim();
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Duration::from_secs(v.parse().unwrap_or(u64::MAX)));
    }
    let now = i64::try_from(now.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
    let at = http_date(v, now)?;
    Some(Duration::from_secs(u64::try_from(at - now).unwrap_or(0)))
}

/// Unix seconds of an HTTP-date: IMF-fixdate (`Sun, 06 Nov 1994 08:49:37
/// GMT`), RFC 850 (`Sunday, 06-Nov-94 08:49:37 GMT`, its year read as the
/// latest that is at most 50 years after `now`) or asctime (`Sun Nov  6
/// 08:49:37 1994`).
fn http_date(s: &str, now: i64) -> Option<i64> {
    let t: Vec<&str> = s.split_whitespace().collect();
    let (day, month, year, time) = match t.as_slice() {
        [_, d, m, y, time, "GMT"] => (*d, *m, y.parse().ok()?, *time),
        [_, dmy, time, "GMT"] => {
            let mut p = dmy.split('-');
            let (d, m, yy) = (p.next()?, p.next()?, p.next()?);
            if p.next().is_some() || yy.len() != 2 {
                return None;
            }
            let this = i64::from(Date::from_days(now.div_euclid(86_400)).year);
            // The latest year ending in `yy` that is at most 50 years on.
            let mut year = this - this.rem_euclid(100) + yy.parse::<i64>().ok()?;
            if year + 100 <= this + 50 {
                year += 100;
            } else if year > this + 50 {
                year -= 100;
            }
            (d, m, year, *time)
        }
        [_, m, d, time, y] => (*d, *m, y.parse().ok()?, *time),
        _ => return None,
    };
    let month = (1..=12u8).find(|&m| {
        Date {
            year: 2000,
            month: m,
            day: 1,
        }
        .month_short()
            == month
    })?;
    let day: u8 = day.parse().ok().filter(|d| (1..=31).contains(d))?;
    let mut hms = time
        .split(':')
        .map(|x| x.parse::<i64>().ok().filter(|_| x.len() == 2));
    let (h, m, sec) = (hms.next()??, hms.next()??, hms.next()??);
    if hms.next().is_some() || h > 23 || m > 59 || sec > 60 {
        return None;
    }
    let date = Date {
        year: i32::try_from(year).ok()?,
        month,
        day,
    };
    Some(date.days() * 86_400 + h * 3600 + m * 60 + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let o = Options {
            location: Location {
                latitude: 42.3314,
                longitude: -83.0458,
                timezone: "America/Detroit".into(),
                country: "US".into(),
                ..Location::default()
            },
            ..Options::default()
        };
        let u = forecast_url(&o);
        assert!(u.starts_with(
            "https://api.open-meteo.com/v1/forecast?latitude=42.3314&longitude=-83.0458\
             &timezone=America%2FDetroit&forecast_days=5&current=temperature_2m,"
        ));
        assert!(u.ends_with("visibility,uv_index&models=gfs_seamless"));
        assert!(!u.contains(' '));
        assert!(air_url(&o.location).contains("ragweed_pollen&timezone=America%2F"));
    }

    #[test]
    fn retry_after_reads_seconds_and_the_three_date_forms() {
        // RFC 9110's example instant: Sun, 06 Nov 1994 08:49:37 GMT.
        let now = UNIX_EPOCH + Duration::from_secs(784_111_777);
        let wait = |v| retry_after(v, now);
        let two_min = Some(Duration::from_secs(120));
        assert_eq!(wait("120"), two_min);
        assert_eq!(wait(" 120 "), two_min);
        assert_eq!(wait("Sun, 06 Nov 1994 08:51:37 GMT"), two_min);
        assert_eq!(wait("Sunday, 06-Nov-94 08:51:37 GMT"), two_min);
        assert_eq!(wait("Sun Nov  6 08:51:37 1994"), two_min);
        assert_eq!(
            wait("Mon, 07 Nov 1994 08:49:37 GMT"),
            Some(Duration::from_secs(86_400))
        );
        // Past: no wait. RFC 850's "44" is 2044 (50 years on), "45" 1945.
        assert_eq!(wait("Sun, 06 Nov 1994 08:00:00 GMT"), Some(Duration::ZERO));
        assert!(
            wait("Sunday, 06-Nov-44 08:49:37 GMT") > Some(Duration::from_secs(49 * 365 * 86_400))
        );
        assert_eq!(wait("Monday, 06-Nov-45 08:49:37 GMT"), Some(Duration::ZERO));
        for bad in [
            "",
            "soon",
            "-5",
            "1.5",
            "Sun, 06 Nov 1994 08:51 GMT",
            "Sun, 32 Nov 1994 08:51:37 GMT",
            "Sun, 06 Nov 1994 08:51:37 PST",
        ] {
            assert_eq!(wait(bad), None, "{bad:?}");
        }
    }

    /// The client's handling of a canned answer (ureq middleware in place
    /// of the server: no network).
    fn canned(status: u16, retry_after: Option<String>) -> Http {
        let answer = move |_: ureq::http::Request<ureq::SendBody>,
                           _: ureq::middleware::MiddlewareNext| {
            let mut r = ureq::http::Response::builder().status(status);
            if let Some(v) = &retry_after {
                r = r.header("retry-after", v.as_str());
            }
            Ok::<_, ureq::Error>(r.body(ureq::Body::builder().data("tile")).unwrap())
        };
        let agent = ureq::Agent::config_builder()
            .middleware(answer)
            .build()
            .new_agent();
        Http { agent }
    }

    #[test]
    fn a_busy_server_says_how_long_to_wait() {
        let url = "https://tiles.example/14/1/2";
        let get =
            |status, header: Option<&str>| canned(status, header.map(str::to_owned)).bytes(url);
        assert_eq!(get(200, None), Ok(b"tile".to_vec()));
        assert_eq!(
            get(429, Some("90")),
            Err(Failure::RetryAfter(429, Duration::from_secs(90)))
        );
        // A date two minutes on, as the server's clock writes it.
        let at = super::super::time::now() + 120;
        let (d, s) = (
            Date::from_days(at.div_euclid(86_400)),
            at.rem_euclid(86_400),
        );
        let date = format!(
            "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
            d.weekday_short(),
            d.day,
            d.month_short(),
            d.year,
            s / 3600,
            s / 60 % 60,
            s % 60
        );
        match get(503, Some(&date)) {
            Err(Failure::RetryAfter(503, w)) => {
                assert!((118..=120).contains(&w.as_secs()), "{w:?}")
            }
            other => panic!("{other:?}"),
        }
        // No usable header, or a status that defines none: the status alone.
        assert_eq!(get(503, None), Err(Failure::Status(503)));
        assert_eq!(get(429, Some("later")), Err(Failure::Status(429)));
        assert_eq!(get(404, Some("90")), Err(Failure::Status(404)));
        assert_eq!(get(500, Some("90")), Err(Failure::Status(500)));
        assert_eq!(
            Failure::RetryAfter(429, Duration::from_secs(90)).to_string(),
            "HTTP 429"
        );
    }
}

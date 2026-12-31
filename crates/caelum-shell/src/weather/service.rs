//! The one weather thread per process: it owns the schedule and the
//! requests, and hands every subscriber the same snapshot.

use super::clock::Clock;
use super::fetch::{self, Failure, Http};
use super::model::{self, Alert, SpaceWeather};
use super::notify::Engine;
use super::sender::{self, Sender};
use super::time;
use super::{Options, Status, Weather};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

/// The message a subscriber receives: the latest snapshot.
#[derive(Clone)]
pub struct Update(pub Arc<Weather>);

/// What a view asked for since the thread last looked.
#[derive(Default)]
struct Demand {
    /// A popup is showing details: air quality and space weather.
    details: bool,
    /// Fetch the forecast now (the refresh button).
    refresh: bool,
    /// Notification buttons pressed: `(notification id, action)`.
    actions: Vec<(u32, String)>,
}

struct Shared {
    latest: Arc<Weather>,
    subscribers: Vec<Subscriber>,
    demand: Demand,
}

struct Service {
    shared: Mutex<Shared>,
    clock: Clock,
}

static SERVICE: OnceLock<Option<Arc<Service>>> = OnceLock::new();

/// Delivers an [`Update`] to one view (a widget's or a tray item's proxy).
pub type Subscriber = Box<dyn Fn(Update) + Send>;

/// Calls `deliver` with an [`Update`] now and after every change. The first
/// call starts the thread with `options` (the panel widget's; the tray item
/// passes the same through [`Options::from_config`]).
pub fn subscribe(options: &Options, deliver: Subscriber) {
    let service = SERVICE.get_or_init(|| start(options.clone()));
    let Some(s) = service else { return };
    let mut g = s.shared.lock().unwrap_or_else(|e| e.into_inner());
    deliver(Update(g.latest.clone()));
    g.subscribers.push(deliver);
}

/// Asks for the details a popup shows (air quality, pollen, space weather),
/// each fetched only if its provider may have something newer.
pub fn want_details() {
    poke(|d| d.details = true);
}

/// Fetches the forecast now.
pub fn refresh() {
    poke(|d| d.refresh = true);
}

fn poke(f: impl FnOnce(&mut Demand)) {
    if let Some(Some(s)) = SERVICE.get() {
        f(&mut s.shared.lock().unwrap_or_else(|e| e.into_inner()).demand);
        s.clock.nudge();
    }
}

fn start(options: Options) -> Option<Arc<Service>> {
    let clock = match Clock::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("caelum-shell: weather: no timer: {e}");
            return None;
        }
    };
    let mut fetcher = Fetcher::new(options);
    fetcher.load_cache(time::now());
    let service = Arc::new(Service {
        shared: Mutex::new(Shared {
            latest: Arc::new(fetcher.snapshot()),
            subscribers: Vec::new(),
            demand: Demand::default(),
        }),
        clock,
    });
    if fetcher.options.location.is_set() {
        let s = service.clone();
        let spawned = std::thread::Builder::new()
            .name("weather".into())
            .spawn(move || fetcher.run(s));
        if let Err(e) = spawned {
            eprintln!("caelum-shell: weather: {e}");
        }
    }
    Some(service)
}

/// Seconds to wait after the `n`th failure in a row: 30 s doubling to 15 min.
pub fn backoff(n: u32) -> i64 {
    (30i64 << n.saturating_sub(1).min(5)).min(900)
}

/// The first fetch instant after `now`: `margin` seconds past the next
/// multiple of `period` (UTC; Open-Meteo's 15 min slots start there in
/// every time zone, offsets being whole quarter hours).
pub fn next_boundary(now: i64, period: i64, margin: i64) -> i64 {
    now - now.rem_euclid(period) + period + margin
}

/// Seconds after a slot starts before the fetch.
const MARGIN: i64 = 2;
/// Retries, 10 s apart, while the provider still serves the previous slot.
const SLOT_RETRIES: u32 = 6;
/// The real-time space-weather feeds update each minute.
const SPACE_FRESH: i64 = 60;
/// NOAA issues the 3-day Kp forecast twice a day.
const KP_FORECAST_FRESH: i64 = 6 * 3600;
/// The original reads at most this many alert documents per cycle.
const MAX_ALERT_DOCS: usize = 25;

/// The persisted part of the state: shown at once on the next start, and a
/// start within the same slot makes no request.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Cache {
    latitude: f64,
    longitude: f64,
    fetched_at: i64,
    forecast: Value,
    alerts: Vec<Alert>,
    kp_forecast_at: i64,
    kp_forecast: Value,
}

fn cache_path() -> PathBuf {
    crate::files::cache_dir().join("weather.json")
}

struct Fetcher {
    options: Options,
    http: Http,
    forecast_raw: Value,
    forecast: Option<model::Forecast>,
    fetched_at: Option<i64>,
    air: Option<model::AirQuality>,
    space: Option<SpaceWeather>,
    kp_raw: Value,
    kp_forecast: Vec<model::KpPeriod>,
    kp_forecast_at: i64,
    alerts: Vec<Alert>,
    /// Parsed alert documents by id (`None`: not for this location).
    documents: HashMap<String, Option<Alert>>,
    status: Status,
    failures: u32,
    slot_retries: u32,
    next_fetch: i64,
}

impl Fetcher {
    fn new(options: Options) -> Fetcher {
        Fetcher {
            options,
            http: Http::new(),
            forecast_raw: Value::Null,
            forecast: None,
            fetched_at: None,
            air: None,
            space: None,
            kp_raw: Value::Null,
            kp_forecast: Vec::new(),
            kp_forecast_at: 0,
            alerts: Vec::new(),
            documents: HashMap::new(),
            status: Status::Idle,
            failures: 0,
            slot_retries: 0,
            next_fetch: 0,
        }
    }

    fn period(&self) -> i64 {
        self.options.period()
    }

    fn load_cache(&mut self, now: i64) {
        let Ok(bytes) = std::fs::read(cache_path()) else {
            return;
        };
        let Ok(c) = serde_json::from_slice::<Cache>(&bytes) else {
            return;
        };
        let loc = &self.options.location;
        if (c.latitude - loc.latitude).abs() > 1e-6 || (c.longitude - loc.longitude).abs() > 1e-6 {
            return;
        }
        self.forecast = model::parse_forecast(&c.forecast);
        if self.forecast.is_some() {
            self.forecast_raw = c.forecast;
            self.fetched_at = Some(c.fetched_at);
            self.alerts = c.alerts;
            self.alerts
                .retain(|a| a.expires_unix().is_none_or(|e| e >= now));
            // Fetched within the current slot: nothing newer to get yet.
            let slot_start = now - now.rem_euclid(self.period());
            if c.fetched_at >= slot_start + MARGIN && c.fetched_at <= now {
                self.next_fetch = next_boundary(now, self.period(), MARGIN);
            }
        }
        self.kp_forecast = model::parse_kp_forecast(&c.kp_forecast);
        self.kp_raw = c.kp_forecast;
        self.kp_forecast_at = c.kp_forecast_at;
    }

    fn save_cache(&self) {
        let c = Cache {
            latitude: self.options.location.latitude,
            longitude: self.options.location.longitude,
            fetched_at: self.fetched_at.unwrap_or(0),
            forecast: self.forecast_raw.clone(),
            alerts: self.alerts.clone(),
            kp_forecast_at: self.kp_forecast_at,
            kp_forecast: self.kp_raw.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec(&c)
            && let Err(e) = crate::files::write_atomic(&cache_path(), &bytes)
        {
            eprintln!("caelum-shell: weather: cache: {e}");
        }
    }

    fn snapshot(&self) -> Weather {
        Weather {
            location: self.options.location.clone(),
            units: self.options.units(),
            forecast: self.forecast.clone(),
            updated_at: self.fetched_at,
            air: self.air.clone(),
            space: self.space.clone(),
            kp_forecast: self.kp_forecast.clone(),
            alerts: self.alerts.clone(),
            status: self.status.clone(),
            model_name: fetch::model(&self.options).and_then(|m| m.1),
        }
    }

    fn run(mut self, service: Arc<Service>) {
        let mut engine = Engine::new(&self.options);
        let mut sender = Sender::default();
        let mut wake_at = self.next_fetch * 1000;
        loop {
            service.clock.sleep(Some(wake_at));
            let now_ms = time::now_ms();
            let now = now_ms.div_euclid(1000);
            let demand = std::mem::take(
                &mut service
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .demand,
            );
            let mut changed = false;
            if demand.refresh || now >= self.next_fetch {
                self.status = Status::Loading;
                self.publish(&service);
                self.cycle(now);
                changed = true;
            }
            if demand.details {
                changed |= self.details(now);
            }
            for (id, action) in demand.actions {
                if let Some(fp) = sender.alert_for(id).map(str::to_owned) {
                    match action.as_str() {
                        sender::DISMISS => engine.dismiss(&fp),
                        sender::POSTPONE => engine.postpone(&fp, now_ms),
                        _ => {}
                    }
                }
            }
            let mut snapshot = self.snapshot();
            if engine.wants_kp(&snapshot, now_ms)
                && self.kp_forecast_at + KP_FORECAST_FRESH <= now
                && self.fetch_kp_forecast(now)
            {
                self.save_cache();
                snapshot = self.snapshot();
                changed = true;
            }
            if changed {
                self.publish(&service);
            }
            for notice in engine.evaluate(&snapshot, now_ms) {
                let s = service.clone();
                sender.send(&notice, move |id, action| {
                    s.shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .demand
                        .actions
                        .push((id, action));
                    s.clock.nudge();
                });
            }
            engine.save_if_changed();
            // The next request is minutes away: close the idle connections
            // (each holds about 300 kB) rather than keep them till then.
            self.http = Http::new();
            let fetch_ms = self.next_fetch * 1000;
            wake_at = engine
                .next_instant(&snapshot, now_ms, self.period() * 1000)
                .map_or(fetch_ms, |t| t.min(fetch_ms));
        }
    }

    fn publish(&self, service: &Service) {
        let latest = Arc::new(self.snapshot());
        // Delivery only queues a message for the UI thread, so it runs
        // under the lock.
        let mut g = service.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.latest = latest.clone();
        for deliver in &g.subscribers {
            deliver(Update(latest.clone()));
        }
    }

    /// One fetch cycle: the forecast, then the alerts.
    fn cycle(&mut self, now: i64) {
        match self.fetch_forecast(now) {
            Ok(()) => {
                self.failures = 0;
                self.status = Status::Idle;
                let slot_start = now - now.rem_euclid(900);
                let stale = self
                    .forecast
                    .as_ref()
                    .is_some_and(|f| f.current.slot < slot_start);
                if stale && self.slot_retries < SLOT_RETRIES {
                    self.slot_retries += 1;
                    self.next_fetch = now + 10;
                } else {
                    self.slot_retries = 0;
                    self.next_fetch = next_boundary(now, self.period(), MARGIN);
                }
            }
            Err(e) => {
                self.failures += 1;
                self.status = Status::Failed(e.to_string());
                self.next_fetch = now + backoff(self.failures);
                return;
            }
        }
        if self.slot_retries == 0 {
            self.fetch_alerts(now);
            self.save_cache();
        }
    }

    fn fetch_forecast(&mut self, now: i64) -> Result<(), Failure> {
        let doc = self.http.json(&fetch::forecast_url(&self.options))?;
        let forecast = model::parse_forecast(&doc).ok_or(Failure::Parse)?;
        self.forecast = Some(forecast);
        self.forecast_raw = doc;
        self.fetched_at = Some(now);
        Ok(())
    }

    /// The alert ids for the area; documents fetched once per id.
    fn fetch_alerts(&mut self, now: i64) {
        let loc = &self.options.location;
        let base = self.options.alert_server();
        let Ok(ids) = self
            .http
            .json(&super::cap::area_query(&base, loc.latitude, loc.longitude))
        else {
            return;
        };
        let ids: Vec<String> = ids
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
            .take(MAX_ALERT_DOCS)
            .collect();
        self.documents.retain(|id, _| ids.contains(id));
        for id in &ids {
            if self.documents.contains_key(id) {
                continue;
            }
            let url = format!("{base}/alert/{}", fetch::encode(id));
            match self.http.text(&url) {
                Ok(xml) => {
                    let alert = super::cap::parse(&xml, loc.latitude, loc.longitude, now);
                    self.documents.insert(id.clone(), alert);
                }
                // Not cached: tried again next cycle.
                Err(_) => continue,
            }
        }
        let mut alerts: Vec<Alert> = ids
            .iter()
            .filter_map(|id| self.documents.get(id).cloned().flatten())
            .filter(|a| a.expires_unix().is_none_or(|e| e >= now))
            .collect();
        super::cap::dedup(&mut alerts);
        self.alerts = alerts;
    }

    /// Air quality and space weather for a popup, each only if stale.
    fn details(&mut self, now: i64) -> bool {
        let mut changed = false;
        let air_stale = self.air.as_ref().is_none_or(|a| a.slot + 3600 <= now);
        if air_stale
            && let Ok(doc) = self.http.json(&fetch::air_url(&self.options.location))
            && let Some(a) = model::parse_air(&doc)
        {
            self.air = Some(a);
            changed = true;
        }
        if self
            .space
            .as_ref()
            .is_none_or(|s| s.fetched_at + SPACE_FRESH <= now)
        {
            changed |= self.fetch_space(now);
        }
        if self.kp_forecast_at + KP_FORECAST_FRESH <= now {
            changed |= self.fetch_kp_forecast(now);
        }
        changed
    }

    fn fetch_space(&mut self, now: i64) -> bool {
        let get = |p: &str| self.http.json(&fetch::swpc(p)).ok();
        let mut kp = get(fetch::SWPC_KP_1M).map_or(f64::NAN, |d| model::parse_kp_1m(&d));
        if kp.is_nan() {
            kp = get(fetch::SWPC_KP_3H).map_or(f64::NAN, |d| model::parse_kp_3h(&d));
        }
        let s = SpaceWeather {
            fetched_at: now,
            kp,
            solar_wind: get(fetch::SWPC_WIND)
                .map_or(f64::NAN, |d| model::parse_summary(&d, "proton_speed")),
            bz: get(fetch::SWPC_MAG).map_or(f64::NAN, |d| model::parse_summary(&d, "bz_gsm")),
            xray_flux: get(fetch::SWPC_XRAY).map_or(f64::NAN, |d| model::parse_xray(&d)),
        };
        let any = [s.kp, s.solar_wind, s.bz, s.xray_flux]
            .iter()
            .any(|v| !v.is_nan());
        if any {
            self.space = Some(s);
        }
        any
    }

    fn fetch_kp_forecast(&mut self, now: i64) -> bool {
        let Ok(doc) = self.http.json(&fetch::swpc(fetch::SWPC_KP_FORECAST)) else {
            return false;
        };
        let periods = model::parse_kp_forecast(&doc);
        if periods.is_empty() {
            return false;
        }
        self.kp_forecast = periods;
        self.kp_raw = doc;
        self.kp_forecast_at = now;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_arithmetic() {
        assert_eq!(backoff(1), 30);
        assert_eq!(backoff(2), 60);
        assert_eq!(backoff(5), 480);
        assert_eq!(backoff(6), 900);
        assert_eq!(backoff(60), 900);
        // 05:27:13 UTC → 05:30:02.
        let now = 5 * 3600 + 27 * 60 + 13;
        assert_eq!(next_boundary(now, 900, 2), 5 * 3600 + 30 * 60 + 2);
        // Exactly on a boundary: the next one (this one is being fetched).
        assert_eq!(next_boundary(900, 900, 2), 1802);
    }

    /// Fetches every provider once for the user's location and checks the
    /// answers parse. Network; run by hand with `--ignored`.
    #[test]
    #[ignore]
    fn live_providers() {
        let mut f = Fetcher::new(Options {
            location: super::super::Location {
                name: "Detroit".into(),
                latitude: 42.3314,
                longitude: -83.0458,
                altitude: 246.0,
                timezone: "America/Detroit".into(),
                country: "US".into(),
            },
            ..Options::default()
        });
        let now = time::now();
        f.fetch_forecast(now).unwrap();
        let fc = f.forecast.as_ref().unwrap();
        println!(
            "forecast: slot {} ({} s before now), {} days, {} hours, {:.1} °C code {}",
            fc.current.slot,
            now - fc.current.slot,
            fc.days.len(),
            fc.hours.len(),
            fc.current.temperature,
            fc.current.code
        );
        assert!(now - fc.current.slot < 1800);
        assert_eq!(fc.days.len(), 5);
        f.fetch_alerts(now);
        println!("alerts: {}", f.alerts.len());
        assert!(f.details(now));
        let air = f.air.as_ref().unwrap();
        println!("air: AQI {} pollen {:?}", air.index, air.pollen);
        let s = f.space.as_ref().unwrap();
        println!(
            "space: Kp {} wind {} Bz {} xray {} ({})",
            s.kp,
            s.solar_wind,
            s.bz,
            s.xray_flux,
            model::xray_class(s.xray_flux)
        );
        assert!(!s.kp.is_nan() && !s.xray_flux.is_nan());
        println!("kp forecast periods: {}", f.kp_forecast.len());
        assert!(!f.kp_forecast.is_empty());
    }
}

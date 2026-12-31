//! The popup's Radar tab: LibreWXR radar and infrared satellite frames
//! over a dark or an OpenStreetMap (light) base map, as the original's
//! Leaflet page shows them, drawn natively from PNG tiles (the server
//! serves the same tiles as PNG and WebP). The dark map is CARTO's raster
//! when a CARTO key is set, else OpenFreeMap's vector tiles drawn in the
//! same Dark Matter design ([`vector`]).
//!
//! Requests happen only while the tab is on screen: the frame index when
//! the tab opens, and again on the popup's minute tick once it is 5 min
//! old (the original's auto-refresh), and the tiles in view. Tiles are
//! kept compressed (a few KB each) between openings, so reopening within
//! one radar frame (10 min) asks for nothing; decoded images live only
//! while the popup is open. Playing preloads every frame's tiles in view,
//! as the original does, and is the only time a timer runs.

use super::Options;
use super::fetch::{Failure, Http};
use super::text::Units;
use super::time::{Local, local_offset};
use crate::widget::Msg;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::f64::consts::PI;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wisp::event::{Event, MouseButton, PointerKind};
use wisp::prelude::*;
use wisp::render::path::{LineCap, Path, stroke_polylines};
use wisp::render::raster::{Paint, Scratch, Target};
use wisp::text::{Fonts, TextLayout, TextStyle};
use wisp::ui::{Constraints, EventCx, LayoutCx, PaintCx, Widget};

mod vector;

pub const SERVER: &str = "https://api.librewxr.net";
const USER_AGENT: &str = "weather-radar-map/1.0";
/// OSM's minimum for a local tile cache.
const DISK_DAYS: u64 = 7;
const TILE: f64 = 256.0;
const MIN_ZOOM: u8 = 3;
/// The map zooms to 15: the base map's vector tiles end at zoom 14 on
/// both OpenFreeMap and VersaTiles, which is raster zoom 15 ([`vector`]),
/// and from 13 Dark Matter draws buildings, railways and taxiways.
const MAX_ZOOM: u8 = 15;
/// LibreWXR's radar tiles end at 12 (the original page's `maxZoom`);
/// past it they are scaled up, as Leaflet's `maxNativeZoom` does.
const RADAR_NATIVE_ZOOM: u8 = 12;
/// Satellite imagery is coarse; above this zoom its tiles are scaled up
/// (the original's `maxNativeZoom`).
const SAT_NATIVE_ZOOM: u8 = 6;
const OVERLAY_OPACITY: f32 = 0.8;
/// The original re-reads the frame index every 5 min.
const INDEX_MAX_AGE: i64 = 300;
/// Compressed tiles kept between openings (about 1 MB).
const KEEP_BYTES: usize = 400;
/// Decoded tiles kept while open (256 KB each); past this only the frame
/// on screen stays.
const KEEP_IMAGES: usize = 300;
const FETCH_THREADS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Radar,
    Satellite,
    Both,
}

impl Layer {
    pub const ALL: [(Layer, &'static str); 3] = [
        (Layer::Radar, "Radar"),
        (Layer::Satellite, "Satellite"),
        (Layer::Both, "Radar + Satellite"),
    ];

    fn parse(s: &str) -> Layer {
        match s {
            "satellite" => Layer::Satellite,
            "both" => Layer::Both,
            _ => Layer::Radar,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub time: i64,
    pub path: String,
}

/// `public/weather-maps.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Index {
    pub host: String,
    pub past: Vec<Frame>,
    pub nowcast: Vec<Frame>,
    pub satellite: Vec<Frame>,
    pub schemes: Vec<(u8, String)>,
}

pub fn parse_index(v: &Value) -> Option<Index> {
    let frames = |v: Option<&Value>| -> Vec<Frame> {
        v.and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|f| {
                        let path = f.get("path")?.as_str()?;
                        let time = f.get("time")?.as_i64()?;
                        path.starts_with('/').then(|| Frame {
                            time,
                            path: path.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let radar = v.get("radar")?;
    let mut schemes: Vec<(u8, String)> = radar
        .get("colorSchemes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| {
                    let id = u8::try_from(s.get("id")?.as_u64()?).ok()?;
                    Some((id, s.get("name")?.as_str()?.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    schemes.sort_by_key(|s| s.0);
    Some(Index {
        // Only an HTTPS host; anything else falls back to the server.
        host: v
            .get("host")
            .and_then(Value::as_str)
            .filter(|h| h.starts_with("https://"))
            .unwrap_or(SERVER)
            .trim_end_matches('/')
            .to_owned(),
        past: frames(radar.get("past")),
        nowcast: frames(radar.get("nowcast")),
        satellite: frames(v.get("satellite").and_then(|s| s.get("infrared"))),
        schemes,
    })
}

/// Where a tile comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Dark,
    Light,
    Radar {
        path: String,
        scheme: u8,
        arrows: Option<&'static str>,
    },
    Satellite {
        path: String,
    },
}

impl Source {
    fn path(&self) -> Option<&str> {
        match self {
            Source::Radar { path, .. } | Source::Satellite { path } => Some(path),
            Source::Dark | Source::Light => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub source: Source,
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

impl TileKey {
    /// The parent vector tile of a dark-map tile drawn without a CARTO key.
    pub fn vector(&self, carto_key: Option<&str>) -> Option<(u8, u32, u32)> {
        (self.source == Source::Dark && carto_key.is_none())
            .then(|| vector::parent(self.z, self.x, self.y).0)
    }

    /// The tile's URL. The dark map is CARTO's when a key is set (CARTO
    /// has required one since September 2026; without it every tile is a
    /// watermark), else a vector tile ([`TileKey::vector`]), whose URL the
    /// fetch takes from OpenFreeMap's TileJSON.
    pub fn url(&self, host: &str, carto_key: Option<&str>) -> String {
        let TileKey { z, x, y, .. } = self;
        match (&self.source, carto_key) {
            (Source::Dark, Some(k)) => {
                format!(
                    "https://basemaps.cartocdn.com/rastertiles/dark_all/{z}/{x}/{y}.png?key={k}"
                )
            }
            (Source::Dark, None) => String::new(),
            (Source::Light, _) => {
                format!("https://tile.openstreetmap.org/{z}/{x}/{y}.png")
            }
            (
                Source::Radar {
                    path,
                    scheme,
                    arrows,
                },
                _,
            ) => {
                let a = arrows.map_or(String::new(), |a| format!("?arrows={a}"));
                format!("{host}{path}/256/{z}/{x}/{y}/{scheme}/1_1.png{a}")
            }
            (Source::Satellite { path }, _) => {
                format!("{host}{path}/256/{z}/{x}/{y}/0/0_0.png")
            }
        }
    }
}

/// The view centre in world pixels at `zoom` (Web Mercator, 256 px tiles).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub x: f64,
    pub y: f64,
    pub zoom: u8,
}

fn world_size(zoom: u8) -> f64 {
    TILE * f64::from(1u32 << zoom)
}

impl Camera {
    pub fn at(lat: f64, lon: f64, zoom: u8) -> Camera {
        let n = world_size(zoom);
        let phi = lat.clamp(-85.0511, 85.0511).to_radians();
        Camera {
            x: (lon + 180.0) / 360.0 * n,
            y: (1.0 - (phi.tan() + 1.0 / phi.cos()).ln() / PI) / 2.0 * n,
            zoom,
        }
    }

    /// The same place at another zoom, keeping the point `(ax, ay)` (from
    /// the view centre) where it is on screen.
    pub fn zoomed(self, zoom: u8, ax: f64, ay: f64) -> Camera {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let k = 2f64.powi(i32::from(zoom) - i32::from(self.zoom));
        Camera {
            x: (self.x + ax) * k - ax,
            y: (self.y + ay) * k - ay,
            zoom,
        }
        .bounded()
    }

    pub fn moved(self, dx: f64, dy: f64) -> Camera {
        Camera {
            x: self.x + dx,
            y: self.y + dy,
            ..self
        }
        .bounded()
    }

    /// x wraps around the world; y stays on it.
    fn bounded(self) -> Camera {
        let n = world_size(self.zoom);
        Camera {
            x: self.x.rem_euclid(n),
            y: self.y.clamp(0.0, n),
            ..self
        }
    }

    /// Tiles at zoom `z` (≤ the camera's) covering a `w`×`h` view: the
    /// tile's screen rectangle and its wrapped coordinates.
    pub fn tiles(self, w: f64, h: f64, z: u8) -> Vec<(Rect, u32, u32)> {
        let z = z.min(self.zoom);
        let size = TILE * 2f64.powi(i32::from(self.zoom) - i32::from(z));
        let (left, top) = (self.x - w / 2.0, self.y - h / 2.0);
        let n = 1i64 << z;
        let (x0, x1) = (
            (left / size).floor() as i64,
            ((left + w) / size).ceil() as i64,
        );
        let (y0, y1) = (
            ((top / size).floor() as i64).max(0),
            (((top + h) / size).ceil() as i64).min(n),
        );
        let mut out = Vec::new();
        for ty in y0..y1 {
            for tx in x0..x1 {
                let r = Rect::new(
                    (tx as f64 * size - left) as f32,
                    (ty as f64 * size - top) as f32,
                    size as f32,
                    size as f32,
                );
                out.push((r, tx.rem_euclid(n) as u32, ty as u32));
            }
        }
        out
    }
}

/// What the tab's controls send.
#[derive(Debug)]
pub enum RadarMsg {
    /// The map was dragged or zoomed in place.
    Moved,
    Layer(Layer),
    Scheme(i8),
    Arrows,
    Dark,
    Seek(usize),
    Play,
    Tick(u64),
    Index(Option<Index>),
    Tiles(Vec<Loaded>),
}

#[derive(Debug)]
pub struct Loaded {
    pub key: TileKey,
    pub bytes: Option<Arc<[u8]>>,
    pub image: Option<Image>,
    /// A vector tile's labels, placed at paint time.
    pub labels: vector::Labels,
    /// The vector tile came from the fallback server.
    pub versatiles: bool,
}

/// A base map tile's labels, and its line labels once laid out.
struct TileLabels {
    tile: vector::Labels,
    /// The line labels, laid out at this device scale.
    placed: Option<(f32, Vec<LineLabel>)>,
}

/// A line label laid out at one anchor.
struct LineLabel {
    look: Look,
    /// Collision boxes in world pixels at the tile's zoom: one per glyph
    /// along a line.
    boxes: Vec<[f64; 4]>,
    priority: u32,
}

enum Look {
    /// Glyphs along the line, drawn once at device scale; the image's
    /// top-left corner in world pixels.
    Glyphs { image: Image, x: f64, y: f64 },
    /// Upright text (a motorway's `ref`); its top-left corner.
    Text { layout: TextLayout, x: f64, y: f64 },
}

/// Work for the host: a closure for a worker thread, or a timer.
pub enum Job {
    Spawn(Box<dyn FnOnce() -> RadarMsg + Send>),
    After(Duration, RadarMsg),
}

/// Choices that outlive the session (the original keeps them in its
/// configuration).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Prefs {
    layer: Layer,
    scheme: u8,
    arrows: bool,
    dark: bool,
}

fn prefs_path() -> PathBuf {
    crate::files::state_dir().join("weather-radar.json")
}

pub struct Radar {
    home: (f64, f64),
    server: String,
    zoom: u8,
    camera: Rc<Cell<Camera>>,
    size: Rc<Cell<(f64, f64)>>,
    images: Rc<RefCell<HashMap<TileKey, Image>>>,
    labels: Rc<RefCell<HashMap<TileKey, TileLabels>>>,
    bytes: HashMap<TileKey, Arc<[u8]>>,
    failed: HashSet<TileKey>,
    pending: HashSet<TileKey>,
    index: Option<Index>,
    fetched_at: i64,
    loading: bool,
    error: Option<&'static str>,
    frames: Vec<Frame>,
    nowcast_start: Option<usize>,
    position: usize,
    playing: bool,
    preloading: bool,
    generation: u64,
    prefs: Prefs,
    shown: bool,
    persist: bool,
    http: Option<Http>,
    carto_key: Option<String>,
    /// Dark map tiles drawn from VersaTiles, for the credit.
    versatiles: HashSet<TileKey>,
}

impl Default for Radar {
    fn default() -> Self {
        Radar::new(&Options::default(), true, false)
    }
}

impl Radar {
    /// `dark_theme`: the panel theme is dark (the map follows it until
    /// toggled). `persist`: read and keep the choices in the state dir.
    pub fn new(options: &Options, dark_theme: bool, persist: bool) -> Radar {
        let plasma_bool = |k: &str, d: bool| options.plasma(k).map_or(d, |v| v == "true");
        let saved = (persist && !cfg!(test))
            .then(|| std::fs::read(prefs_path()).ok())
            .flatten()
            .and_then(|b| serde_json::from_slice::<Prefs>(&b).ok());
        let prefs = saved.unwrap_or_else(|| Prefs {
            layer: Layer::parse(options.plasma("librewxrLayer").unwrap_or("radar")),
            scheme: options
                .plasma("librewxrColorScheme")
                .and_then(|v| v.parse().ok())
                .unwrap_or(2),
            arrows: plasma_bool("librewxrArrows", false),
            dark: match options.plasma("librewxrTheme") {
                Some("dark") => true,
                Some("light") => false,
                _ => dark_theme,
            },
        });
        let zoom = options
            .plasma("radarZoom")
            .and_then(|v| v.parse().ok())
            .unwrap_or(9u8)
            .clamp(MIN_ZOOM, MAX_ZOOM);
        let l = &options.location;
        let server = options
            .plasma("librewxrUrl")
            .map(str::trim)
            .filter(|u| u.starts_with("https://"))
            .unwrap_or(SERVER)
            .trim_end_matches('/')
            .to_owned();
        Radar {
            home: (l.latitude, l.longitude),
            server,
            zoom,
            camera: Rc::new(Cell::new(Camera::at(l.latitude, l.longitude, zoom))),
            size: Rc::new(Cell::new((516.0, 420.0))),
            images: Rc::default(),
            labels: Rc::default(),
            bytes: HashMap::new(),
            failed: HashSet::new(),
            pending: HashSet::new(),
            index: None,
            fetched_at: 0,
            loading: false,
            error: None,
            frames: Vec::new(),
            nowcast_start: None,
            position: 0,
            playing: false,
            preloading: false,
            generation: 0,
            prefs,
            shown: false,
            // Tests never touch the user's state dir.
            persist: persist && !cfg!(test),
            http: None,
            carto_key: options.carto_key.clone().filter(|k| !k.trim().is_empty()),
            versatiles: HashSet::new(),
        }
    }

    pub fn enabled(options: &Options) -> bool {
        let tabs = options.plasma("widgetVisibleTabs").unwrap_or("both");
        options.plasma("radarEnabled") != Some("false")
            && matches!(tabs, "both" | "radar")
            && options.plasma("radarProvider").unwrap_or("librewxr") == "librewxr"
    }

    /// OSM's tile policy asks for a User-Agent naming the application (not a
    /// library default); this one names the widget, not the user or the
    /// session.
    fn http(&mut self) -> Http {
        self.http
            .get_or_insert_with(|| Http::named(USER_AGENT))
            .clone()
    }

    /// The tab came on screen.
    pub fn show(&mut self, now: i64) -> Vec<Job> {
        self.shown = true;
        self.camera
            .set(Camera::at(self.home.0, self.home.1, self.zoom));
        let mut jobs: Vec<Job> = self.refresh_index(now).into_iter().collect();
        jobs.extend(self.want());
        jobs
    }

    /// The tab left the screen or the popup closed: stop, and let the
    /// decoded images go (the compressed tiles stay).
    pub fn hide(&mut self) {
        self.shown = false;
        self.stop();
        self.images.borrow_mut().clear();
        self.labels.borrow_mut().clear();
        self.versatiles.clear();
        self.failed.clear();
        self.http = None;
    }

    /// The popup's minute tick.
    pub fn minute(&mut self, now: i64) -> Vec<Job> {
        if !self.shown {
            return Vec::new();
        }
        self.refresh_index(now).into_iter().collect()
    }

    fn refresh_index(&mut self, now: i64) -> Option<Job> {
        if self.loading || (self.index.is_some() && now - self.fetched_at < INDEX_MAX_AGE) {
            return None;
        }
        self.loading = true;
        let http = self.http();
        let url = format!("{}/public/weather-maps.json", self.server);
        Some(Job::Spawn(Box::new(move || {
            let v = online().then(|| http.json(&url).ok()).flatten();
            RadarMsg::Index(v.as_ref().and_then(parse_index))
        })))
    }

    pub fn update(&mut self, m: &RadarMsg, now: i64) -> Vec<Job> {
        match m {
            RadarMsg::Moved => return self.want(),
            RadarMsg::Layer(l) => {
                self.prefs.layer = *l;
                self.stop();
                self.reframe();
                self.save();
            }
            RadarMsg::Scheme(step) => {
                let n = self.index.as_ref().map_or(0, |i| i.schemes.len());
                if n > 0 {
                    let at = self.scheme_slot().unwrap_or(0) as isize;
                    let next = (at + *step as isize).rem_euclid(n as isize) as usize;
                    self.prefs.scheme = self.index.as_ref().map_or(2, |i| i.schemes[next].0);
                    self.save();
                }
            }
            RadarMsg::Arrows => {
                self.prefs.arrows = !self.prefs.arrows;
                self.save();
            }
            RadarMsg::Dark => {
                self.prefs.dark = !self.prefs.dark;
                self.save();
            }
            RadarMsg::Seek(i) => {
                self.stop();
                self.position = (*i).min(self.frames.len().saturating_sub(1));
            }
            RadarMsg::Play => {
                if self.playing || self.preloading {
                    self.stop();
                    self.position = self.start_position();
                    self.trim_images();
                } else {
                    self.preloading = true;
                    let jobs = self.preload();
                    if !jobs.is_empty() {
                        return jobs;
                    }
                    return self.start();
                }
            }
            RadarMsg::Tick(g) => {
                if *g != self.generation || !self.playing || self.frames.is_empty() {
                    return Vec::new();
                }
                self.position = (self.position + 1) % self.frames.len();
                return vec![self.next_tick()];
            }
            RadarMsg::Index(index) => {
                self.loading = false;
                self.fetched_at = now;
                match index {
                    Some(i) => {
                        self.error = None;
                        let key = |i: &Index| (i.past.last().cloned(), i.nowcast.last().cloned());
                        let changed = self.index.as_ref().is_none_or(|old| key(old) != key(i));
                        self.index = Some(i.clone());
                        self.prune_bytes();
                        if changed {
                            let playing = self.playing;
                            self.stop();
                            self.reframe();
                            if playing {
                                self.preloading = true;
                                let jobs = self.preload();
                                return if jobs.is_empty() { self.start() } else { jobs };
                            }
                        }
                    }
                    None => {
                        if self.index.is_none() {
                            self.error = Some("Connection failed");
                        }
                    }
                }
            }
            RadarMsg::Tiles(loaded) => {
                for l in loaded {
                    self.pending.remove(&l.key);
                    if let Some(b) = &l.bytes {
                        self.bytes.insert(l.key.clone(), b.clone());
                    }
                    match &l.image {
                        Some(img) if self.shown => {
                            if l.versatiles {
                                self.versatiles.insert(l.key.clone());
                            } else {
                                self.versatiles.remove(&l.key);
                            }
                            self.images.borrow_mut().insert(l.key.clone(), img.clone());
                            if l.labels != vector::Labels::default() {
                                self.labels.borrow_mut().insert(
                                    l.key.clone(),
                                    TileLabels {
                                        tile: l.labels.clone(),
                                        placed: None,
                                    },
                                );
                            }
                        }
                        Some(_) => {}
                        None => {
                            self.failed.insert(l.key.clone());
                        }
                    }
                }
                if self.bytes.len() > KEEP_BYTES {
                    self.prune_bytes();
                }
                if self.preloading && self.pending.is_empty() {
                    return self.start();
                }
                if self.images.borrow().len() > KEEP_IMAGES && !self.preloading && !self.playing {
                    self.trim_images();
                }
                return if self.preloading || self.playing {
                    Vec::new()
                } else {
                    // The first batch was sized for a guess at the view;
                    // the map has been laid out since.
                    self.want()
                };
            }
        }
        self.want()
    }

    fn save(&self) {
        if self.persist
            && let Ok(body) = serde_json::to_vec(&self.prefs)
        {
            crate::files::save(prefs_path(), Some(body));
        }
    }

    fn scheme_slot(&self) -> Option<usize> {
        self.index
            .as_ref()?
            .schemes
            .iter()
            .position(|s| s.0 == self.prefs.scheme)
    }

    fn scheme_name(&self) -> String {
        self.scheme_slot()
            .and_then(|i| self.index.as_ref().map(|x| x.schemes[i].1.clone()))
            .unwrap_or_else(|| format!("Scheme {}", self.prefs.scheme))
    }

    /// The frames of the chosen layer, starting on the last observed one.
    fn reframe(&mut self) {
        let Some(i) = &self.index else {
            return;
        };
        if self.prefs.layer == Layer::Satellite {
            self.frames = i.satellite.clone();
            self.nowcast_start = None;
        } else {
            self.frames = i.past.clone();
            self.nowcast_start =
                (!i.nowcast.is_empty() && !i.past.is_empty()).then_some(i.past.len());
            if !i.past.is_empty() {
                self.frames.extend(i.nowcast.iter().cloned());
            }
        }
        self.position = self.start_position();
    }

    fn start_position(&self) -> usize {
        match self.nowcast_start {
            Some(n) => n - 1,
            None => self.frames.len().saturating_sub(1),
        }
    }

    fn stop(&mut self) {
        self.generation += 1;
        self.playing = false;
        self.preloading = false;
    }

    fn start(&mut self) -> Vec<Job> {
        self.preloading = false;
        if self.frames.len() < 2 {
            return Vec::new();
        }
        self.playing = true;
        self.position = (self.position + 1) % self.frames.len();
        vec![self.next_tick()]
    }

    fn next_tick(&self) -> Job {
        let last = self.position + 1 == self.frames.len()
            || self.nowcast_start.is_some_and(|n| self.position + 1 == n);
        let ms = match (self.prefs.layer == Layer::Satellite, last) {
            (false, false) => 500,
            (false, true) => 1500,
            (true, false) => 800,
            (true, true) => 2000,
        };
        Job::After(Duration::from_millis(ms), RadarMsg::Tick(self.generation))
    }

    fn base(&self) -> Source {
        if self.prefs.dark {
            Source::Dark
        } else {
            Source::Light
        }
    }

    fn radar_source(&self, f: &Frame) -> Source {
        Source::Radar {
            path: f.path.clone(),
            scheme: self.prefs.scheme,
            // Arrows contrast with the map: light on dark.
            arrows: self
                .prefs
                .arrows
                .then_some(if self.prefs.dark { "light" } else { "dark" }),
        }
    }

    /// The layers drawn for frame `position`, bottom first, with the
    /// zoom their tiles stop at and their opacity.
    fn layers(&self, position: usize) -> Vec<(Source, u8, f32)> {
        let mut out = vec![(self.base(), MAX_ZOOM, 1.0)];
        let frame = self.frames.get(position);
        let sat = |f: &Frame| Source::Satellite {
            path: f.path.clone(),
        };
        match self.prefs.layer {
            Layer::Satellite => {
                if let Some(f) = frame {
                    out.push((sat(f), SAT_NATIVE_ZOOM, OVERLAY_OPACITY));
                }
            }
            Layer::Both | Layer::Radar => {
                if self.prefs.layer == Layer::Both
                    && let Some(f) = self.index.as_ref().and_then(|i| i.satellite.last())
                {
                    out.push((sat(f), SAT_NATIVE_ZOOM, OVERLAY_OPACITY));
                }
                if let Some(f) = frame {
                    out.push((self.radar_source(f), RADAR_NATIVE_ZOOM, OVERLAY_OPACITY));
                }
            }
        }
        out
    }

    fn keys(&self, layers: &[(Source, u8, f32)]) -> Vec<TileKey> {
        let cam = self.camera.get();
        let (w, h) = self.size.get();
        let mut out = Vec::new();
        for (source, cap, _) in layers {
            let z = cam.zoom.min(*cap);
            for (_, x, y) in cam.tiles(w, h, z) {
                out.push(TileKey {
                    source: source.clone(),
                    z,
                    x,
                    y,
                });
            }
        }
        out
    }

    /// Jobs for the tiles on screen that are not here yet, one per
    /// layer so the base map shows first.
    fn want(&mut self) -> Vec<Job> {
        if !self.shown {
            return Vec::new();
        }
        let keys = self.keys(&self.layers(self.position));
        self.load(keys)
    }

    fn preload(&mut self) -> Vec<Job> {
        let mut keys = Vec::new();
        for p in 0..self.frames.len() {
            keys.extend(self.keys(&self.layers(p)));
        }
        self.load(keys)
    }

    fn load(&mut self, keys: Vec<TileKey>) -> Vec<Job> {
        let mut groups: Vec<Vec<Work>> = Vec::new();
        let host = self
            .index
            .as_ref()
            .map_or_else(|| self.server.clone(), |i| i.host.clone());
        let mut seen = HashSet::new();
        for k in keys {
            if self.images.borrow().contains_key(&k)
                || self.pending.contains(&k)
                || self.failed.contains(&k)
                || !seen.insert(k.clone())
            {
                continue;
            }
            let key = self.carto_key.as_deref();
            let base = matches!(k.source, Source::Dark | Source::Light);
            let vector = k.vector(key);
            let item = Work {
                url: k.url(&host, key),
                kept: self.bytes.get(&k).cloned(),
                // OSM asks for a local cache of at least 7 days; vector
                // tiles are kept per parent (four map tiles share one).
                disk: base.then(|| {
                    let dir = crate::files::cache_dir().join("map-tiles");
                    match vector {
                        Some((z, x, y)) => dir.join(format!("openfreemap/{z}/{x}/{y}.pbf")),
                        None if key.is_some() && k.source == Source::Dark => {
                            dir.join(format!("carto-dark/{}/{}/{}.png", k.z, k.x, k.y))
                        }
                        None => dir.join(format!("osm/{}/{}/{}.png", k.z, k.x, k.y)),
                    }
                }),
                vector,
                key: k.clone(),
            };
            match groups.iter_mut().find(|g| {
                std::mem::discriminant(&g[0].key.source) == std::mem::discriminant(&k.source)
            }) {
                Some(g) => g.push(item),
                None => groups.push(vec![item]),
            }
            self.pending.insert(k);
        }
        let http = self.http();
        groups
            .into_iter()
            .map(|g| {
                let http = http.clone();
                Job::Spawn(Box::new(move || RadarMsg::Tiles(fetch_tiles(&http, g))))
            })
            .collect()
    }

    /// Compressed tiles of frames no longer in the index go; base tiles
    /// are kept up to the bound.
    fn prune_bytes(&mut self) {
        let Some(i) = &self.index else {
            return;
        };
        let live: HashSet<&str> = i
            .past
            .iter()
            .chain(&i.nowcast)
            .chain(&i.satellite)
            .map(|f| f.path.as_str())
            .collect();
        self.bytes
            .retain(|k, _| k.source.path().is_none_or(|p| live.contains(p)));
        if self.bytes.len() > KEEP_BYTES {
            let keep: HashSet<TileKey> =
                self.keys(&self.layers(self.position)).into_iter().collect();
            self.bytes.retain(|k, _| keep.contains(k));
        }
    }

    fn trim_images(&mut self) {
        let keep: HashSet<TileKey> = self.keys(&self.layers(self.position)).into_iter().collect();
        self.images.borrow_mut().retain(|k, _| keep.contains(k));
        self.labels.borrow_mut().retain(|k, _| keep.contains(k));
        self.versatiles.retain(|k| keep.contains(k));
    }
}

/// Unit tests run the views without the network (set `CAELUM_RADAR_LIVE`
/// to let them fetch).
fn online() -> bool {
    !cfg!(test) || std::env::var_os("CAELUM_RADAR_LIVE").is_some()
}

/// A tile to load.
struct Work {
    key: TileKey,
    url: String,
    /// The compressed bytes, if kept from before.
    kept: Option<Arc<[u8]>>,
    /// The disk cache file (base map tiles).
    disk: Option<PathBuf>,
    /// The parent vector tile, for the dark map without a CARTO key.
    vector: Option<(u8, u32, u32)>,
}

fn from_disk(path: &std::path::Path) -> Option<Arc<[u8]>> {
    let age = std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()?;
    (age.as_secs() < DISK_DAYS * 86_400)
        .then(|| std::fs::read(path).ok().map(Arc::from))
        .flatten()
}

/// OpenFreeMap's tile URL template and when it was read; the TileJSON
/// names the weekly build, so it is read again after a day.
static TEMPLATE: Mutex<Option<(String, std::time::Instant)>> = Mutex::new(None);

fn vector_url(http: &Http, (z, x, y): (u8, u32, u32)) -> Result<String, Failure> {
    let mut t = TEMPLATE.lock().unwrap_or_else(|e| e.into_inner());
    if t.as_ref()
        .is_none_or(|(_, at)| at.elapsed() > Duration::from_secs(86_400))
    {
        let fresh = vector::template(&http.bytes(vector::TILEJSON)?).ok_or(Failure::Parse)?;
        *t = Some((fresh, std::time::Instant::now()));
    }
    let (template, _) = t.as_ref().ok_or(Failure::Parse)?;
    Ok(template
        .replace("{z}", &z.to_string())
        .replace("{x}", &x.to_string())
        .replace("{y}", &y.to_string()))
}

/// VersaTiles' vector tiles (Shortbread 1.1, zoom 0–14, no key): the
/// dark map's fallback while OpenFreeMap is down. Its terms ask for the
/// "© OpenStreetMap contributors" credit and for 429 answers to be
/// respected.
const VERSATILES_TILES: &str = "https://tiles.versatiles.org/tiles/osm-vector";

/// How long a server that failed as a whole is left alone.
const OUTAGE: Duration = Duration::from_secs(300);

/// The longest rest a `Retry-After` gets: a wrong or far-off date costs at
/// most this, and a server still busy then says so again.
const MAX_REST: Duration = Duration::from_secs(3600);

/// A server that may be down: after a failure that is the server's, not
/// the tile's (no connection, an unreadable TileJSON, a 429 or a 5xx; a
/// 404 is only a missing tile), it is skipped until it said it would be
/// ready (`Retry-After`, up to [`MAX_REST`]), else for [`OUTAGE`]. Without
/// this, every tile in view would wait out the 20 s timeout in turn.
struct Outage(Mutex<Option<Instant>>);

impl Outage {
    const fn new() -> Outage {
        Outage(Mutex::new(None))
    }

    fn up(&self) -> bool {
        self.up_at(Instant::now())
    }

    fn up_at(&self, now: Instant) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none_or(|until| now >= until)
    }

    fn note(&self, f: &Failure) {
        self.note_at(f, Instant::now());
    }

    /// The rest a failure at `now` asks for. A shorter one never cuts a
    /// longer rest already running (requests in flight answer late).
    fn note_at(&self, f: &Failure, now: Instant) {
        let rest = match f {
            Failure::RetryAfter(_, wait) => (*wait).min(MAX_REST),
            Failure::Network | Failure::Parse | Failure::Status(429 | 500..=599) => OUTAGE,
            Failure::Status(_) => return,
        };
        let mut until = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let end = now + rest;
        *until = Some(until.map_or(end, |u| u.max(end)));
    }
}

static OPENFREEMAP_DOWN: Outage = Outage::new();
static VERSATILES_DOWN: Outage = Outage::new();

/// Where the dark map's vector tiles come from.
struct Base<'a> {
    get: &'a (dyn Fn(&str) -> Result<Vec<u8>, Failure> + Sync),
    openfreemap: &'a (dyn Fn((u8, u32, u32)) -> Result<String, Failure> + Sync),
    down: [&'a Outage; 2],
    /// `map-tiles` in the cache: `openfreemap/` and `versatiles/`.
    dir: PathBuf,
    online: bool,
}

impl Base<'_> {
    fn path(&self, server: &str, (z, x, y): (u8, u32, u32)) -> PathBuf {
        let ext = if server == "openfreemap" {
            "pbf"
        } else {
            "mvt"
        };
        self.dir.join(format!("{server}/{z}/{x}/{y}.{ext}"))
    }

    /// Vector tile `p`: OpenFreeMap's copy on disk, else from OpenFreeMap
    /// unless it is down, else VersaTiles' copy on disk, else from
    /// VersaTiles unless it is down; `true` when it is VersaTiles'. While
    /// OpenFreeMap is up its tiles replace VersaTiles' as they are needed,
    /// so an outage leaves no lasting patchwork.
    fn tile(&self, p: (u8, u32, u32)) -> Option<(Arc<[u8]>, bool)> {
        let (ofm, vt) = (self.path("openfreemap", p), self.path("versatiles", p));
        if let Some(b) = from_disk(&ofm) {
            return Some((b, false));
        }
        let [ofm_down, vt_down] = self.down;
        if self.online && ofm_down.up() {
            match (self.openfreemap)(p).and_then(|u| (self.get)(&u)) {
                Ok(b) => {
                    let _ = crate::files::write_atomic(&ofm, &b);
                    return Some((Arc::from(b), false));
                }
                Err(f) => ofm_down.note(&f),
            }
        }
        if let Some(b) = from_disk(&vt) {
            return Some((b, true));
        }
        if self.online && vt_down.up() {
            let (z, x, y) = p;
            match (self.get)(&format!("{VERSATILES_TILES}/{z}/{x}/{y}")) {
                Ok(b) => {
                    let _ = crate::files::write_atomic(&vt, &b);
                    return Some((Arc::from(b), true));
                }
                Err(f) => vt_down.note(&f),
            }
        }
        None
    }
}

/// One download per URL in a batch: the four map tiles of a vector tile
/// share it.
type Once = Arc<std::sync::OnceLock<Option<(Arc<[u8]>, bool)>>>;

/// Fetches (or decodes kept bytes of) a batch of tiles on a few threads.
fn fetch_tiles(http: &Http, work: Vec<Work>) -> Vec<Loaded> {
    let next = AtomicUsize::new(0);
    let out = Mutex::new(Vec::with_capacity(work.len()));
    let downloads: Mutex<HashMap<PathBuf, Once>> = Mutex::new(HashMap::new());
    let base = Base {
        get: &|u| http.bytes(u),
        openfreemap: &|p| vector_url(http, p),
        down: [&OPENFREEMAP_DOWN, &VERSATILES_DOWN],
        dir: crate::files::cache_dir().join("map-tiles"),
        online: online(),
    };
    std::thread::scope(|s| {
        for _ in 0..FETCH_THREADS.min(work.len()) {
            s.spawn(|| {
                while let Some(w) = work.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let download = || -> Option<(Arc<[u8]>, bool)> {
                        if let Some(parent) = w.vector {
                            return base.tile(parent);
                        }
                        let b: Arc<[u8]> = Arc::from(http.bytes(&w.url).ok()?);
                        if let Some(path) = &w.disk {
                            let _ = crate::files::write_atomic(path, &b);
                        }
                        Some((b, false))
                    };
                    let bytes = w
                        .kept
                        .clone()
                        .map(|b| (b, false))
                        .or_else(|| {
                            if w.vector.is_none() {
                                let b = w.disk.as_deref().and_then(from_disk)?;
                                return Some((b, false));
                            }
                            None
                        })
                        .or_else(|| {
                            if !online() && w.vector.is_none() {
                                return None;
                            }
                            match &w.disk {
                                Some(path) => {
                                    let once = downloads
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .entry(path.clone())
                                        .or_default()
                                        .clone();
                                    once.get_or_init(download).clone()
                                }
                                None => download(),
                            }
                        });
                    let versatiles = bytes.as_ref().is_some_and(|b| b.1);
                    let bytes = bytes.map(|b| b.0);
                    let (image, labels, bytes) = match (w.vector, bytes) {
                        // Vector tiles are large; only the drawn tile is
                        // kept (the disk holds the bytes).
                        (Some(_), Some(b)) => {
                            let k = &w.key;
                            match vector::render(&b, k.z, k.x, k.y, 1.0) {
                                Some(t) => (Some(t.image), t.labels, None),
                                None => (None, vector::Labels::default(), None),
                            }
                        }
                        (_, b) => (
                            b.as_deref().and_then(|b| Image::from_png(b).ok()),
                            vector::Labels::default(),
                            b,
                        ),
                    };
                    out.lock().unwrap_or_else(|e| e.into_inner()).push(Loaded {
                        key: w.key.clone(),
                        bytes,
                        image,
                        labels,
                        versatiles,
                    });
                }
            });
        }
    });
    out.into_inner().unwrap_or_else(|e| e.into_inner())
}

/// The map page's colours (its `data-theme` variables).
struct MapPal {
    bg: Color,
    panel: Color,
    text: Color,
    secondary: Color,
    dim: Color,
    accent: Color,
    rail: Color,
    nowcast: (Color, Color),
    button: Color,
    border: Color,
}

fn map_pal(dark: bool) -> MapPal {
    let h = |v: u32| Color::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
    if dark {
        MapPal {
            bg: h(0x0f1117),
            panel: h(0x1a1c28),
            text: h(0xe0e0e0),
            secondary: h(0x9ca3af),
            dim: h(0x6b7280),
            accent: h(0x4ea8de),
            rail: h(0x3a3d4a),
            nowcast: (h(0x2a5a7a), h(0x1a3a4a)),
            button: Color::rgba(22, 24, 34, 235),
            border: h(0x2a2d3a),
        }
    } else {
        MapPal {
            bg: h(0xf0f2f5),
            panel: h(0xf8f9fa),
            text: h(0x333333),
            secondary: h(0x666666),
            dim: h(0x999999),
            accent: h(0x0077cc),
            rail: h(0xd0d0d0),
            nowcast: (h(0xa0c4e0), h(0xc0d8ec)),
            button: Color::rgba(255, 255, 255, 235),
            border: h(0xcccccc),
        }
    }
}

fn style(size: f32, weight: Weight) -> TextStyle {
    TextStyle {
        size,
        weight,
        ..TextStyle::default()
    }
}

/// The slippy map: tiles, the location marker, zoom and locate buttons
/// and the attribution, dragged and wheel-zoomed in place (the camera is
/// shared with [`Radar`], which hears `moved` once a gesture ends).
struct MapView {
    camera: Rc<Cell<Camera>>,
    size: Rc<Cell<(f64, f64)>>,
    images: Rc<RefCell<HashMap<TileKey, Image>>>,
    labels: Rc<RefCell<HashMap<TileKey, TileLabels>>>,
    /// The labels' text, laid out (by text and size).
    texts: HashMap<(String, u32), TextLayout>,
    layers: Vec<(Source, u8, f32)>,
    home: (f64, f64),
    moved: Msg,
    pal: MapPal,
    credit: String,
    laid: Option<TextLayout>,
}

#[derive(Default)]
struct Drag {
    last: Option<Point>,
    wheel: f32,
}

const BUTTON: f32 = 30.0;

impl MapView {
    fn zoom_in_rect() -> Rect {
        Rect::new(10.0, 10.0, BUTTON, BUTTON)
    }
    fn zoom_out_rect() -> Rect {
        Rect::new(10.0, 10.0 + BUTTON, BUTTON, BUTTON)
    }
    fn locate_rect(w: f32) -> Rect {
        Rect::new(w - 10.0 - 34.0, 10.0, 34.0, 34.0)
    }

    fn draw_tile(&self, cx: &mut PaintCx, key: &TileKey, rect: Rect, opacity: f32) {
        let images = self.images.borrow();
        if let Some(img) = images.get(key) {
            cx.painter.image(img, rect, Radii::ZERO, opacity);
            return;
        }
        // While a zoom loads, the parent tile scaled up stands in.
        let mut k = key.clone();
        let mut r = rect;
        for _ in 0..3 {
            if k.z == 0 {
                break;
            }
            let (qx, qy) = (k.x % 2, k.y % 2);
            r = Rect::new(
                r.x - qx as f32 * r.w,
                r.y - qy as f32 * r.h,
                r.w * 2.0,
                r.h * 2.0,
            );
            k = TileKey {
                z: k.z - 1,
                x: k.x / 2,
                y: k.y / 2,
                ..k
            };
            if let Some(img) = images.get(&k) {
                cx.painter.push_clip(rect);
                cx.painter.image(img, r, Radii::ZERO, opacity);
                cx.painter.pop_clip();
                return;
            }
        }
    }
}

impl MapView {
    /// The base map's labels, placed in screen space with MapLibre's
    /// collision rule: in priority order, each only where it overlaps none
    /// already placed; so never cut at a tile edge.
    fn draw_labels(&self, cx: &mut PaintCx, size: Size) {
        let labels = self.labels.borrow();
        let Some((source, cap, _)) = self.layers.first().filter(|_| !labels.is_empty()) else {
            return;
        };
        let cam = self.camera.get();
        let z = cam.zoom.min(*cap);
        let scale = cx.painter.scale();
        #[derive(Clone, Copy)]
        enum Item<'a> {
            /// A place: its point, text and text origin on screen.
            Place(&'a vector::Label, Point, &'a TextLayout, Point),
            /// A line label and its top-left corner on screen.
            Line(&'a LineLabel, f32, f32),
        }
        let mut items: Vec<(Item, Vec<[f32; 4]>, u32)> = Vec::new();
        for (rect, x, y) in cam.tiles(f64::from(size.w), f64::from(size.h), z) {
            let key = TileKey {
                source: source.clone(),
                z,
                x,
                y,
            };
            let Some(tl) = labels.get(&key) else {
                continue;
            };
            let k = rect.w / TILE as f32;
            let (tx, ty) = (f64::from(x) * TILE, f64::from(y) * TILE);
            let screen =
                |wx: f64, wy: f64| (rect.x + (wx - tx) as f32 * k, rect.y + (wy - ty) as f32 * k);
            for l in &tl.tile.points {
                let Some(t) = self.texts.get(&(l.text.clone(), l.size.to_bits())) else {
                    continue;
                };
                let (px, py) = screen(l.x, l.y);
                let p = Point::new(px, py);
                let (o, b) = vector::label_box(l, p.x, p.y, t.size.w, t.size.h);
                items.push((Item::Place(l, p, t, o), vec![b], l.priority));
            }
            for l in tl.placed.iter().filter(|p| p.0 == scale).flat_map(|p| &p.1) {
                let boxes = l
                    .boxes
                    .iter()
                    .map(|b| {
                        let (x0, y0) = screen(b[0], b[1]);
                        let (x1, y1) = screen(b[2], b[3]);
                        [x0, y0, x1, y1]
                    })
                    .collect();
                let (ox, oy) = match &l.look {
                    Look::Glyphs { x, y, .. } | Look::Text { x, y, .. } => screen(*x, *y),
                };
                items.push((Item::Line(l, ox, oy), boxes, l.priority));
            }
        }
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by_key(|&i| items[i].2);
        let boxes: Vec<Vec<[f32; 4]>> = items.iter().map(|i| i.1.clone()).collect();
        let (r, g, b) = vector::LABEL;
        let (text, halo) = (Color::rgb(r, g, b), Color::rgba(0, 0, 0, 179));
        // Whole device pixels, so a label image is copied, not resampled.
        let snap = |v: f32| (v * scale).round() / scale;
        for i in vector::place(&order, &boxes) {
            match items[i].0 {
                Item::Place(l, p, t, o) => {
                    if l.dot {
                        cx.painter.path(
                            &Rc::new(Path::circle(p, vector::DOT)),
                            None,
                            Color::rgba(r, g, b, 179),
                        );
                    }
                    let d = l.halo;
                    for (dx, dy) in [
                        (-d, 0.0),
                        (d, 0.0),
                        (0.0, -d),
                        (0.0, d),
                        (-d, -d),
                        (d, d),
                        (-d, d),
                        (d, -d),
                    ] {
                        cx.painter.text(t, Point::new(o.x + dx, o.y + dy), halo);
                    }
                    cx.painter.text(t, o, text);
                }
                Item::Line(l, x, y) => match &l.look {
                    Look::Glyphs { image, .. } => {
                        let r = Rect::new(
                            snap(x),
                            snap(y),
                            image.width() as f32 / scale,
                            image.height() as f32 / scale,
                        );
                        cx.painter.image(image, r, Radii::ZERO, 1.0);
                    }
                    Look::Text { layout, .. } => {
                        cx.painter
                            .text(layout, Point::new(x, y), vector::MOTORWAY_REF);
                    }
                },
            }
        }
    }
}

/// Lays out a tile's line labels: MapLibre's anchors for the shaped
/// text's length, kept where they fall in this tile's quadrant of the
/// vector tile, then each label: a motorway's `ref` upright at its
/// anchor, a name glyph by glyph along the line, rendered once.
fn lay_lines(
    fonts: &mut Fonts,
    key: &TileKey,
    lines: &[vector::LineText],
    scale: f32,
) -> Vec<LineLabel> {
    let q = (key.x % 2, key.y % 2);
    let origin = (f64::from(key.x - q.0) * TILE, f64::from(key.y - q.1) * TILE);
    let (qx, qy) = (q.0 as f32 * 256.0, q.1 as f32 * 256.0);
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let size = l.kind.size();
        let t = fonts.layout(&l.text, &style(size, Weight::Regular), None);
        let length = t.size.w;
        let priority = l.kind.priority() + i as u32;
        for a in vector::anchors(
            &l.line,
            l.kind.spacing(),
            l.kind.max_angle(),
            length,
            size,
            l.continued,
            512.0,
        ) {
            // The half-open quadrant: each anchor in one raster tile only.
            if !(qx..qx + 256.0).contains(&a.at.x) || !(qy..qy + 256.0).contains(&a.at.y) {
                continue;
            }
            let label = match l.kind {
                vector::LineKind::Motorway => {
                    // Centred on the anchor, `text-translate` 2 px down;
                    // the 2-pixel `text-padding` around it.
                    let x = origin.0 + f64::from(a.at.x - t.size.w / 2.0);
                    let y = origin.1 + f64::from(a.at.y - t.size.h / 2.0 + 2.0);
                    let (w, h) = (f64::from(t.size.w), f64::from(t.size.h));
                    Some(LineLabel {
                        look: Look::Text {
                            layout: t.clone(),
                            x,
                            y,
                        },
                        boxes: vec![[x - 2.0, y - 2.0, x + w + 2.0, y + h + 2.0]],
                        priority,
                    })
                }
                _ => curved(fonts, &t, l, &a, origin, scale, priority),
            };
            out.extend(label);
        }
    }
    out
}

/// A name along its line, as MapLibre's `placeGlyphsAlongLine`: each
/// glyph centred on the line at its distance from the anchor and turned
/// to its segment, the label flipped to read left to right; drawn with
/// its halo into one image.
fn curved(
    fonts: &Fonts,
    t: &TextLayout,
    l: &vector::LineText,
    a: &vector::Anchor,
    origin: (f64, f64),
    scale: f32,
    priority: u32,
) -> Option<LineLabel> {
    let line = t.lines.first()?;
    let glyphs = &t.glyphs[line.glyphs.clone()];
    let (len, h) = (t.size.w, t.size.h);
    let centre = |g: &wisp::text::Glyph| g.x + g.offset.x + g.advance / 2.0 - len / 2.0;
    let at = |off: f32, flip: bool| vector::along(&l.line, a, if flip { -off } else { off });
    let flip = at(centre(glyphs.first()?), false)?.0.x > at(centre(glyphs.last()?), false)?.0.x;
    let mut fill: Vec<Vec<Point>> = Vec::new();
    let mut boxes = Vec::new();
    let mut flat = Vec::new();
    for g in glyphs {
        let (p, angle) = at(centre(g), flip)?;
        let angle = if flip {
            angle + std::f32::consts::PI
        } else {
            angle
        };
        let (sin, cos) = angle.sin_cos();
        // From the glyph's centre on the line: `u` along it, `v` down.
        let map = |u: f32, v: f32| Point::new(p.x + u * cos - v * sin, p.y + u * sin + v * cos);
        let (hu, hv) = (g.advance / 2.0, h / 2.0);
        let corners = [map(-hu, -hv), map(hu, -hv), map(hu, hv), map(-hu, hv)];
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for c in corners {
            x0 = x0.min(c.x);
            y0 = y0.min(c.y);
            x1 = x1.max(c.x);
            y1 = y1.max(c.y);
        }
        boxes.push([
            origin.0 + f64::from(x0),
            origin.1 + f64::from(y0),
            origin.0 + f64::from(x1),
            origin.1 + f64::from(y1),
        ]);
        if g.space {
            continue;
        }
        let font = fonts.face(g.face);
        let Some(path) = font.outline(g.id) else {
            continue;
        };
        flat.clear();
        path.flatten(
            t.font_size / font.units_per_em,
            Point::ZERO,
            0.15 / scale,
            &mut flat,
        );
        for poly in flat.drain(..) {
            // Font units are y-up, from the glyph's origin on the baseline.
            fill.push(
                poly.into_iter()
                    .map(|q| map(q.x + g.offset.x - hu, line.baseline + g.offset.y - q.y - hv))
                    .collect(),
            );
        }
    }
    let (color, halo) = vector::line_label_colors(l.kind);
    let mut stroke = Vec::new();
    if let Some((w, _)) = halo {
        stroke_polylines(&fill, 2.0 * w, true, LineCap::Round, &mut stroke);
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for q in fill.iter().chain(&stroke).flatten() {
        x0 = x0.min(q.x);
        y0 = y0.min(q.y);
        x1 = x1.max(q.x);
        y1 = y1.max(q.y);
    }
    if x0 > x1 {
        return None;
    }
    let (ox, oy) = (x0.floor() - 1.0, y0.floor() - 1.0);
    let w = ((x1 - ox + 1.0) * scale).ceil() as i32;
    let hh = ((y1 - oy + 1.0) * scale).ceil() as i32;
    let dev = |polys: &[Vec<Point>]| -> Vec<Vec<Point>> {
        polys
            .iter()
            .map(|p| {
                p.iter()
                    .map(|q| Point::new((q.x - ox) * scale, (q.y - oy) * scale))
                    .collect()
            })
            .collect()
    };
    let mut px = vec![0u32; (w * hh) as usize];
    {
        let mut target = Target::new(&mut px, w, hh, w as usize);
        let mut s = Scratch::default();
        if let Some((_, hc)) = halo {
            target.fill_polys(&dev(&stroke), &Paint::Solid(hc), &mut s);
            target.fill_polys(&dev(&fill), &Paint::Solid(hc), &mut s);
        }
        target.fill_polys(&dev(&fill), &Paint::Solid(color), &mut s);
    }
    Some(LineLabel {
        look: Look::Glyphs {
            image: Image::from_premul(w as u32, hh as u32, px),
            x: origin.0 + f64::from(ox),
            y: origin.1 + f64::from(oy),
        },
        boxes,
        priority,
    })
}

impl Widget<Msg> for MapView {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let w = if bc.max.w.is_finite() {
            bc.max.w
        } else {
            516.0
        };
        let h = if bc.max.h.is_finite() {
            bc.max.h
        } else {
            420.0
        };
        self.size.set((f64::from(w), f64::from(h)));
        self.laid = Some(
            cx.fonts
                .layout(&self.credit, &style(9.0, Weight::Regular), None),
        );
        let cam = self.camera.get();
        let z = self.layers.first().map_or(cam.zoom, |l| cam.zoom.min(l.1));
        self.texts.clear();
        for (k, labels) in self.labels.borrow_mut().iter_mut() {
            if k.z != z {
                continue;
            }
            for l in &labels.tile.points {
                self.texts
                    .entry((l.text.clone(), l.size.to_bits()))
                    .or_insert_with(|| {
                        cx.fonts
                            .layout(&l.text, &style(l.size, Weight::Regular), None)
                    });
            }
            // Line labels are laid out once per tile and scale; a pan
            // only moves them.
            if !labels.tile.lines.is_empty()
                && labels.placed.as_ref().is_none_or(|p| p.0 != cx.scale)
            {
                let placed = lay_lines(cx.fonts, k, &labels.tile.lines, cx.scale);
                labels.placed = Some((cx.scale, placed));
            }
        }
        bc.constrain(Size::new(w, h))
    }

    fn paint(&self, cx: &mut PaintCx, size: Size) {
        let all = Rect::new(0.0, 0.0, size.w, size.h);
        cx.painter.push_clip(all);
        cx.painter.fill(all, Radii::ZERO, self.pal.bg);
        let cam = self.camera.get();
        let (w, h) = (f64::from(size.w), f64::from(size.h));
        for (i, (source, cap, opacity)) in self.layers.iter().enumerate() {
            let z = cam.zoom.min(*cap);
            for (rect, x, y) in cam.tiles(w, h, z) {
                let key = TileKey {
                    source: source.clone(),
                    z,
                    x,
                    y,
                };
                self.draw_tile(cx, &key, rect, *opacity);
            }
            // Labels belong to the base map, under the radar.
            if i == 0 {
                self.draw_labels(cx, size);
            }
        }
        // The location: Leaflet's blue pin, point down on the place.
        let home = Camera::at(self.home.0, self.home.1, cam.zoom);
        let n = world_size(cam.zoom);
        let mut dx = home.x - cam.x;
        if dx > n / 2.0 {
            dx -= n;
        } else if dx < -n / 2.0 {
            dx += n;
        }
        let p = Point::new(
            size.w / 2.0 + dx as f32,
            size.h / 2.0 + (home.y - cam.y) as f32,
        );
        let mut pin = Path::new();
        pin.move_to(p.x, p.y)
            .line_to(p.x - 9.0, p.y - 17.0)
            .line_to(p.x + 9.0, p.y - 17.0)
            .close();
        let pin = Rc::new(pin);
        let head = Rc::new(Path::circle(Point::new(p.x, p.y - 20.0), 10.0));
        let blue = Color::rgb(0x2a, 0x81, 0xcb);
        cx.painter.path(&pin, None, blue);
        cx.painter.path(&head, None, blue);
        cx.painter.path(
            &head,
            Some((1.5, LineCap::Butt)),
            Color::rgb(0x31, 0x74, 0xa7),
        );
        cx.painter.path(
            &Rc::new(Path::circle(Point::new(p.x, p.y - 20.0), 4.0)),
            None,
            Color::WHITE,
        );

        // Zoom buttons (top left) and locate (top right).
        let pal = &self.pal;
        let box_at = |cx: &mut PaintCx, r: Rect, radii: Radii| {
            cx.painter.fill(r, radii, pal.button);
            cx.painter.border(r, radii, 1.0, pal.border);
        };
        let (zi, zo) = (Self::zoom_in_rect(), Self::zoom_out_rect());
        box_at(
            cx,
            zi,
            Radii {
                tl: 4.0,
                tr: 4.0,
                br: 0.0,
                bl: 0.0,
            },
        );
        box_at(
            cx,
            zo,
            Radii {
                tl: 0.0,
                tr: 0.0,
                br: 4.0,
                bl: 4.0,
            },
        );
        let dim = |on: bool| if on { pal.text } else { pal.dim };
        let bar = |cx: &mut PaintCx, c: Point, vertical: bool, col: Color| {
            let r = if vertical {
                Rect::new(c.x - 1.0, c.y - 6.0, 2.0, 12.0)
            } else {
                Rect::new(c.x - 6.0, c.y - 1.0, 12.0, 2.0)
            };
            cx.painter.fill(r, Radii::ZERO, col);
        };
        let (ci, co) = (
            Point::new(zi.x + BUTTON / 2.0, zi.y + BUTTON / 2.0),
            Point::new(zo.x + BUTTON / 2.0, zo.y + BUTTON / 2.0),
        );
        bar(cx, ci, false, dim(cam.zoom < MAX_ZOOM));
        bar(cx, ci, true, dim(cam.zoom < MAX_ZOOM));
        bar(cx, co, false, dim(cam.zoom > MIN_ZOOM));
        let lr = Self::locate_rect(size.w);
        box_at(cx, lr, Radii::all(6.0));
        let c = Point::new(lr.x + 17.0, lr.y + 17.0);
        let mut cross = Path::new();
        for (a, b) in [
            ((0.0, -9.0), (0.0, -5.0)),
            ((0.0, 5.0), (0.0, 9.0)),
            ((-9.0, 0.0), (-5.0, 0.0)),
            ((5.0, 0.0), (9.0, 0.0)),
        ] {
            cross
                .move_to(c.x + a.0, c.y + a.1)
                .line_to(c.x + b.0, c.y + b.1);
        }
        cx.painter
            .path(&Rc::new(cross), Some((2.0, LineCap::Round)), pal.secondary);
        cx.painter.path(
            &Rc::new(Path::circle(c, 3.0)),
            Some((2.0, LineCap::Round)),
            pal.secondary,
        );

        // Attribution (bottom right), as the tile terms ask.
        if let Some(t) = &self.laid {
            let r = Rect::new(
                size.w - t.size.w - 8.0,
                size.h - t.size.h - 2.0,
                t.size.w + 8.0,
                t.size.h + 2.0,
            );
            cx.painter.fill(r, Radii::ZERO, pal.button.with_alpha(0.7));
            cx.painter
                .text(t, Point::new(r.x + 4.0, r.y + 1.0), pal.secondary);
        }
        cx.painter.pop_clip();
    }

    fn event(&mut self, cx: &mut EventCx<Msg>, ev: &Event, size: Size) -> bool {
        let Event::Pointer(p) = ev else {
            return false;
        };
        let cam = self.camera.get();
        let set = |cx: &mut EventCx<Msg>, c: Camera, moved: &Msg| {
            self.camera.set(c);
            cx.request_paint();
            cx.emit(moved.clone());
        };
        match p.kind {
            PointerKind::Down(MouseButton::Left) => {
                if Self::zoom_in_rect().contains(p.pos) {
                    set(cx, cam.zoomed(cam.zoom + 1, 0.0, 0.0), &self.moved);
                } else if Self::zoom_out_rect().contains(p.pos) {
                    set(
                        cx,
                        cam.zoomed(cam.zoom.saturating_sub(1), 0.0, 0.0),
                        &self.moved,
                    );
                } else if Self::locate_rect(size.w).contains(p.pos) {
                    set(
                        cx,
                        Camera::at(self.home.0, self.home.1, cam.zoom),
                        &self.moved,
                    );
                } else {
                    cx.capture_pointer();
                    cx.state::<Drag>().last = Some(p.pos);
                }
                true
            }
            PointerKind::Move if cx.has_capture() => {
                let d = cx.state::<Drag>();
                if let Some(last) = d.last.replace(p.pos) {
                    self.camera
                        .set(cam.moved(f64::from(last.x - p.pos.x), f64::from(last.y - p.pos.y)));
                    cx.request_paint();
                }
                true
            }
            PointerKind::Up(MouseButton::Left) => {
                if cx.state::<Drag>().last.take().is_some() {
                    cx.emit(self.moved.clone());
                }
                true
            }
            PointerKind::Wheel { dy, .. } => {
                // One zoom step per notch (about 40 px of scrolling).
                let d = cx.state::<Drag>();
                d.wheel += dy;
                let steps = (d.wheel / 40.0).trunc();
                if steps != 0.0 {
                    d.wheel -= steps * 40.0;
                    let zoom = (i32::from(cam.zoom) - steps as i32)
                        .clamp(i32::from(MIN_ZOOM), i32::from(MAX_ZOOM))
                        as u8;
                    if zoom != cam.zoom {
                        let (ax, ay) = (
                            f64::from(p.pos.x - size.w / 2.0),
                            f64::from(p.pos.y - size.h / 2.0),
                        );
                        set(cx, cam.zoomed(zoom, ax, ay), &self.moved);
                    }
                }
                true
            }
            _ => false,
        }
    }
}

/// The replayer's timeline: past rail, nowcast stripes, the now line, the
/// thumb and tick labels; pressing or dragging seeks.
struct Scrubber {
    times: Vec<String>,
    nowcast_start: Option<usize>,
    position: usize,
    now_at: Option<f32>,
    seek: Vec<Msg>,
    pal: MapPal,
    laid: Vec<(usize, TextLayout)>,
}

#[derive(Default)]
struct Seeking(Option<usize>);

impl Scrubber {
    const INSET: f32 = 8.0;

    fn x_of(&self, i: usize, w: f32) -> f32 {
        let n = self.times.len();
        if n < 2 {
            return Self::INSET;
        }
        Self::INSET + (w - 2.0 * Self::INSET) * i as f32 / (n - 1) as f32
    }

    fn index_at(&self, x: f32, w: f32) -> usize {
        let n = self.times.len();
        if n < 2 {
            return 0;
        }
        let f = ((x - Self::INSET) / (w - 2.0 * Self::INSET)).clamp(0.0, 1.0);
        (f * (n - 1) as f32).round() as usize
    }
}

impl Widget<Msg> for Scrubber {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let n = self.times.len();
        let w = if bc.max.w.is_finite() {
            bc.max.w
        } else {
            300.0
        };
        // Every k-th label, k as small as lets the widest label fit (the
        // original's fixed 1/2/3 overlaps at this width); the last one
        // too when it has room.
        let widest = self
            .times
            .iter()
            .map(|t| cx.fonts.measure(t, &style(10.0, Weight::SemiBold), None).w)
            .fold(0.0, f32::max);
        let spacing = (w - 2.0 * Self::INSET) / n.saturating_sub(1).max(1) as f32;
        let step = [1, 2, 3, 4, 6, 8, 12]
            .into_iter()
            .find(|k| spacing * *k as f32 >= widest + 8.0)
            .unwrap_or(n.max(1));
        let mut shown: Vec<usize> = (0..n).step_by(step).collect();
        if let Some(&last) = shown.last()
            && last + 1 < n
            && (n - 1 - last) as f32 * spacing >= widest + 8.0
        {
            shown.push(n - 1);
        }
        self.laid = shown
            .into_iter()
            .map(|i| {
                let weight = if i == self.position {
                    Weight::SemiBold
                } else {
                    Weight::Regular
                };
                (
                    i,
                    cx.fonts.layout(&self.times[i], &style(10.0, weight), None),
                )
            })
            .collect();
        bc.constrain(Size::new(w, 44.0))
    }

    fn paint(&self, cx: &mut PaintCx, size: Size) {
        let n = self.times.len();
        if n == 0 {
            return;
        }
        let pal = &self.pal;
        let (x0, x1) = (Self::INSET, size.w - Self::INSET);
        let y = 13.0;
        let split = self.nowcast_start.map_or(x1, |s| self.x_of(s, size.w));
        cx.painter.fill(
            Rect::new(x0, y - 2.0, split - x0, 4.0),
            Radii::all(2.0),
            pal.rail,
        );
        if self.nowcast_start.is_some() {
            let mut x = split;
            let mut odd = false;
            while x < x1 {
                let c = if odd { pal.nowcast.1 } else { pal.nowcast.0 };
                cx.painter.fill(
                    Rect::new(x, y - 2.0, (x1 - x).min(4.0), 4.0),
                    Radii::ZERO,
                    c,
                );
                x += 4.0;
                odd = !odd;
            }
            cx.painter.fill(
                Rect::new(split - 1.0, y - 2.0, 2.0, 4.0),
                Radii::ZERO,
                pal.accent,
            );
        }
        if let Some(f) = self.now_at {
            let x = x0 + (x1 - x0) * f;
            cx.painter.fill(
                Rect::new(x - 1.0, 4.0, 2.0, 22.0),
                Radii::all(1.0),
                Color::rgb(0xe0, 0x5c, 0x5c),
            );
        }
        let tx = self.x_of(self.position, size.w);
        let thumb = Rect::new(tx - 7.0, y - 7.0, 14.0, 14.0);
        cx.painter.fill(thumb, Radii::all(7.0), pal.accent);
        cx.painter.border(thumb, Radii::all(7.0), 2.0, Color::WHITE);
        for (i, t) in &self.laid {
            let nowcast = self.nowcast_start.is_some_and(|s| *i >= s);
            let c = if *i == self.position || nowcast {
                pal.accent
            } else {
                pal.dim
            };
            let x =
                (self.x_of(*i, size.w) - t.size.w / 2.0).clamp(0.0, (size.w - t.size.w).max(0.0));
            cx.painter.text(t, Point::new(x, 28.0), c);
        }
    }

    fn event(&mut self, cx: &mut EventCx<Msg>, ev: &Event, size: Size) -> bool {
        let Event::Pointer(p) = ev else {
            return false;
        };
        let seek = |cx: &mut EventCx<Msg>, i: usize, seek: &[Msg]| {
            let s = cx.state::<Seeking>();
            if s.0 != Some(i) {
                s.0 = Some(i);
                if let Some(m) = seek.get(i) {
                    cx.emit(m.clone());
                }
            }
        };
        match p.kind {
            PointerKind::Down(MouseButton::Left) => {
                cx.capture_pointer();
                cx.state::<Seeking>().0 = None;
                seek(cx, self.index_at(p.pos.x, size.w), &self.seek);
                true
            }
            PointerKind::Move if cx.has_capture() => {
                seek(cx, self.index_at(p.pos.x, size.w), &self.seek);
                true
            }
            PointerKind::Up(MouseButton::Left) => true,
            _ => false,
        }
    }
}

/// A three-way pill like the popup's tabs.
pub fn pills(items: Vec<(bool, &str, Msg)>, text_color: Color) -> Element<Msg> {
    let cells = items
        .into_iter()
        .map(|(active, name, m)| {
            let mut label =
                text(name.to_owned()).color(text_color.with_alpha(if active { 1.0 } else { 0.42 }));
            if active {
                label = label.bold();
            }
            // A button sizes its content loosely, so the pill sits behind it.
            let pill = container(spacer()).radius(14.0).background(if active {
                text_color.with_alpha(0.17)
            } else {
                Color::rgba(0, 0, 0, 0)
            });
            let press = button(label).ghost().padding(0.0).radius(14.0).on_press(m);
            Element::new(stack(vec![
                Element::new(pill).fill(),
                Element::new(press).fill(),
            ]))
            .fill()
        })
        .collect();
    Element::new(
        container(Element::new(row(cells).gap(0.0)).fill())
            .padding(3.0)
            .radius(17.0)
            .background(text_color.with_alpha(0.07)),
    )
    .fill_width()
    .height(34.0)
}

fn clock(t: i64, units: Units) -> String {
    units.clock(Local::from_unix(t, local_offset(t)).minute)
}

/// The tab's body.
fn map_view(r: &Radar, moved: Msg) -> MapView {
    let layers = r.layers(r.position);
    // The credit names the servers of the tiles drawn in view.
    let fallback = {
        let images = r.images.borrow();
        r.keys(&layers[..1])
            .iter()
            .filter(|k| images.contains_key(*k))
            .map(|k| r.versatiles.contains(k))
            .fold((false, false), |(vt, ofm), v| (vt || v, ofm || !v))
    };
    let credit = match (r.prefs.dark, r.carto_key.is_some(), fallback) {
        (true, true, _) => "© OpenStreetMap contributors © CARTO | LibreWXR",
        (true, false, (true, false)) => "VersaTiles © OpenStreetMap contributors | LibreWXR",
        (true, false, (true, true)) => {
            "OpenFreeMap © OpenMapTiles, VersaTiles © OpenStreetMap contributors | LibreWXR"
        }
        (true, false, _) => "OpenFreeMap © OpenMapTiles Data from OpenStreetMap | LibreWXR",
        (false, ..) => "© OpenStreetMap contributors | LibreWXR",
    };
    MapView {
        camera: r.camera.clone(),
        size: r.size.clone(),
        images: r.images.clone(),
        labels: r.labels.clone(),
        texts: HashMap::new(),
        layers,
        home: r.home,
        moved,
        pal: map_pal(r.prefs.dark),
        credit: credit.to_owned(),
        laid: None,
    }
}

pub fn view(
    r: &Radar,
    units: Units,
    fg: Color,
    now: i64,
    msg: &dyn Fn(RadarMsg) -> Msg,
) -> Element<Msg> {
    let pal = map_pal(r.prefs.dark);
    let layer = r.prefs.layer;
    let layers = pills(
        Layer::ALL
            .iter()
            .map(|(l, name)| (*l == layer, *name, msg(RadarMsg::Layer(*l))))
            .collect(),
        fg,
    );

    let mut options: Vec<Element<Msg>> = Vec::new();
    let small = |s: &str| text(s.to_owned()).size(11.0).color(fg.with_alpha(0.72));
    if layer != Layer::Satellite {
        options.push(small("Radar color scheme:").into());
        options.push(
            button(text("‹").color(fg))
                .ghost()
                .padding((0.0, 6.0))
                .on_press(msg(RadarMsg::Scheme(-1)))
                .into(),
        );
        options.push(text(r.scheme_name()).size(11.0).color(fg).into());
        options.push(
            button(text("›").color(fg))
                .ghost()
                .padding((0.0, 6.0))
                .on_press(msg(RadarMsg::Scheme(1)))
                .into(),
        );
    }
    options.push(spacer());
    if layer != Layer::Satellite {
        let m = msg(RadarMsg::Arrows);
        options.push(
            switch(r.prefs.arrows, "Wind arrows")
                .on_change(move |_| m.clone())
                .into(),
        );
    }
    let m = msg(RadarMsg::Dark);
    options.push(
        switch(r.prefs.dark, "Dark map")
            .on_change(move |_| m.clone())
            .into(),
    );
    let options = Element::new(row(options).gap(4.0).align(Align::Center)).fill_width();

    let map = map_view(r, msg(RadarMsg::Moved));

    let playing = r.playing || r.preloading;
    let accent = pal.accent;
    let glyph = canvas(move |cx, s| {
        let c = Point::new(s.w / 2.0, s.h / 2.0);
        cx.painter
            .path(&Rc::new(Path::circle(c, 16.0)), None, accent);
        if playing {
            for dx in [-3.5, 3.0] {
                cx.painter.fill(
                    Rect::new(c.x + dx - 1.75 + 0.5, c.y - 6.0, 3.5, 12.0),
                    Radii::ZERO,
                    Color::WHITE,
                );
            }
        } else {
            let mut t = Path::new();
            t.move_to(c.x - 4.0, c.y - 7.0)
                .line_to(c.x + 6.0, c.y)
                .line_to(c.x - 4.0, c.y + 7.0)
                .close();
            cx.painter.path(&Rc::new(t), None, Color::WHITE);
        }
    });
    let play = button(Element::new(glyph).size_px(32.0, 32.0))
        .ghost()
        .padding(0.0)
        .radius(16.0)
        .on_press(msg(RadarMsg::Play));

    let n = r.frames.len();
    let now_at = (n >= 2)
        .then(|| (r.frames[0].time, r.frames[n - 1].time))
        .filter(|(a, b)| now > *a && now < *b)
        .map(|(a, b)| (now - a) as f32 / (b - a) as f32);
    let scrubber = Scrubber {
        times: r.frames.iter().map(|f| clock(f.time, units)).collect(),
        nowcast_start: r.nowcast_start,
        position: r.position,
        now_at,
        seek: (0..n).map(|i| msg(RadarMsg::Seek(i))).collect(),
        pal: map_pal(r.prefs.dark),
        laid: Vec::new(),
    };
    let stamp: Element<Msg> = match (r.error, r.frames.get(r.position)) {
        (Some(e), _) => text(e).size(13.0).color(pal.text).into(),
        (None, None) if r.loading => text("Loading frame…").size(13.0).color(pal.text).into(),
        (None, None) => text(if layer == Layer::Satellite {
            "No satellite data"
        } else {
            "No radar data"
        })
        .size(13.0)
        .color(pal.text)
        .into(),
        (None, Some(f)) => {
            let mut parts: Vec<Element<Msg>> = vec![
                text(clock(f.time, units))
                    .size(13.0)
                    .bold()
                    .color(pal.text)
                    .into(),
            ];
            if r.nowcast_start.is_some_and(|s| r.position >= s) {
                parts.push(text("Forecast").size(11.0).color(pal.accent).into());
            }
            row(parts).gap(4.0).align(Align::Center).into()
        }
    };
    let replayer = Element::new(
        container(
            Element::new(
                row(vec![
                    play.into(),
                    Element::new(scrubber).fill_width(),
                    stamp.width(86.0),
                ])
                .gap(12.0)
                .align(Align::Center),
            )
            .fill_width(),
        )
        .padding(Insets {
            top: 8.0,
            right: 12.0,
            bottom: 2.0,
            left: 12.0,
        })
        .background(pal.panel),
    )
    .fill_width();

    Element::new(column(vec![layers, options, Element::new(map).fill(), replayer]).gap(4.0)).fill()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn index() -> Index {
        let v: Value = serde_json::from_str(
            r#"{"version":"2.0","generated":1797076696,"host":"https://api.librewxr.net",
            "radar":{"past":[{"time":1797075600,"path":"/v2/radar/1797075600"},{"time":1797076200,"path":"/v2/radar/1797076200"}],
            "nowcast":[{"time":1797076800,"path":"/v2/radar/1797076800"}],
            "colorSchemes":[{"id":1,"name":"Rainviewer Original"},{"id":0,"name":"Black and White"},{"id":2,"name":"Universal Blue"}]},
            "satellite":{"infrared":[{"time":1797073200,"path":"/v2/satellite/1797073200"}]}}"#,
        )
        .unwrap();
        parse_index(&v).unwrap()
    }

    #[test]
    fn index_and_urls() {
        let i = index();
        assert_eq!(i.host, SERVER);
        assert_eq!(
            (i.past.len(), i.nowcast.len(), i.satellite.len()),
            (2, 1, 1)
        );
        assert_eq!(i.schemes[0], (0, "Black and White".into()));
        let k = |source| TileKey {
            source,
            z: 9,
            x: 133,
            y: 194,
        };
        assert_eq!(
            k(Source::Radar {
                path: "/v2/radar/1".into(),
                scheme: 2,
                arrows: Some("light")
            })
            .url(&i.host, None),
            "https://api.librewxr.net/v2/radar/1/256/9/133/194/2/1_1.png?arrows=light"
        );
        assert_eq!(
            k(Source::Satellite {
                path: "/v2/satellite/1".into()
            })
            .url(&i.host, None),
            "https://api.librewxr.net/v2/satellite/1/256/9/133/194/0/0_0.png"
        );
        // Without a CARTO key the dark map is drawn from the OpenFreeMap
        // vector tile one zoom up (its URL comes from the TileJSON).
        assert_eq!(k(Source::Dark).url("", None), "");
        assert_eq!(k(Source::Dark).vector(None), Some((8, 66, 97)));
        assert_eq!(k(Source::Dark).vector(Some("K")), None);
        assert_eq!(k(Source::Light).vector(None), None);
        assert_eq!(
            k(Source::Light).url("", None),
            "https://tile.openstreetmap.org/9/133/194.png"
        );
        assert_eq!(
            k(Source::Dark).url("", Some("K")),
            "https://basemaps.cartocdn.com/rastertiles/dark_all/9/133/194.png?key=K"
        );
        let bad: Value =
            serde_json::from_str(r#"{"host":"http://evil","radar":{"past":[]}}"#).unwrap();
        assert_eq!(
            parse_index(&bad).unwrap().host,
            SERVER,
            "only an HTTPS host is used"
        );
    }

    #[test]
    fn camera_tiles_and_zoom() {
        // Detroit at z9 lies in tile (137, 189).
        let c = Camera::at(42.3314, -83.0458, 9);
        assert_eq!(((c.x / TILE) as u32, (c.y / TILE) as u32), (137, 189));
        let tiles = c.tiles(516.0, 420.0, 9);
        assert!(tiles.iter().any(|t| (t.1, t.2) == (137, 189)));
        assert!(tiles.len() <= 4 * 3);
        // Satellite tiles stop at z6: one z6 tile covers 8 z9 tiles.
        let sat = c.tiles(516.0, 420.0, SAT_NATIVE_ZOOM);
        assert!(sat.len() <= 4 && sat.iter().all(|t| t.0.w == 2048.0));
        // Zooming about a point keeps that point still.
        let z = c.zoomed(10, 100.0, -50.0);
        assert!(((z.x - 100.0) - (c.x + 100.0) * 2.0 + 200.0).abs() < 1e-9);
        assert_eq!(c.zoomed(40, 0.0, 0.0).zoom, MAX_ZOOM);
        // Panning past the date line wraps.
        let w = Camera {
            x: 10.0,
            y: 300.0,
            zoom: 3,
        }
        .moved(-20.0, 0.0);
        assert!((w.x - (world_size(3) - 10.0)).abs() < 1e-9);
    }

    /// The map alone in a window, over `r`'s state.
    struct MapApp(Radar);

    impl App for MapApp {
        type Message = Msg;
        fn update(&mut self, _: Msg, _: &mut Ctx<Msg>) {}
        fn view(&self, _: WindowId) -> Element<Msg> {
            Element::new(map_view(&self.0, Msg::Redraw)).fill()
        }
    }

    fn map_window(r: Radar) -> wisp::Headless<MapApp> {
        let opts = WindowOptions::new("map").size(516.0, 420.0);
        wisp::Headless::new(MapApp(r), opts, 1.0)
    }

    #[test]
    fn the_zoom_buttons_and_the_wheel_stop_at_15() {
        let r = Radar::default();
        r.camera.set(Camera::at(0.0, 0.0, 13));
        let camera = r.camera.clone();
        let mut h = map_window(r);
        let w = WindowId::MAIN;
        let plus = MapView::zoom_in_rect().center();
        for _ in 0..4 {
            h.click(w, plus);
        }
        assert_eq!(camera.get().zoom, MAX_ZOOM);
        assert_eq!(MAX_ZOOM, 15);
        camera.set(Camera::at(0.0, 0.0, 12));
        let mid = Point::new(258.0, 210.0);
        for _ in 0..10 {
            h.pointer(w, PointerKind::Wheel { dx: 0.0, dy: -40.0 }, mid);
        }
        assert_eq!(camera.get().zoom, 15);
        // One notch out goes to 14.
        h.pointer(w, PointerKind::Wheel { dx: 0.0, dy: 40.0 }, mid);
        assert_eq!(camera.get().zoom, 14);
    }

    /// Past zoom 12 the radar tile is scaled up under the same camera as
    /// the base map: a mark at 0°, 0° in a zoom-12 radar tile covers the
    /// same screen pixels as a mark there in the zoom-14 base tile.
    #[test]
    fn the_radar_stays_on_the_base_map_past_its_zoom() {
        let mut r = Radar::default();
        r.update(&RadarMsg::Index(Some(index())), 0);
        r.camera.set(Camera::at(0.0, 0.0, 14));
        let layers = r.layers(r.position);
        assert_eq!(
            layers.iter().map(|l| l.1).collect::<Vec<_>>(),
            vec![MAX_ZOOM, RADAR_NATIVE_ZOOM]
        );
        let (w, h) = (516.0, 420.0);
        let tile = |source: &Source, z: u8, x: u32, y: u32, mark: u32, paint: u32| {
            // `mark` × `mark` source pixels at the tile's top-left corner.
            let px: Vec<u8> = (0..256 * 256)
                .flat_map(|i| {
                    let on =
                        x == 1 << (z - 1) && y == 1 << (z - 1) && i % 256 < mark && i / 256 < mark;
                    let c = if on {
                        paint
                    } else if *source == Source::Dark {
                        0x222222ff
                    } else {
                        0
                    };
                    c.to_be_bytes()
                })
                .collect();
            Image::from_rgba(256, 256, &px)
        };
        {
            let mut images = r.images.borrow_mut();
            for (source, cap, _) in &layers {
                let z = (*cap).min(14);
                for (_, x, y) in r.camera.get().tiles(w, h, z) {
                    let key = TileKey {
                        source: source.clone(),
                        z,
                        x,
                        y,
                    };
                    // Green on the base map (8 px at 14), red radar (2 px at 12).
                    let img = match source {
                        Source::Dark => tile(source, z, x, y, 8, 0x00c800ff),
                        _ => tile(source, z, x, y, 2, 0xff0000ff),
                    };
                    images.insert(key, img);
                }
            }
        }
        let mut hl = map_window(r);
        hl.settle();
        let px = |x, y| hl.pixel(WindowId::MAIN, x, y).unwrap();
        // 0°, 0° is the view's centre, (258, 210); both marks cover
        // [258, 266) × [210, 218). Radar at 0.8 over green.
        let both = px(261, 213);
        assert!(
            both.r > 190 && both.g < 60,
            "radar over the green mark: {both:?}"
        );
        let both = px(263, 215);
        assert!(both.r > 190 && both.g < 60, "{both:?}");
        // Beyond both marks: the base map's grey, no radar.
        let grey = px(270, 222);
        assert_eq!((grey.r, grey.g, grey.b), (0x22, 0x22, 0x22));
        let grey = px(254, 206);
        assert_eq!((grey.r, grey.g, grey.b), (0x22, 0x22, 0x22));
    }

    /// The fallback order with a fake network: OpenFreeMap down sends
    /// tiles to VersaTiles and leaves OpenFreeMap alone for a while; a
    /// missing tile is not an outage; a 429 rests VersaTiles; disk copies
    /// come first, OpenFreeMap's before VersaTiles'.
    #[test]
    fn the_dark_map_falls_back_to_versatiles() {
        let dir = crate::sensors::scratch_dir("map-fallback");
        let calls: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let answers: Mutex<HashMap<&str, Result<Vec<u8>, Failure>>> = Mutex::new(HashMap::new());
        let get = |u: &str| {
            calls.lock().unwrap().push(u.to_owned());
            let server = if u.starts_with(VERSATILES_TILES) {
                "vt"
            } else {
                "ofm"
            };
            answers
                .lock()
                .unwrap()
                .get(server)
                .cloned()
                .unwrap_or(Err(Failure::Network))
        };
        let ofm_url = |(z, x, y): (u8, u32, u32)| Ok(format!("https://ofm/{z}/{x}/{y}.pbf"));
        let (ofm_down, vt_down) = (Outage::new(), Outage::new());
        let base = Base {
            get: &get,
            openfreemap: &ofm_url,
            down: [&ofm_down, &vt_down],
            dir: dir.clone(),
            online: true,
        };
        let set = |server, a: Result<Vec<u8>, Failure>| {
            answers.lock().unwrap().insert(server, a);
        };
        let took = || std::mem::take(&mut *calls.lock().unwrap());

        // OpenFreeMap refuses: VersaTiles' tile, written to its own dir.
        set("ofm", Err(Failure::Network));
        set("vt", Ok(b"vt-1".to_vec()));
        assert_eq!(base.tile((14, 1, 2)), Some((Arc::from(&b"vt-1"[..]), true)));
        assert_eq!(took().len(), 2);
        assert!(dir.join("versatiles/14/1/2.mvt").exists());
        // Marked down: the next tile goes straight to VersaTiles, and the
        // first now comes from disk.
        assert_eq!(base.tile((14, 1, 3)).map(|t| t.1), Some(true));
        assert_eq!(took(), [format!("{VERSATILES_TILES}/14/1/3")]);
        assert_eq!(base.tile((14, 1, 2)).map(|t| t.1), Some(true));
        assert!(took().is_empty());

        // Back up (a fresh mark): OpenFreeMap replaces VersaTiles' copy.
        let ofm_up = Outage::new();
        let base = Base {
            down: [&ofm_up, &vt_down],
            ..base
        };
        set("ofm", Ok(b"ofm-1".to_vec()));
        assert_eq!(
            base.tile((14, 1, 2)),
            Some((Arc::from(&b"ofm-1"[..]), false))
        );
        assert_eq!(took(), ["https://ofm/14/1/2.pbf"]);
        assert_eq!(
            base.tile((14, 1, 2)).map(|t| t.1),
            Some(false),
            "now from disk"
        );
        assert!(took().is_empty());

        // A 404 is one missing tile: VersaTiles is asked, OpenFreeMap stays up.
        set("ofm", Err(Failure::Status(404)));
        set("vt", Err(Failure::Status(429)));
        assert_eq!(base.tile((14, 5, 5)), None);
        assert_eq!(took().len(), 2);
        assert!(ofm_up.up() && !vt_down.up(), "429 rests VersaTiles");
        assert_eq!(base.tile((14, 5, 6)), None);
        assert_eq!(
            took(),
            ["https://ofm/14/5/6.pbf"],
            "VersaTiles is left alone"
        );
        // A 5xx is an outage too; offline, nothing is asked.
        set("ofm", Err(Failure::Status(503)));
        base.tile((14, 5, 7));
        assert!(!ofm_up.up());
        let off = Base {
            online: false,
            down: [&Outage::new(), &Outage::new()],
            ..base
        };
        assert_eq!(off.tile((14, 9, 9)), None);
        assert!(took().len() == 1, "only the 503 above");
    }

    /// A 429 or 503 with `Retry-After` rests the server as long as it
    /// asks, up to an hour; without one, 5 minutes.
    #[test]
    fn a_busy_server_rests_as_long_as_it_asks() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let rest = |f: Failure| {
            let o = Outage::new();
            o.note_at(&f, t0);
            // The first instant it is up again, to the second.
            (0..=7200).map(s).find(|&d| o.up_at(t0 + d))
        };
        assert_eq!(rest(Failure::RetryAfter(429, s(90))), Some(s(90)));
        assert_eq!(
            rest(Failure::RetryAfter(503, s(2 * 86_400))),
            Some(MAX_REST)
        );
        assert_eq!(
            rest(Failure::RetryAfter(429, Duration::ZERO)),
            Some(Duration::ZERO)
        );
        assert_eq!(rest(Failure::Status(503)), Some(OUTAGE));
        assert_eq!(rest(Failure::Network), Some(OUTAGE));
        assert_eq!(rest(Failure::Status(404)), Some(Duration::ZERO));
        // A late, shorter answer leaves the longer rest running.
        let o = Outage::new();
        o.note_at(&Failure::Network, t0);
        o.note_at(&Failure::RetryAfter(429, s(10)), t0 + s(1));
        assert!(!o.up_at(t0 + s(60)) && o.up_at(t0 + OUTAGE));
        // The fallback asks VersaTiles while OpenFreeMap rests.
        let dir = crate::sensors::scratch_dir("map-retry-after");
        let get = |u: &str| {
            if u.starts_with(VERSATILES_TILES) {
                Ok(b"vt".to_vec())
            } else {
                Err(Failure::RetryAfter(503, s(120)))
            }
        };
        let ofm_url = |(z, x, y): (u8, u32, u32)| Ok(format!("https://ofm/{z}/{x}/{y}.pbf"));
        let (ofm_down, vt_down) = (Outage::new(), Outage::new());
        let base = Base {
            get: &get,
            openfreemap: &ofm_url,
            down: [&ofm_down, &vt_down],
            dir,
            online: true,
        };
        assert_eq!(base.tile((14, 1, 2)).map(|t| t.1), Some(true));
        let now = Instant::now();
        assert!(!ofm_down.up_at(now + s(100)) && ofm_down.up_at(now + s(121)));
    }

    #[test]
    fn the_credit_names_the_servers_in_view() {
        let r = Radar::default();
        let credit = |r: &Radar| map_view(r, Msg::Redraw).credit;
        assert!(credit(&r).starts_with("OpenFreeMap"));
        let mut r = r;
        let keys = r.keys(&r.layers(r.position)[..1]);
        let draw = |r: &Radar, k: &TileKey| {
            let image = Image::from_rgba(1, 1, &[0; 4]);
            r.images.borrow_mut().insert(k.clone(), image);
        };
        // Only drawn tiles count: one from VersaTiles, the rest loading.
        r.versatiles.insert(keys[0].clone());
        draw(&r, &keys[0]);
        assert_eq!(
            credit(&r),
            "VersaTiles © OpenStreetMap contributors | LibreWXR"
        );
        for k in &keys {
            draw(&r, k);
        }
        assert!(credit(&r).starts_with("OpenFreeMap © OpenMapTiles, VersaTiles"));
        r.versatiles.extend(keys);
        assert_eq!(
            credit(&r),
            "VersaTiles © OpenStreetMap contributors | LibreWXR"
        );
    }

    /// Line labels with real fonts: each anchor of a line that crosses
    /// two raster tiles is drawn by exactly one of them, and a line drawn
    /// right to left still reads left to right.
    #[test]
    fn line_labels_split_between_tiles_and_read_upright() {
        let mut fonts = Fonts::system();
        let line = vector::LineText {
            line: vec![Point::new(0.0, 100.0), Point::new(512.0, 100.0)],
            text: "MAIN STREET".into(),
            kind: vector::LineKind::Road,
            continued: true,
        };
        let key = |x| TileKey {
            source: Source::Dark,
            z: 15,
            x,
            y: 0,
        };
        let left = lay_lines(&mut fonts, &key(0), std::slice::from_ref(&line), 1.0);
        let right = lay_lines(&mut fonts, &key(1), std::slice::from_ref(&line), 1.0);
        let t = fonts.layout("MAIN STREET", &style(10.0, Weight::Regular), None);
        let all = vector::anchors(
            &line.line,
            350.0,
            line.kind.max_angle(),
            t.size.w,
            10.0,
            true,
            512.0,
        );
        assert_eq!(left.len() + right.len(), all.len());
        assert_eq!(
            (left.len(), right.len()),
            (1, 0),
            "175 px in: the left tile's"
        );
        let Look::Glyphs { image, .. } = &left[0].look else {
            panic!("a road name is drawn along its line");
        };
        assert!(image.pixels().iter().any(|p| p >> 24 > 200), "glyphs drawn");
        assert_eq!(left[0].boxes.len(), t.glyphs.len());
        // Reversed, the first glyph's box is still the leftmost.
        let mut back = line.clone();
        back.line.reverse();
        let rev = lay_lines(&mut fonts, &key(1), &[back], 1.0);
        let l = rev.first().expect("anchored");
        assert!(l.boxes[0][0] < l.boxes[l.boxes.len() - 1][0], "upright");
        // A motorway's ref is upright text with one box.
        let m = vector::LineText {
            text: "A 100".into(),
            kind: vector::LineKind::Motorway,
            ..line
        };
        let refs = lay_lines(&mut fonts, &key(0), &[m], 1.0);
        assert!(matches!(refs[0].look, Look::Text { .. }) && refs[0].boxes.len() == 1);
    }

    /// Both servers over the network, one vector tile of Berlin each:
    /// OpenFreeMap while it is up, VersaTiles once it is marked down.
    /// `cargo test -p caelum-shell --lib both_map_servers_live -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore]
    fn both_map_servers_live() {
        let http = Http::named(USER_AGENT);
        let dir = crate::sensors::scratch_dir("map-live");
        let p = (14u8, 8802u32, 5374u32);
        for openfreemap in [true, false] {
            let (ofm_down, vt_down) = (Outage::new(), Outage::new());
            if !openfreemap {
                ofm_down.note(&Failure::Network);
            }
            let base = Base {
                get: &|u| http.bytes(u),
                openfreemap: &|p| vector_url(&http, p),
                down: [&ofm_down, &vt_down],
                dir: dir.join(if openfreemap { "up" } else { "down" }),
                online: true,
            };
            let (bytes, versatiles) = base.tile(p).expect("a tile");
            assert_eq!(versatiles, !openfreemap);
            let t = vector::render(&bytes, 15, p.1 * 2, p.2 * 2, 1.0).expect("drawn");
            eprintln!(
                "versatiles {versatiles}: {} bytes, {} named lines, {} places",
                bytes.len(),
                t.labels.lines.len(),
                t.labels.points.len()
            );
            assert!(!t.labels.lines.is_empty());
        }
    }

    /// Real tiles from both servers, drawn as the popup draws them:
    /// `CAELUM_MAP_SAMPLES=<dir>` with OpenFreeMap's `o-13-4401-2687.pbf`
    /// and VersaTiles' `v-14-8802-5374.mvt` (Berlin);
    /// `CAELUM_WEATHER_SHOTS=<dir>` saves the two maps.
    #[test]
    #[ignore]
    fn real_tiles_from_both_servers() {
        let samples = std::path::PathBuf::from(
            std::env::var_os("CAELUM_MAP_SAMPLES").expect("CAELUM_MAP_SAMPLES"),
        );
        let shots = std::env::var_os("CAELUM_WEATHER_SHOTS").map(std::path::PathBuf::from);
        for (file, (vz, vx, vy), versatiles) in [
            ("o-13-4401-2687.pbf", (13u8, 4401u32, 2687u32), false),
            ("v-14-8802-5374.mvt", (14, 8802, 5374), true),
        ] {
            let pbf = std::fs::read(samples.join(file)).expect("sample tile");
            let mut r = Radar::default();
            let z = vz + 1;
            // The view's centre is the vector tile's centre.
            let n = f64::from(1u32 << z) * TILE;
            let (cx, cy) = (f64::from(vx * 2 + 1) * TILE, f64::from(vy * 2 + 1) * TILE);
            r.camera.set(Camera {
                x: cx,
                y: cy,
                zoom: z,
            });
            assert!(cx < n && cy < n);
            let mut lines = 0;
            for (x, y) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let key = TileKey {
                    source: Source::Dark,
                    z,
                    x: vx * 2 + x,
                    y: vy * 2 + y,
                };
                let t = vector::render(&pbf, z, key.x, key.y, 1.0).expect("drawn");
                lines += t.labels.lines.len();
                r.images.borrow_mut().insert(key.clone(), t.image);
                r.labels.borrow_mut().insert(
                    key.clone(),
                    TileLabels {
                        tile: t.labels,
                        placed: None,
                    },
                );
                if versatiles {
                    r.versatiles.insert(key);
                }
            }
            assert!(lines > 0, "{file}: named lines");
            let labels = r.labels.clone();
            let h = map_window(r);
            let placed: usize = labels
                .borrow()
                .values()
                .map(|l| l.placed.as_ref().map_or(0, |p| p.1.len()))
                .sum();
            eprintln!("{file}: {lines} named lines, {placed} line labels laid out");
            assert!(placed > 0, "{file}: line labels");
            if let Some(dir) = &shots {
                let name = if versatiles {
                    "map-versatiles.png"
                } else {
                    "map-openfreemap.png"
                };
                h.save_png(WindowId::MAIN, dir.join(name)).unwrap();
            }
        }
    }

    #[test]
    fn frames_play_and_fetch_only_while_shown() {
        let mut r = Radar::default();
        assert!(r.update(&RadarMsg::Moved, 0).is_empty(), "hidden: no work");
        let jobs = r.show(1_797_076_700);
        assert_eq!(jobs.len(), 2, "the index, and the base map meanwhile");
        let jobs = r.update(&RadarMsg::Index(Some(index())), 1_797_076_700);
        assert_eq!(jobs.len(), 1, "then the radar frame's tiles");
        assert_eq!(r.frames.len(), 3);
        assert_eq!(
            (r.position, r.nowcast_start),
            (1, Some(2)),
            "starts on the last observed frame"
        );
        assert!(r.minute(1_797_076_760).is_empty(), "the index is fresh");
        assert_eq!(
            r.minute(1_797_077_000).len(),
            1,
            "5 min later it is read again"
        );
        // Everything requested is pending: asking again adds nothing.
        assert!(r.update(&RadarMsg::Moved, 0).is_empty());
        r.update(&RadarMsg::Layer(Layer::Satellite), 0);
        assert_eq!((r.frames.len(), r.position, r.nowcast_start), (1, 0, None));
        r.update(&RadarMsg::Layer(Layer::Radar), 0);
        // Play: the other frames' tiles first, then the ticks.
        let jobs = r.update(&RadarMsg::Play, 0);
        assert!(!jobs.is_empty() && r.preloading && !r.playing);
        let loaded: Vec<Loaded> = r
            .pending
            .iter()
            .map(|k| Loaded {
                key: k.clone(),
                bytes: Some(Arc::from(&b"x"[..])),
                image: None,
                labels: vector::Labels::default(),
                versatiles: false,
            })
            .collect();
        let jobs = r.update(&RadarMsg::Tiles(loaded), 0);
        assert!(r.playing && matches!(jobs.as_slice(), [Job::After(_, RadarMsg::Tick(_))]));
        assert_eq!(r.position, 2, "playing steps on at once");
        let g = r.generation;
        r.update(&RadarMsg::Tick(g), 0);
        assert_eq!(r.position, 0, "and wraps");
        // A stale tick (from before a stop) does nothing.
        r.update(&RadarMsg::Play, 0);
        assert!(!r.playing);
        assert!(r.update(&RadarMsg::Tick(g), 0).is_empty());
        assert_eq!(r.position, 1);
        r.hide();
        assert!(
            r.images.borrow().is_empty() && !r.bytes.is_empty(),
            "compressed tiles stay"
        );
    }
}

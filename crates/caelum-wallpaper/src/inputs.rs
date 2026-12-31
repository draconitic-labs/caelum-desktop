//! What a frame is rendered from besides the package: time, the date, the
//! pointer, the virtual desktop, the sun and moon, the weather. The shell
//! sends the slow-changing ones over the control channel; the engine
//! computes the rest.

use serde::{Deserialize, Serialize};

/// The pointer as the shell reports it: position in 0..1 of the output
/// with the origin at the top left, whether it is over the desktop (not
/// over a window), whether a button is held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pointer {
    pub x: f32,
    pub y: f32,
    pub over: bool,
    pub pressed: bool,
}

/// Shadertoy's `iMouse` from a pointer stream: `xy` the position while
/// pressed (the last pressed position after), `z` the press position's x
/// (negated once released), `w` its y (positive only on the press's first
/// frame).
#[derive(Clone, Copy, Debug, Default)]
pub struct Mouse {
    pos: [f32; 2],
    click: [f32; 2],
    down: bool,
    fresh: bool,
}

impl Mouse {
    /// Folds in the pointer for the next frame (0..1, bottom-left origin).
    pub fn update(&mut self, p: &Pointer) {
        let at = [p.x, 1.0 - p.y];
        if p.pressed && p.over {
            if !self.down {
                self.click = at;
                self.fresh = true;
            }
            self.pos = at;
        }
        self.down = p.pressed && p.over;
    }

    /// `iMouse` in pixels of a `w`×`h` target; consumes the click's
    /// first-frame flag.
    pub fn imouse(&mut self, w: f32, h: f32) -> [f32; 4] {
        let (x, y) = (self.pos[0] * w, self.pos[1] * h);
        let (cx, cy) = (self.click[0] * w, self.click[1] * h);
        let z = if self.down { cx } else { -cx };
        let wv = if self.fresh { cy } else { -cy };
        [x, y, z, wv]
    }

    pub fn end_frame(&mut self) {
        self.fresh = false;
    }
}

/// The weather the shell knows (Open-Meteo's current block).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Weather {
    /// WMO weather code.
    pub code: i32,
    pub temperature: f32,
    pub wind_kmh: f32,
    /// Degrees the wind blows from (meteorological).
    pub wind_dir: f32,
    pub precip_mm: f32,
    pub humidity: f32,
    pub visibility_km: f32,
}

/// Cloud cover 0..1 implied by a WMO code.
pub fn cloudiness(code: i32) -> f32 {
    match code {
        0 => 0.0,
        1 => 0.25,
        2 => 0.55,
        3 => 1.0,
        45 | 48 => 1.0,
        51..=67 | 71..=77 | 80..=86 | 95..=99 => 0.95,
        _ => 0.0,
    }
}

/// The virtual desktops and whether the desktop has the focus.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DesktopState {
    pub index: u32,
    pub count: u32,
    pub active: bool,
}

impl Default for DesktopState {
    fn default() -> Self {
        DesktopState {
            index: 0,
            count: 1,
            active: true,
        }
    }
}

/// How long a desktop switch eases `cDesktop.x` (KWin's slide is 300 ms).
pub const SWITCH_SECS: f64 = 0.35;

/// The eased desktop position.
#[derive(Clone, Copy, Debug, Default)]
pub struct Desktop {
    pub state: DesktopState,
    from: f32,
    /// Engine clock seconds of the last switch.
    switched: Option<f64>,
}

impl Desktop {
    pub fn set(&mut self, s: DesktopState, now: f64) {
        if s.index != self.state.index {
            self.from = self.position(now);
            self.switched = Some(now);
        }
        self.state = s;
    }

    pub fn position(&self, now: f64) -> f32 {
        let to = self.state.index as f32;
        match self.switched {
            Some(t0) if now - t0 < SWITCH_SECS => {
                let u = ((now - t0) / SWITCH_SECS).clamp(0.0, 1.0) as f32;
                let e = u * u * u * (u * (u * 6.0 - 15.0) + 10.0);
                self.from + (to - self.from) * e
            }
            _ => to,
        }
    }

    /// Whether a switch is still easing (frames are needed even for a
    /// package that reads no time).
    pub fn easing(&self, now: f64) -> bool {
        self.switched.is_some_and(|t0| now - t0 < SWITCH_SECS)
    }

    /// `cDesktop`: eased index, count, focus, seconds since the switch.
    pub fn uniform(&self, now: f64) -> [f32; 4] {
        let since = self.switched.map_or(1.0e4, |t| (now - t).min(1.0e4)) as f32;
        [
            self.position(now),
            self.state.count.max(1) as f32,
            if self.state.active { 1.0 } else { 0.0 },
            since,
        ]
    }
}

/// Where the observer is (from the weather location).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Location {
    pub latitude: f64,
    pub longitude: f64,
}

/// Solar elevation and azimuth (radians; azimuth from north, clockwise)
/// at Unix time `unix` (the low-precision almanac formulas: ~0.01°, far
/// below what a wallpaper shows).
pub fn sun(unix: f64, loc: Location) -> (f64, f64) {
    let d = unix / 86400.0 + 2_440_587.5 - 2_451_545.0;
    let rad = std::f64::consts::PI / 180.0;
    let g = (357.529 + 0.985_600_28 * d).rem_euclid(360.0) * rad;
    let q = (280.459 + 0.985_647_36 * d).rem_euclid(360.0);
    let l = (q + 1.915 * g.sin() + 0.020 * (2.0 * g).sin()).rem_euclid(360.0) * rad;
    let e = (23.439 - 0.000_000_36 * d) * rad;
    let ra = (e.cos() * l.sin()).atan2(l.cos());
    let dec = (e.sin() * l.sin()).asin();
    let gmst = (18.697_374_558 + 24.065_709_824_419_08 * d).rem_euclid(24.0);
    let ha =
        ((gmst + loc.longitude / 15.0) * 15.0 * rad - ra).rem_euclid(2.0 * std::f64::consts::PI);
    let lat = loc.latitude * rad;
    let el = (lat.sin() * dec.sin() + lat.cos() * dec.cos() * ha.cos()).asin();
    let az = (-ha.sin()).atan2(dec.tan() * lat.cos() - lat.sin() * ha.cos());
    (el, az.rem_euclid(2.0 * std::f64::consts::PI))
}

/// The moon's illuminated fraction 0..1 (synodic month from the new moon
/// of 2000-01-06 18:14 UTC).
pub fn moon(unix: f64) -> f64 {
    let days = unix / 86400.0 + 2_440_587.5 - 2_451_550.26;
    let age = days.rem_euclid(29.530_588_853);
    (1.0 - (2.0 * std::f64::consts::PI * age / 29.530_588_853).cos()) / 2.0
}

/// `cSun`: elevation, azimuth, daylight (civil twilight −6°..+6° eased),
/// moon illumination. Without a location: the sun of an equinox day at
/// the equator by the local clock.
pub fn sun_uniform(unix: f64, local_seconds: f64, loc: Option<Location>) -> [f32; 4] {
    let (el, az) = match loc {
        Some(l) => sun(unix, l),
        None => {
            let ha = (local_seconds / 86400.0 - 0.5) * 2.0 * std::f64::consts::PI;
            let el = (ha.cos()).asin();
            let az = if ha < 0.0 {
                std::f64::consts::PI / 2.0
            } else {
                1.5 * std::f64::consts::PI
            };
            (el, az)
        }
    };
    let six = 6.0_f64.to_radians();
    let u = ((el + six) / (2.0 * six)).clamp(0.0, 1.0);
    let day = u * u * (3.0 - 2.0 * u);
    [el as f32, az as f32, day as f32, moon(unix) as f32]
}

/// `iDate`: year, month (0-11), day (1-31), seconds since local midnight.
pub fn date(unix: f64) -> [f32; 4] {
    let secs = unix.floor() as libc::time_t;
    // SAFETY: localtime_r writes the struct we pass.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    let sod = f64::from(tm.tm_hour * 3600 + tm.tm_min * 60 + tm.tm_sec) + unix.fract();
    [
        (tm.tm_year + 1900) as f32,
        tm.tm_mon as f32,
        tm.tm_mday as f32,
        sod as f32,
    ]
}

pub fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Everything one frame's uniforms come from.
#[derive(Clone, Debug)]
pub struct Frame {
    /// Seconds on the package's clock (already wrapped for the shader).
    pub time: f32,
    pub dt: f32,
    pub frame: i32,
    pub fps: f32,
    pub date: [f32; 4],
    /// Output size in pixels and HiDPI scale; render scale.
    pub output: [f32; 4],
    pub mouse: Mouse,
    pub pointer: [f32; 4],
    pub desktop: [f32; 4],
    pub sun: [f32; 4],
    pub weather: [f32; 4],
    pub wind: [f32; 4],
    pub audio: [f32; 4],
}

impl Frame {
    /// A frame at package time `t` (unwrapped seconds) for an output of
    /// `w`×`h` pixels, with every other input at its default.
    pub fn at(t: f64, wrap: f64, w: u32, h: u32, scale: f64) -> Frame {
        let unix = unix_now();
        let date = date(unix);
        Frame {
            time: t.rem_euclid(wrap) as f32,
            dt: 0.0,
            frame: 0,
            fps: 0.0,
            date,
            output: [w as f32, h as f32, 1.0, scale as f32],
            mouse: Mouse::default(),
            pointer: [0.5, 0.5, 0.0, 0.0],
            desktop: Desktop::default().uniform(0.0),
            sun: sun_uniform(unix, f64::from(date[3]), None),
            weather: [-1.0, 15.0, 0.0, 0.0],
            wind: [0.0, 0.0, 50.0, 10.0],
            audio: [0.0; 4],
        }
    }

    pub fn set_weather(&mut self, w: &Weather) {
        self.weather = [
            w.code as f32,
            w.temperature,
            cloudiness(w.code),
            w.precip_mm,
        ];
        self.wind = [
            w.wind_dir.to_radians(),
            w.wind_kmh,
            w.humidity,
            w.visibility_km,
        ];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_follows_shadertoy() {
        let mut m = Mouse::default();
        m.update(&Pointer {
            x: 0.25,
            y: 0.75,
            over: true,
            pressed: true,
        });
        let a = m.imouse(100.0, 100.0);
        assert_eq!(a, [25.0, 25.0, 25.0, 25.0]);
        m.end_frame();
        let b = m.imouse(100.0, 100.0);
        assert_eq!(b[3], -25.0);
        m.update(&Pointer {
            x: 0.5,
            y: 0.5,
            over: true,
            pressed: false,
        });
        let c = m.imouse(100.0, 100.0);
        assert_eq!((c[0], c[2]), (25.0, -25.0));
    }

    #[test]
    fn desktop_eases_then_settles() {
        let mut d = Desktop::default();
        d.set(
            DesktopState {
                index: 2,
                count: 4,
                active: true,
            },
            10.0,
        );
        assert!(d.easing(10.1));
        let mid = d.position(10.0 + SWITCH_SECS / 2.0);
        assert!(mid > 0.5 && mid < 1.5, "{mid}");
        assert_eq!(d.position(11.0), 2.0);
        assert!(!d.easing(11.0));
    }

    #[test]
    fn sun_is_high_at_noon_on_the_equator_at_equinox() {
        // 2026-03-20 12:00 UTC at 0°N 0°E: elevation near 90°.
        let (el, _) = sun(
            1_774_008_000.0,
            Location {
                latitude: 0.0,
                longitude: 0.0,
            },
        );
        assert!(el.to_degrees() > 85.0, "{}", el.to_degrees());
        // Midnight: well below the horizon.
        let (el, _) = sun(
            1_774_008_000.0 - 43_200.0,
            Location {
                latitude: 0.0,
                longitude: 0.0,
            },
        );
        assert!(el.to_degrees() < -80.0);
    }

    #[test]
    fn moon_is_full_about_half_a_month_after_new() {
        let new = (2_451_550.26 - 2_440_587.5) * 86400.0;
        assert!(moon(new) < 0.01);
        assert!(moon(new + 14.765 * 86400.0) > 0.99);
    }
}

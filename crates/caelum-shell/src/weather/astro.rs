//! The Moon's phase for the moon card: low-precision sun and moon
//! positions (the published approximations used by SunCalc and the
//! astronomy answers at aa.quae.nl), good to well under a day of phase.

use std::f64::consts::PI;

const RAD: f64 = PI / 180.0;
/// Days from the Unix epoch to J2000.0 (2000-01-01 12:00 TT ≈ UTC here).
const J2000_FROM_UNIX: f64 = 10_957.5;
/// Mean synodic month in days.
pub const SYNODIC: f64 = 29.530_588_853;

fn days(unix: i64) -> f64 {
    unix as f64 / 86_400.0 - J2000_FROM_UNIX
}

const OBLIQUITY: f64 = RAD * 23.4397;

fn right_ascension(l: f64, b: f64) -> f64 {
    (l.sin() * OBLIQUITY.cos() - b.tan() * OBLIQUITY.sin()).atan2(l.cos())
}

fn declination(l: f64, b: f64) -> f64 {
    (b.sin() * OBLIQUITY.cos() + b.cos() * OBLIQUITY.sin() * l.sin()).asin()
}

/// (right ascension, declination) of the Sun.
fn sun(d: f64) -> (f64, f64) {
    let m = RAD * (357.5291 + 0.985_600_28 * d);
    let c = RAD * (1.9148 * m.sin() + 0.02 * (2.0 * m).sin() + 0.0003 * (3.0 * m).sin());
    let l = m + c + RAD * 102.9372 + PI;
    (right_ascension(l, 0.0), declination(l, 0.0))
}

/// (right ascension, declination, distance in km) of the Moon.
fn moon(d: f64) -> (f64, f64, f64) {
    let l = RAD * (218.316 + 13.176_396 * d);
    let m = RAD * (134.963 + 13.064_993 * d);
    let f = RAD * (93.272 + 13.229_350 * d);
    let lon = l + RAD * 6.289 * m.sin();
    let lat = RAD * 5.128 * f.sin();
    (
        right_ascension(lon, lat),
        declination(lon, lat),
        385_001.0 - 20_905.0 * m.cos(),
    )
}

/// The lit fraction (0–1) and the phase (0 new, 0.25 first quarter, 0.5
/// full, 0.75 last quarter) at `unix`.
pub fn moon_illumination(unix: i64) -> (f64, f64) {
    let d = days(unix);
    let (s_ra, s_dec) = sun(d);
    let (m_ra, m_dec, m_dist) = moon(d);
    let sun_dist = 149_598_000.0;
    let phi = (s_dec.sin() * m_dec.sin() + s_dec.cos() * m_dec.cos() * (s_ra - m_ra).cos()).acos();
    let inc = (sun_dist * phi.sin()).atan2(m_dist - sun_dist * phi.cos());
    let angle = (s_dec.cos() * (s_ra - m_ra).sin())
        .atan2(s_dec.sin() * m_dec.cos() - s_dec.cos() * m_dec.sin() * (s_ra - m_ra).cos());
    let fraction = (1.0 + inc.cos()) / 2.0;
    let phase = 0.5 + 0.5 * inc * if angle < 0.0 { -1.0 } else { 1.0 } / PI;
    (fraction, phase)
}

/// Days since new moon.
pub fn moon_age(unix: i64) -> f64 {
    moon_illumination(unix).1 * SYNODIC
}

/// The phase name, at the original's boundaries.
pub fn phase_name(age: f64) -> &'static str {
    match age {
        a if a < 1.85 => "New Moon",
        a if a < 7.38 => "Waxing Crescent",
        a if a < 9.23 => "First Quarter",
        a if a < 14.77 => "Waxing Gibbous",
        a if a < 16.62 => "Full Moon",
        a if a < 22.15 => "Waning Gibbous",
        a if a < 24.0 => "Last Quarter",
        _ => "Waning Crescent",
    }
}

/// The weather-icons stem for the phase (the original's icon choice).
pub fn phase_stem(age: f64) -> &'static str {
    match age {
        a if a < 1.85 => "moon-alt-new",
        a if a < 5.0 => "moon-alt-waxing-crescent-2",
        a if a < 7.38 => "moon-alt-waxing-crescent-5",
        a if a < 9.23 => "moon-alt-first-quarter",
        a if a < 12.0 => "moon-alt-waxing-gibbous-3",
        a if a < 14.77 => "moon-alt-waxing-gibbous-6",
        a if a < 16.62 => "moon-alt-full",
        a if a < 19.0 => "moon-alt-waning-gibbous-3",
        a if a < 22.15 => "moon-alt-waning-gibbous-6",
        a if a < 24.0 => "moon-alt-third-quarter",
        a if a < 26.5 => "moon-alt-waning-crescent-3",
        _ => "moon-alt-waning-crescent-6",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::weather::time::parse_instant;

    #[test]
    fn known_phases() {
        // Full moon 2024-01-25 17:54 UTC; new moon 2024-02-09 22:59 UTC.
        let (f, p) = moon_illumination(parse_instant("2024-01-25T17:54:00Z").unwrap());
        assert!(f > 0.99 && (p - 0.5).abs() < 0.02, "{f} {p}");
        let age = moon_age(parse_instant("2024-02-09T22:59:00Z").unwrap());
        assert!(!(1.0..=SYNODIC - 1.0).contains(&age), "{age}");
        assert_eq!(phase_name(15.0), "Full Moon");
        assert_eq!(phase_stem(8.0), "moon-alt-first-quarter");
    }
}

//! Civil dates and clock times without a time-zone database.
//!
//! Open-Meteo answers in the location's local time and reports the offset
//! (`utc_offset_seconds`); CAP alerts carry their own offsets. Everything
//! here converts between those and Unix seconds.

use std::time::{SystemTime, UNIX_EPOCH};

/// Unix seconds now.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Unix milliseconds now.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// A calendar date (proleptic Gregorian).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Date {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl Date {
    /// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
    pub fn days(self) -> i64 {
        let y = i64::from(self.year) - i64::from(self.month <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let m = i64::from(self.month);
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// The date `days` after 1970-01-01.
    pub fn from_days(days: i64) -> Date {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
        let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
        Date { year, month, day }
    }

    /// 0 = Sunday … 6 = Saturday.
    pub fn weekday(self) -> u8 {
        (self.days() + 4).rem_euclid(7) as u8
    }

    pub fn succ(self) -> Date {
        Date::from_days(self.days() + 1)
    }

    pub fn pred(self) -> Date {
        Date::from_days(self.days() - 1)
    }

    /// `YYYY-MM-DD`, the form the original uses in its notification keys.
    pub fn iso(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// Parses `YYYY-MM-DD` (and ignores anything after the day).
    pub fn parse(s: &str) -> Option<Date> {
        let b = s.as_bytes();
        if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
            return None;
        }
        let year = s.get(0..4)?.parse().ok()?;
        let month: u8 = s.get(5..7)?.parse().ok()?;
        let day: u8 = s.get(8..10)?.parse().ok()?;
        ((1..=12).contains(&month) && (1..=31).contains(&day)).then_some(Date { year, month, day })
    }

    pub fn weekday_short(self) -> &'static str {
        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][usize::from(self.weekday())]
    }

    pub fn weekday_long(self) -> &'static str {
        [
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
        ][usize::from(self.weekday())]
    }

    pub fn month_short(self) -> &'static str {
        [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ][usize::from(self.month.clamp(1, 12) - 1)]
    }

    pub fn month_long(self) -> &'static str {
        [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ][usize::from(self.month.clamp(1, 12) - 1)]
    }
}

/// A local wall time: a date and the minute of the day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Local {
    pub date: Date,
    pub minute: u16,
}

impl Local {
    /// Parses Open-Meteo's `YYYY-MM-DDTHH:MM`.
    pub fn parse(s: &str) -> Option<Local> {
        let date = Date::parse(s)?;
        let rest = s.get(10..)?;
        let rest = rest.strip_prefix('T').or_else(|| rest.strip_prefix(' '))?;
        let h: u16 = rest.get(0..2)?.parse().ok()?;
        let m: u16 = rest.get(3..5)?.parse().ok()?;
        (h < 24 && m < 60 && rest.as_bytes().get(2) == Some(&b':')).then_some(Local {
            date,
            minute: h * 60 + m,
        })
    }

    /// Unix seconds, for a location `offset` seconds east of UTC.
    pub fn to_unix(self, offset: i32) -> i64 {
        self.date.days() * 86_400 + i64::from(self.minute) * 60 - i64::from(offset)
    }

    /// The wall time at `unix` for a location `offset` seconds east of UTC.
    pub fn from_unix(unix: i64, offset: i32) -> Local {
        let t = unix + i64::from(offset);
        Local {
            date: Date::from_days(t.div_euclid(86_400)),
            minute: (t.rem_euclid(86_400) / 60) as u16,
        }
    }

    pub fn hour(self) -> u16 {
        self.minute / 60
    }
}

/// `h:mm AM` (12-hour locales) or `HH:mm`.
pub fn clock(minute: u16, h12: bool) -> String {
    let (h, m) = (minute / 60, minute % 60);
    if h12 {
        let ampm = if h < 12 { "AM" } else { "PM" };
        let h = match h % 12 {
            0 => 12,
            h => h,
        };
        format!("{h}:{m:02} {ampm}")
    } else {
        format!("{h:02}:{m:02}")
    }
}

/// The local time zone's offset from UTC at `unix`, in seconds.
pub fn local_offset(unix: i64) -> i32 {
    let t = unix as libc::time_t;
    // SAFETY: localtime_r writes only into `tm`.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return 0;
        }
        tm.tm_gmtoff as i32
    }
}

/// Parses an ISO-8601 instant with an offset (`2026-12-09T13:12:20-05:00`,
/// `…Z`, or without seconds) into Unix seconds. A missing offset means UTC,
/// as in NOAA's `time_tag`.
pub fn parse_instant(s: &str) -> Option<i64> {
    let s = s.trim();
    let date = Date::parse(s)?;
    let rest = s.get(10..)?;
    if rest.is_empty() {
        return Some(date.days() * 86_400);
    }
    let rest = rest.strip_prefix('T').or_else(|| rest.strip_prefix(' '))?;
    let h: i64 = rest.get(0..2)?.parse().ok()?;
    let m: i64 = rest.get(3..5)?.parse().ok()?;
    let mut i = 5;
    let mut sec = 0i64;
    if rest.as_bytes().get(5) == Some(&b':') {
        sec = rest.get(6..8)?.parse().ok()?;
        i = 8;
        // Fractional seconds.
        if rest.as_bytes().get(8) == Some(&b'.') {
            i = 9 + rest[9..].bytes().take_while(u8::is_ascii_digit).count();
        }
    }
    let zone = &rest[i..];
    let offset = match zone.as_bytes().first() {
        None | Some(b'Z' | b'z') => 0,
        Some(&sign @ (b'+' | b'-')) => {
            let oh: i64 = zone.get(1..3)?.parse().ok()?;
            let om: i64 = match zone.get(3..) {
                Some(r) if r.starts_with(':') => r.get(1..3)?.parse().ok()?,
                Some(r) if r.len() >= 2 => r.get(0..2)?.parse().ok()?,
                _ => 0,
            };
            let o = oh * 3600 + om * 60;
            if sign == b'-' { -o } else { o }
        }
        _ => return None,
    };
    Some(date.days() * 86_400 + h * 3600 + m * 60 + sec - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for d in [-800_000, -1, 0, 1, 19_000, 20_799, 2_000_000] {
            assert_eq!(Date::from_days(d).days(), d);
        }
        let d = Date::parse("2026-12-12").unwrap();
        assert_eq!(d.weekday_short(), "Sat");
        assert_eq!(d.succ().iso(), "2026-12-13");
        assert_eq!(
            Date::parse("2024-03-01").unwrap().pred().iso(),
            "2024-02-29"
        );
    }

    #[test]
    fn local_times() {
        let l = Local::parse("2026-12-12T05:15").unwrap();
        assert_eq!(l.minute, 5 * 60 + 15);
        // Detroit is UTC−5 in December.
        let u = l.to_unix(-18_000);
        assert_eq!(Local::from_unix(u, -18_000), l);
        assert_eq!(parse_instant("2026-12-12T10:15:00Z"), Some(u));
        assert_eq!(parse_instant("2026-12-12T05:15:00-05:00"), Some(u));
        assert_eq!(parse_instant("2026-12-12T10:15:00.123+00:00"), Some(u));
        assert_eq!(parse_instant("2026-12-12T10:15"), Some(u));
        assert_eq!(clock(0, true), "12:00 AM");
        assert_eq!(clock(13 * 60 + 5, true), "1:05 PM");
        assert_eq!(clock(13 * 60 + 5, false), "13:05");
    }
}

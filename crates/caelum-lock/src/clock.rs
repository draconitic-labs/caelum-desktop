//! The time and date in the user's locale.

use std::ffi::{CStr, CString};

unsafe extern "C" {
    /// POSIX; the libc crate does not declare it.
    fn tzset();
}

/// How the clock is written: 12- or 24-hour from the locale (as Plasma's
/// clock does by default), the date spelled out.
pub struct Clock {
    time: CString,
    date: CString,
}

impl Clock {
    /// Reads the locale (`LC_TIME` and friends) once.
    pub fn from_locale() -> Clock {
        // SAFETY: setlocale with a valid category and "" (the environment's
        // locale), called before any other thread uses locale data;
        // nl_langinfo's result is read before the next call that could
        // replace it.
        let twelve = unsafe {
            tzset();
            libc::setlocale(libc::LC_ALL, c"".as_ptr());
            let f = libc::nl_langinfo(libc::T_FMT);
            !f.is_null() && {
                let f = CStr::from_ptr(f).to_bytes();
                [&b"%p"[..], b"%r", b"%I", b"%l"]
                    .iter()
                    .any(|x| f.windows(2).any(|w| w == *x))
            }
        };
        Clock {
            time: if twelve {
                c"%-I:%M %p".into()
            } else {
                c"%H:%M".into()
            },
            // Qt's long date (`Qt.formatDate(…, Locale.LongFormat)`), as
            // Plasma's clock writes it in en_US.
            date: c"%A, %B %-d, %Y".into(),
        }
    }

    /// The time and date now.
    pub fn now(&self) -> (String, String) {
        // SAFETY: time with a null argument; localtime_r into our own tm.
        let tm = unsafe {
            let t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut tm);
            tm
        };
        (format(&self.time, &tm), format(&self.date, &tm))
    }
}

fn format(fmt: &CStr, tm: &libc::tm) -> String {
    let mut buf = [0u8; 128];
    // SAFETY: strftime writes at most buf.len() bytes, NUL included, and
    // returns how many it wrote before the NUL (0 if it did not fit).
    let n = unsafe { libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), tm) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Time until the next minute starts, plus a little so the tick lands
/// after it.
pub fn until_next_minute() -> std::time::Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    std::time::Duration::from_millis(60_000 - (now.as_millis() % 60_000) as u64 + 50)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let c = Clock {
            time: c"%H:%M".into(),
            date: c"%Y".into(),
        };
        let (t, d) = c.now();
        assert_eq!(t.len(), 5);
        assert_eq!(t.as_bytes()[2], b':');
        assert_eq!(d.len(), 4);
        assert!(until_next_minute() <= std::time::Duration::from_millis(60_050));
    }
}

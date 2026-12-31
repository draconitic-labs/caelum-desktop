//! Sensor values as KDE's system monitor writes them (libksysguard's
//! `Formatter::formatValue`, en_US): binary prefixes chosen by magnitude,
//! one decimal for fractional values or prefixed units, none for plain
//! integers, a group separator every three digits, a thin space before
//! the unit and a narrow no-break space before a prefixed unit. KDE puts a
//! zero-width space inside some units (`12.3\u{200B}%`, `Ki\u{200B}B`) as a
//! line-break hint; it is left out here.

/// The units the monitors show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Percent,
    /// Bytes (memory), whole numbers.
    Bytes,
    /// Bytes per second, whole numbers.
    ByteRate,
    Celsius,
}

impl Unit {
    /// Whether ksystemstats reports this unit's values as integers, which
    /// KDE shows without decimals until a prefix scales them.
    fn integer(self) -> bool {
        matches!(self, Unit::Bytes | Unit::ByteRate)
    }
}

const PREFIXES: [&str; 6] = ["", "Ki", "Mi", "Gi", "Ti", "Pi"];

/// `value` in `unit`, as KDE's legends and labels show it.
pub fn value(value: f64, unit: Unit) -> String {
    if !value.is_finite() {
        return "—".to_owned();
    }
    match unit {
        Unit::Percent => format!("{}%", number(value, 1)),
        Unit::Celsius => format!("{}\u{2009}°C", number(value, 1)),
        Unit::Bytes | Unit::ByteRate => {
            let suffix = if unit == Unit::ByteRate { "B/s" } else { "B" };
            let prefix = prefix(value);
            let amount = value / 1024f64.powi(prefix as i32);
            if prefix == 0 {
                let places = if unit.integer() { 0 } else { 1 };
                format!("{}\u{2009}{suffix}", number(amount, places))
            } else {
                format!("{}\u{202F}{}{suffix}", number(amount, 1), PREFIXES[prefix])
            }
        }
    }
}

/// KDE's prefix: `floor(log2(v) / log2(1024))`, kept within PiB.
fn prefix(v: f64) -> usize {
    if v <= 0.0 {
        return 0;
    }
    ((v.log2() / 10.0).floor().max(0.0) as usize).min(PREFIXES.len() - 1)
}

/// `v` with `places` decimals and en_US group separators.
pub fn number(v: f64, places: usize) -> String {
    let s = format!("{:.*}", places, v.abs());
    let (int, frac) = s.split_once('.').map_or((s.as_str(), ""), |(i, f)| (i, f));
    let mut out = String::with_capacity(s.len() + int.len() / 3 + 1);
    // `-0.0` rounds to "0.0"; only a value that stays negative gets a sign.
    if v < 0.0 && s.bytes().any(|b| (b'1'..=b'9').contains(&b)) {
        out.push('-');
    }
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if !frac.is_empty() {
        out.push('.');
        out.push_str(frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_read_like_kde() {
        assert_eq!(value(12.345, Unit::Percent), "12.3%");
        assert_eq!(value(0.0, Unit::Percent), "0.0%");
        assert_eq!(value(36.8333, Unit::Celsius), "36.8\u{2009}°C");
        assert_eq!(value(0.0, Unit::ByteRate), "0\u{2009}B/s");
        assert_eq!(value(1023.0, Unit::ByteRate), "1,023\u{2009}B/s");
        assert_eq!(value(1024.0, Unit::ByteRate), "1.0\u{202F}KiB/s");
        assert_eq!(value(1_572_864.0, Unit::ByteRate), "1.5\u{202F}MiB/s");
        // 8 485 666 816 bytes, as kstatsviewer printed it, is 7.9 GiB.
        assert_eq!(value(8_485_666_816.0, Unit::Bytes), "7.9\u{202F}GiB");
        // Just under a prefix boundary stays in the smaller unit.
        assert_eq!(value(1_048_575.0, Unit::Bytes), "1,024.0\u{202F}KiB");
        assert_eq!(value(f64::NAN, Unit::Celsius), "—");
    }

    #[test]
    fn numbers_group_by_thousands() {
        assert_eq!(number(0.04, 1), "0.0");
        assert_eq!(number(999.95, 1), "1,000.0");
        assert_eq!(number(1_234_567.0, 0), "1,234,567");
        assert_eq!(number(-1234.5, 1), "-1,234.5");
        assert_eq!(number(-0.01, 1), "0.0");
    }
}

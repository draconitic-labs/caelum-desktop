//! Unit Converter (kdeplasma-addons `runners/converter`): the runner's
//! match in full over KUnitConversion 6.32's units. `units/table.rs` is
//! generated from KUnitConversion's sources and checked against the
//! installed library; the non-linear units are the library's own formulas,
//! and currencies take the ECB rates the library caches in
//! `libkunitconversion/currency.xml`. Texts print as `KLocalizedString`
//! prints them in en_US (`%L1`: six significant digits, grouped).

// Generated (one unit per line), so left as generated.
#[rustfmt::skip]
mod table;

use std::collections::{BTreeMap, HashMap};

use table::{CATEGORIES, UNITS};

use super::{Act, Match, Run, RunnerInfo, cr, letters, rank};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::UNITS,
    name: "Unit Converter",
    unique: false,
    weak: false,
};

/// `KUnitConversion::CurrencyCategory`.
const CURRENCY: u8 = 8;

/// How a unit converts to its category's default unit
/// (`UnitPrivate::toDefault`, or the subclass that overrides it).
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Linear,
    /// `BinaryPowerOfTwoUnitPrivate`: the multiplier is a power of two.
    Pow2,
    Decibel,
    /// `FuelUnitPrivate`; `true` when reciprocal to the default unit.
    Fuel(bool),
    Celsius,
    Fahrenheit,
    Delisle,
    Newton,
    Reaumur,
    Romer,
    Beaufort,
    /// `PhotoUnitPrivate`: a wavelength in nanometres as photon energy.
    Photo,
    Radians,
}

/// One `UnitPrivate::makeUnit` call.
#[derive(Debug)]
pub struct UnitDef {
    pub cat: u8,
    /// NaN for a currency whose rate comes from the ECB table.
    pub mult: f64,
    pub symbol: &'static str,
    /// The match string, split on `;`.
    pub syn: &'static [&'static str],
    pub real: &'static str,
    pub one: &'static str,
    pub many: &'static str,
    pub kind: Kind,
    /// Added with `addCommonUnit` (or `addDefaultUnit`).
    pub common: bool,
}

/// `QLocale::currencySymbol` of every Qt 6.11 locale whose ISO code
/// KUnitConversion knows, upper-cased, as `updateCompatibleUnits` collects
/// them (recorded from Qt by the reference oracle).
const LOCALE_SYMBOLS: [(&str, &str); 18] = [
    ("$", "USD"),
    ("A$", "AUD"),
    ("CA$", "CAD"),
    ("CN¥", "CNY"),
    ("HK$", "HKD"),
    ("R$", "BRL"),
    ("US$", "USD"),
    ("£", "GBP"),
    ("¥", "CNY"),
    ("฿", "THB"),
    ("₩", "KRW"),
    ("₪", "ILS"),
    ("€", "EUR"),
    ("₱", "PHP"),
    ("₹", "INR"),
    ("₺", "TRY"),
    ("₽", "RUB"),
    ("￥", "CNY"),
];

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// `QString::simplified`.
fn simplified(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The converter's lookup tables.
pub struct Units {
    /// Per category, `m_unitMap`: every match name to its unit (a later
    /// unit wins a shared name, as the map assignment does).
    names: Vec<HashMap<&'static str, u16>>,
    /// `compatibleUnits`, keyed by UTF-16 as `QMap<QString, _>` orders.
    compatible: BTreeMap<Vec<u16>, &'static str>,
}

/// The tables, built on first use.
pub fn units() -> &'static Units {
    static UNITS_TABLES: std::sync::OnceLock<Units> = std::sync::OnceLock::new();
    UNITS_TABLES.get_or_init(Units::new)
}

impl Units {
    pub fn new() -> Units {
        let mut names: Vec<HashMap<&'static str, u16>> = vec![HashMap::new(); CATEGORIES.len()];
        for (i, u) in UNITS.iter().enumerate() {
            for name in u.syn {
                names[u.cat as usize].insert(name, i as u16);
            }
        }
        let mut compatible = BTreeMap::new();
        for (symbol, iso) in LOCALE_SYMBOLS {
            compatible.insert(utf16(symbol), iso);
        }
        for map in &names {
            let mut keys: Vec<&'static str> = map.keys().copied().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            for k in keys {
                compatible.insert(utf16(&k.to_uppercase()), k);
            }
        }
        Units { names, compatible }
    }

    /// `Converter::categoryForUnit`.
    fn category(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|m| m.contains_key(name))
    }

    /// `createResultUnits`.
    fn targets(&self, cat: usize, output: &str) -> Vec<u16> {
        if output.is_empty() {
            return (0..UNITS.len() as u16)
                .filter(|&i| UNITS[i as usize].cat as usize == cat && UNITS[i as usize].common)
                .collect();
        }
        if let Some(&u) = self.names[cat].get(output) {
            return vec![u];
        }
        let prefix = utf16(&output.to_uppercase());
        let mut out = Vec::new();
        for (key, name) in self.compatible.range(prefix.clone()..) {
            if !key.starts_with(&prefix) {
                break;
            }
            if let Some(&u) = self.names[cat].get(name)
                && !out.contains(&u)
            {
                out.push(u);
            }
        }
        out
    }

    /// The runner's `match`. `mults`: every unit's multiplier with the
    /// cached rates applied (`multipliers`).
    pub fn run(&self, query: &str, mults: &[f64], out: &mut Vec<Match>) {
        if letters(query) < 2 {
            return;
        }
        let table;
        let mults = if mults.len() == UNITS.len() {
            mults
        } else {
            table = multipliers(None, self);
            &table
        };
        let value = &query[..query
            .find(|c: char| !matches!(c, '0'..='9' | ',' | '.' | '/' | '+' | '-'))
            .unwrap_or(query.len())];
        if value.is_empty() {
            return;
        }
        let rest = simplified(query);
        let parts = split_units(&rest[value.len()..]);
        if parts[0].is_empty() {
            return;
        }
        let mut input = simplified(parts[0]);
        let cat = match self.category(&input) {
            Some(c) => c,
            None => {
                input = self
                    .compatible
                    .get(&utf16(&input.to_uppercase()))
                    .copied()
                    .unwrap_or("")
                    .to_owned();
                match self.category(&input) {
                    Some(c) => c,
                    None => return,
                }
            }
        };
        let output = if parts.len() == 2 {
            simplified(parts[1])
        } else {
            String::new()
        };
        let from = self.names[cat][input.as_str()];
        let targets = self.targets(cat, &output);
        let Some(number) = parse_value(value) else {
            return;
        };
        for to in targets {
            let v = from_default(to, to_default(from, number, mults), mults);
            if v.is_nan() || to == from {
                continue;
            }
            let unit = &UNITS[to as usize];
            let shown = if unit.cat == CURRENCY {
                unit.real.replace("%1", &fixed2(v))
            } else {
                to_string(unit, v)
            };
            let relevance = 1.0 - v.log10().abs() / 50.0;
            out.push(Match {
                info: &INFO,
                id: String::new(),
                text: format!("{shown} ({})", unit.symbol),
                subtext: String::new(),
                icon: "accessories-calculator".into(),
                category: String::new(),
                category_relevance: cr::MODERATE,
                relevance: if relevance > 0.0 { relevance } else { 0.0 },
                run: Run::Copy(if v == 0.0 { "0".into() } else { format!("{v}") }),
                actions: vec![Act {
                    text: "Copy unit and number".into(),
                    icon: "edit-copy".into(),
                    run: Run::Copy(to_string(unit, v)),
                }],
                app: None,
                multiline: false,
                image: None,
            });
        }
    }
}

/// Every unit's multiplier, with the ECB rates of `currency.xml` (the
/// cache `CurrencyCategoryPrivate::readConversionTable` reads) applied.
pub fn multipliers(xml: Option<&str>, units: &Units) -> Vec<f64> {
    let mut mults: Vec<f64> = UNITS.iter().map(|u| u.mult).collect();
    let Some(xml) = xml else {
        return mults;
    };
    let attr = |tag: &str, name: &str| -> Option<String> {
        let at = tag.find(&format!("{name}="))? + name.len() + 1;
        let quote = tag[at..].chars().next()?;
        let body = &tag[at + 1..];
        Some(body[..body.find(quote)?].to_owned())
    };
    for tag in xml.split('<').filter(|t| t.starts_with("Cube ")) {
        let (Some(code), Some(rate)) = (attr(tag, "currency"), attr(tag, "rate")) else {
            continue;
        };
        let (Some(&u), Ok(rate)) = (
            units.names[CURRENCY as usize].get(code.as_str()),
            rate.parse::<f64>(),
        ) else {
            continue;
        };
        if rate.abs() > 1e-12 {
            mults[u as usize] = 1.0 / rate;
        }
    }
    mults
}

/// KUnitConversion's rate cache, shared with Plasma's converter runner.
fn cache() -> std::path::PathBuf {
    caelum_config::paths::data_home().join("libkunitconversion/currency.xml")
}

/// Reads the rate cache from the data home.
pub fn load(units: &Units) -> Vec<f64> {
    multipliers(std::fs::read_to_string(cache()).ok().as_deref(), units)
}

/// `syncConversionTable`'s default `updateSkipPeriod`, and the converter
/// runner's `m_currencyUpdateTimer` interval.
#[cfg(not(target_os = "wasi"))]
const REFRESH: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// KUnitConversion's `isConnected`: some interface up besides loopback,
/// unless `KFUNITCONVERT_NO_DOWNLOAD` is set.
#[cfg(not(target_os = "wasi"))]
fn online() -> bool {
    if std::env::var_os("KFUNITCONVERT_NO_DOWNLOAD").is_some() {
        return false;
    }
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list`, walked read-only and then freed.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return false;
        }
        let mut up = false;
        let mut at = list;
        while !at.is_null() {
            let flags = (*at).ifa_flags as libc::c_int;
            if flags & libc::IFF_UP != 0 && flags & libc::IFF_LOOPBACK == 0 {
                up = true;
                break;
            }
            at = (*at).ifa_next;
        }
        libc::freeifaddrs(list);
        up
    }
}

/// `CurrencyCategoryPrivate::syncConversionTable(24h)`: when the cache at
/// `path` is missing or older than a day and the machine is online,
/// `fetch` the ECB's rates and save them as `QSaveFile` does (a temporary
/// file renamed over the cache). Returns whether the cache was replaced.
#[cfg(not(target_os = "wasi"))]
fn sync(path: &std::path::Path, online: bool, fetch: impl FnOnce() -> Option<Vec<u8>>) -> bool {
    let fresh = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().map_or(true, |age| age <= REFRESH));
    if fresh || !online {
        return false;
    }
    let Some(body) = fetch() else {
        return false;
    };
    let Some(dir) = path.parent() else {
        return false;
    };
    let tmp = dir.join(format!(".currency.xml.{}", std::process::id()));
    let saved = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&tmp, &body))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = saved {
        eprintln!("caelum-shell: currency rates: {}: {e}", path.display());
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// The ECB's daily reference rates, as KUnitConversion fetches them.
#[cfg(not(target_os = "wasi"))]
fn fetch() -> Option<Vec<u8>> {
    const URL: &str = "https://www.ecb.europa.eu/stats/eurofxref/eurofxref-daily.xml";
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(60)))
        .https_only(true)
        .build()
        .new_agent();
    match agent.get(URL).call() {
        Ok(mut r) => r.body_mut().with_config().limit(1 << 20).read_to_vec().ok(),
        Err(e) => {
            eprintln!("caelum-shell: currency rates: {e}");
            None
        }
    }
}

/// The converter runner's currency upkeep: a sync now and every
/// [`REFRESH`], so a session without Plasma keeps the cache as fresh as
/// Plasma would (and one with Plasma finds it fresh and does nothing).
/// The launcher reads the new rates when it next opens. Once per process.
#[cfg(not(target_os = "wasi"))]
pub fn keep_rates_fresh() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = crate::thread::Builder::new()
            .name("caelum-currency".into())
            .spawn(|| {
                loop {
                    sync(&cache(), online(), fetch);
                    crate::thread::sleep(REFRESH);
                }
            });
    });
}

/// Splits on the runner's `unitSeperatorRegex`, ` in | to | as | ?> ?`.
fn split_units(s: &str) -> Vec<&str> {
    fn separator(b: &[u8]) -> usize {
        if [&b" in "[..], b" to ", b" as "]
            .iter()
            .any(|w| b.starts_with(w))
        {
            return 4;
        }
        let mut n = usize::from(b.first() == Some(&b' '));
        if b.get(n) != Some(&b'>') {
            return 0;
        }
        n += 1;
        n + usize::from(b.get(n) == Some(&b' '))
    }
    let b = s.as_bytes();
    let (mut parts, mut start, mut i) = (Vec::new(), 0, 0);
    while i < b.len() {
        match separator(&b[i..]) {
            0 => i += 1,
            n => {
                parts.push(&s[start..i]);
                i += n;
                start = i;
            }
        }
    }
    parts.push(&s[start..]);
    parts
}

/// `getValidatedNumberValue`: one number or a fraction.
fn parse_value(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split('/').filter(|p| !p.is_empty()).collect();
    match parts[..] {
        [a] => to_double(a),
        [a, b] => {
            let (a, b) = (to_double(a)?, to_double(b)?);
            (b.abs() > 1e-12).then(|| a / b)
        }
        _ => None,
    }
}

/// `QLocale("en_US").toDouble`, then the C locale's, over the characters
/// the value pattern admits: a sign, digits grouped by threes or not at
/// all, and an optional fraction.
fn to_double(s: &str) -> Option<f64> {
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    let digits = |t: &str| t.bytes().all(|c| c.is_ascii_digit());
    if !digits(frac) || int.len() + frac.len() == 0 {
        return None;
    }
    if int.contains(',') {
        let mut groups = int.split(',');
        let first = groups.next()?;
        if first.is_empty()
            || first.len() > 3
            || !digits(first)
            || !groups.all(|g| g.len() == 3 && digits(g))
        {
            return None;
        }
    } else if !digits(int) {
        return None;
    }
    s.replace(',', "").parse().ok()
}

fn to_default(u: u16, v: f64, mults: &[f64]) -> f64 {
    let m = mults[u as usize];
    match UNITS[u as usize].kind {
        Kind::Linear | Kind::Fuel(false) => v * m,
        Kind::Pow2 => v * 2f64.powf(m),
        Kind::Decibel => 10f64.powf(v / 10.0) * m,
        Kind::Fuel(true) => m / v,
        Kind::Celsius => v + 273.15,
        Kind::Fahrenheit => (v + 459.67) * 5.0 / 9.0,
        Kind::Delisle => 373.15 - (v * 2.0 / 3.0),
        Kind::Newton => (v * 100.0 / 33.0) + 273.15,
        Kind::Reaumur => (v * 5.0 / 4.0) + 273.15,
        Kind::Romer => (v - 7.5) * 40.0 / 21.0 + 273.15,
        Kind::Beaufort => 0.836 * v.powf(3.0 / 2.0),
        Kind::Photo => (2.99792458e+08 * 6.62606896e-34) / (v * 1e-09),
        Kind::Radians => (v / (2.0 * std::f64::consts::PI)) * 360.0,
    }
}

fn from_default(u: u16, v: f64, mults: &[f64]) -> f64 {
    let m = mults[u as usize];
    match UNITS[u as usize].kind {
        Kind::Linear | Kind::Fuel(false) => v / m,
        Kind::Pow2 => v / 2f64.powf(m),
        Kind::Decibel => 10.0 * (v / m).ln() / std::f64::consts::LN_10,
        Kind::Fuel(true) => m / v,
        Kind::Celsius => v - 273.15,
        Kind::Fahrenheit => (v * 9.0 / 5.0) - 459.67,
        Kind::Delisle => (373.15 - v) * 3.0 / 2.0,
        Kind::Newton => (v - 273.15) * 33.0 / 100.0,
        Kind::Reaumur => (v - 273.15) * 4.0 / 5.0,
        Kind::Romer => (v - 273.15) * 21.0 / 40.0 + 7.5,
        Kind::Beaufort => (v / 0.836).powf(2.0 / 3.0),
        Kind::Photo => ((2.99792458e+08 * 6.62606896e-34) / v) / 1e-09,
        Kind::Radians => (v / 360.0) * (2.0 * std::f64::consts::PI),
    }
}

/// `Unit::toString(value)`: an integer in `int` range takes the singular
/// or plural form (by its magnitude, as `checkNumber(abs(a))` does).
fn to_string(u: &UnitDef, v: f64) -> String {
    if v.fract() == 0.0 && (-2147483648.0..=2147483647.0).contains(&v) {
        let n = v as i64;
        let form = if n.abs() == 1 { u.one } else { u.many };
        return form.replace("%1", &grouped(&n.unsigned_abs().to_string(), n < 0, ""));
    }
    u.real.replace("%1", &general(v))
}

/// en_US grouping of an integer part, with its sign and fraction.
fn grouped(int: &str, negative: bool, rest: &str) -> String {
    let mut out = String::from(if negative { "-" } else { "" });
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out + rest
}

/// `%L1` of a double with Qt's default `'g'` and precision 6.
fn general(v: f64) -> String {
    if !v.is_finite() {
        return if v.is_nan() {
            "nan".into()
        } else if v > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    let negative = v.is_sign_negative() && v != 0.0;
    let e = format!("{:.5e}", v.abs());
    let (mantissa, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: &str| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            s.to_owned()
        }
    };
    if !(-4..6).contains(&exp) {
        let sign = if exp < 0 { '-' } else { '+' };
        return format!(
            "{}{}e{sign}{:02}",
            if negative { "-" } else { "" },
            trim(mantissa),
            exp.abs()
        );
    }
    let fixed = trim(&format!("{:.*}", (5 - exp) as usize, v.abs()));
    let (int, frac) = fixed
        .split_once('.')
        .map(|(a, b)| (a, format!(".{b}")))
        .unwrap_or((&fixed, String::new()));
    grouped(int, negative, &frac)
}

/// `%L1` with `'f'` and precision 2, as currencies print.
fn fixed2(v: f64) -> String {
    let s = format!("{:.2}", v.abs());
    let (int, frac) = s.split_once('.').unwrap_or((&s, "00"));
    grouped(int, v < 0.0, &format!(".{frac}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every query the reference oracle answered (KDE's match code run on
    /// the installed libKF6UnitConversion 6.32 and Qt 6.11, with the rate
    /// cache in `units/currency.xml`) gives the same texts, relevances,
    /// copied number and copied text, in the same order.
    #[test]
    fn matches_the_reference_oracle() {
        let units = Units::new();
        let mults = multipliers(Some(include_str!("units/currency.xml")), &units);
        let mut expected: Vec<(String, Vec<Vec<String>>)> = Vec::new();
        for line in include_str!("units/oracle.txt").lines() {
            let fields: Vec<String> = line.split('\t').map(str::to_owned).collect();
            match fields[0].as_str() {
                "Q" => expected.push((fields[1].clone(), Vec::new())),
                _ => expected.last_mut().unwrap().1.push(fields[1..].to_vec()),
            }
        }
        assert!(expected.len() > 100);
        for (query, rows) in expected {
            let mut out = Vec::new();
            units.run(&query, &mults, &mut out);
            let got: Vec<(String, f64, String, String)> = out
                .iter()
                .map(|m| {
                    let copy = |r: &Run| match r {
                        Run::Copy(s) => s.clone(),
                        _ => String::new(),
                    };
                    (
                        m.text.clone(),
                        m.relevance,
                        copy(&m.actions[0].run),
                        copy(&m.run),
                    )
                })
                .collect();
            assert_eq!(got.len(), rows.len(), "{query:?}: {got:?}");
            for (g, r) in got.iter().zip(&rows) {
                let relevance: f64 = r[1].parse().unwrap();
                assert_eq!(g.0, r[0], "{query:?}");
                assert!(
                    (g.1 - relevance).abs() < 1e-12,
                    "{query:?} {} vs {relevance}",
                    g.1
                );
                assert_eq!(g.2, r[2], "{query:?}");
                assert_eq!(g.3, r[3], "{query:?}");
            }
        }
    }

    /// The cache refreshes only when missing or a day old and online, and
    /// is replaced whole.
    #[test]
    fn currency_cache_sync() {
        let dir = caelum_config::paths::cache_home()
            .join(format!("caelum-test/currency-sync-{}", std::process::id()));
        let path = dir.join("libkunitconversion/currency.xml");
        let body = include_bytes!("units/currency.xml").to_vec();
        let mut asked = 0;
        // Missing but offline: nothing fetched.
        assert!(!sync(&path, false, || {
            asked += 1;
            Some(body.clone())
        }));
        // Missing and online: fetched and saved.
        assert!(sync(&path, true, || {
            asked += 1;
            Some(body.clone())
        }));
        assert_eq!(std::fs::read(&path).unwrap(), body);
        // Fresh: not fetched again.
        assert!(!sync(&path, true, || {
            asked += 1;
            None
        }));
        assert_eq!(asked, 1);
        // A day and a second old: fetched; a failed fetch keeps the cache.
        let old = std::time::SystemTime::now() - REFRESH - std::time::Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!sync(&path, true, || {
            asked += 1;
            None
        }));
        assert_eq!(asked, 2);
        assert_eq!(std::fs::read(&path).unwrap(), body);
        assert!(sync(&path, true, || Some(b"<new/>".to_vec())));
        assert_eq!(std::fs::read(&path).unwrap(), b"<new/>");
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["currency.xml"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_rates_no_currency_matches() {
        let units = Units::new();
        let mults = multipliers(None, &units);
        let mut out = Vec::new();
        units.run("5 dollars", &mults, &mut out);
        assert!(out.is_empty(), "{out:?}");
        units.run("5 DEM", &mults, &mut out);
        assert_eq!(
            out.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            ["2.56 euros (EUR)"]
        );
    }
}

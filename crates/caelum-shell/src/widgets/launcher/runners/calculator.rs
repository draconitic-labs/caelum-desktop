//! Calculator (plasma-workspace `runners/calculator`): the runner's own
//! gate (`CalculatorRunner::match`) in full, then KDE's engine over the
//! installed libqalculate in the `caelum-qalc` helper ([`helper`]), so
//! results are Kickoff's to the digit: arbitrary precision, units,
//! currencies, functions and every base prefix.
//!
//! Without the helper (no libqalculate) a built-in evaluator answers what
//! the gate lets through in practice: numbers (decimal, `0x` hex),
//! `+ - * / ^ ! %`, `×`, superscript powers, parentheses, the common
//! functions and `pi`/`e`, and the `hex=`/`bin=`/`oct=`/`dec=` prefixes,
//! printed as qalculate prints them (16 significant digits, `e`
//! exponents, `−` signs) with "Approximation" past 15 digits.

mod helper;
#[rustfmt::skip]
mod qchar;

use super::{Act, Match, Run, RunnerInfo, cr, rank};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::CALCULATOR,
    name: "Calculator",
    unique: false,
    weak: false,
};

const FUNCTIONS: &[&str] = &[
    "sqrt",
    "cbrt",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "sinh",
    "cosh",
    "tanh",
    "ln",
    "log",
    "log10",
    "log2",
    "exp",
    "abs",
    "floor",
    "ceil",
    "round",
    "trunc",
    "factorial",
    "arcsin",
    "arccos",
    "arctan",
];

fn apply(f: &str, x: f64) -> Option<f64> {
    Some(match f {
        "sqrt" => x.sqrt(),
        "cbrt" => x.cbrt(),
        "sin" => x.sin(),
        "cos" => x.cos(),
        "tan" => x.tan(),
        "asin" | "arcsin" => x.asin(),
        "acos" | "arccos" => x.acos(),
        "atan" | "arctan" => x.atan(),
        "sinh" => x.sinh(),
        "cosh" => x.cosh(),
        "tanh" => x.tanh(),
        // qalculate's `log` is the natural logarithm.
        "ln" | "log" => x.ln(),
        "log10" => x.log10(),
        "log2" => x.log2(),
        "exp" => x.exp(),
        "abs" => x.abs(),
        "floor" => x.floor(),
        "ceil" => x.ceil(),
        "round" => x.round(),
        "trunc" => x.trunc(),
        "factorial" => factorial(x)?,
        _ => return None,
    })
}

fn factorial(x: f64) -> Option<f64> {
    if x < 0.0 || x.fract() != 0.0 || x > 170.0 {
        return None;
    }
    Some((1..=x as u32).fold(1.0, |a, k| a * f64::from(k)))
}

struct Parser<'a> {
    s: &'a [char],
    i: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn expr(&mut self) -> Option<f64> {
        let mut v = self.term()?;
        loop {
            if self.eat('+') {
                v += self.term()?;
            } else if self.eat('-') {
                v -= self.term()?;
            } else {
                return Some(v);
            }
        }
    }
    fn term(&mut self) -> Option<f64> {
        let mut v = self.unary()?;
        loop {
            if self.eat('*') {
                v *= self.unary()?;
            } else if self.eat('/') {
                v /= self.unary()?;
            } else if matches!(self.peek(), Some(c) if c == '(' || c.is_alphabetic() || c == 'π') {
                // Implicit multiplication: `2(3)`, `2pi`.
                v *= self.unary()?;
            } else {
                return Some(v);
            }
        }
    }
    fn unary(&mut self) -> Option<f64> {
        if self.eat('-') {
            return Some(-self.unary()?);
        }
        if self.eat('+') {
            return self.unary();
        }
        self.power()
    }
    fn power(&mut self) -> Option<f64> {
        let base = self.postfix()?;
        if self.eat('^') {
            return Some(base.powf(self.unary()?));
        }
        Some(base)
    }
    fn postfix(&mut self) -> Option<f64> {
        let mut v = self.primary()?;
        loop {
            if self.eat('!') {
                v = factorial(v)?;
            } else if self.eat('%') {
                v /= 100.0;
            } else {
                return Some(v);
            }
        }
    }
    fn primary(&mut self) -> Option<f64> {
        let c = self.peek()?;
        if self.eat('(') {
            let v = self.expr()?;
            self.eat(')');
            return Some(v);
        }
        if c == 'π' {
            self.i += 1;
            return Some(std::f64::consts::PI);
        }
        if c.is_ascii_digit() || c == '.' {
            return self.number();
        }
        if c.is_ascii_alphabetic() {
            let start = self.i;
            while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric()) {
                self.i += 1;
            }
            let mut name: String = self.s[start..self.i]
                .iter()
                .collect::<String>()
                .to_lowercase();
            // `sqrt4` (spaces are removed before parsing) is `sqrt 4`.
            if !FUNCTIONS.contains(&name.as_str()) && !matches!(name.as_str(), "pi" | "e") {
                self.i = start;
                while matches!(self.peek(), Some(c) if c.is_ascii_alphabetic()) {
                    self.i += 1;
                }
                name = self.s[start..self.i]
                    .iter()
                    .collect::<String>()
                    .to_lowercase();
            }
            return match name.as_str() {
                "pi" => Some(std::f64::consts::PI),
                "e" => Some(std::f64::consts::E),
                f if FUNCTIONS.contains(&f) => {
                    let arg = if self.peek() == Some('(') {
                        self.primary()?
                    } else {
                        self.postfix()?
                    };
                    apply(f, arg)
                }
                _ => None,
            };
        }
        None
    }
    fn number(&mut self) -> Option<f64> {
        let rest: String = self.s[self.i..].iter().collect();
        if let Some(h) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            let n = h.chars().take_while(char::is_ascii_hexdigit).count();
            self.i += 2 + n;
            return u64::from_str_radix(&h[..n], 16).ok().map(|v| v as f64);
        }
        let start = self.i;
        while matches!(self.peek(), Some(c) if c.is_ascii_digit() || c == '.') {
            self.i += 1;
        }
        if matches!(self.peek(), Some('e' | 'E'))
            && matches!(self.s.get(self.i + 1), Some(c) if c.is_ascii_digit() || *c == '-' || *c == '+')
        {
            self.i += 2;
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        self.s[start..self.i]
            .iter()
            .collect::<String>()
            .parse()
            .ok()
    }
}

/// `cmd` (spaces removed) evaluated, or `None` if it does not parse.
fn evaluate(cmd: &str) -> Option<f64> {
    let mut t = String::new();
    for c in cmd.chars() {
        match c {
            '×' | '·' => t.push('*'),
            '÷' => t.push('/'),
            '−' => t.push('-'),
            '⁰' | '¹' | '²' | '³' | '⁴' | '⁵' | '⁶' | '⁷' | '⁸' | '⁹' => {
                if !t.ends_with('^') {
                    t.push('^');
                }
                t.push(char::from_digit(
                    "⁰¹²³⁴⁵⁶⁷⁸⁹".chars().position(|x| x == c)? as u32,
                    10,
                )?);
            }
            _ => t.push(c),
        }
    }
    let t = t.replace("**", "^");
    let s: Vec<char> = t.chars().collect();
    let mut p = Parser { s: &s, i: 0 };
    let v = p.expr()?;
    (p.i == s.len() && v.is_finite()).then_some(v)
}

/// qalculate's decimal output with the runner's print options: the value
/// to 16 significant digits; a result that floating point only blurred
/// (`0.1+0.2`) prints exactly.
fn format(v: f64) -> (String, bool) {
    let sign = if v < 0.0 { "\u{2212}" } else { "" };
    let a = v.abs();
    if a.fract() == 0.0 && a < 1e16 {
        return (format!("{sign}{a:.0}"), false);
    }
    let sci = |digits: usize| format!("{:.*e}", digits - 1, a);
    // Exact to 15 digits and shorter than that: floating-point noise.
    let s15: f64 = sci(15).parse().unwrap_or(a);
    let shortest = format!("{s15:e}");
    let exact = shortest
        .split('e')
        .next()
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_digit)
        .count()
        < 15;
    let x: f64 = if exact {
        s15
    } else {
        sci(16).parse().unwrap_or(a)
    };
    let exp = if x == 0.0 {
        0
    } else {
        x.log10().floor() as i32
    };
    let body = if (-7..16).contains(&exp) {
        let mut s = format!("{:.*}", (15 - exp).clamp(0, 30) as usize, x);
        if s.contains('.') {
            s = s.trim_end_matches('0').trim_end_matches('.').to_owned();
        }
        s
    } else {
        let s = sci(16);
        let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
        let m = if m.contains('.') {
            m.trim_end_matches('0').trim_end_matches('.')
        } else {
            m
        };
        let e = e.replace('-', "\u{2212}");
        format!("{m}e{e}")
    };
    (format!("{sign}{body}"), !exact)
}

/// An integer as qalculate prints it in base 16 (`0xFF`, `−0x1`),
/// 8 (`012`) or 2 (two's complement in 8, 16, 32 or 64 bits, in groups
/// of four: `1111 1011` for −5).
fn in_base(v: f64, base: u32) -> Option<String> {
    if v.fract() != 0.0 || v.abs() >= 2f64.powi(63) {
        return None;
    }
    let n = v.abs() as u64;
    let sign = if v < 0.0 { "\u{2212}" } else { "" };
    match base {
        16 => Some(format!("{sign}0x{n:X}")),
        8 => Some(format!("{sign}0{n:o}")),
        2 => {
            let i = v as i64;
            let bits = [8u32, 16, 32, 64]
                .into_iter()
                .find(|&b| b == 64 || (-(1i64 << (b - 1))..1i64 << (b - 1)).contains(&i))?;
            let word = if bits == 64 {
                i as u64
            } else {
                (i as u64) & ((1u64 << bits) - 1)
            };
            let s = format!("{word:0width$b}", width = bits as usize);
            let groups: Vec<&str> = (0..s.len()).step_by(4).map(|k| &s[k..k + 4]).collect();
            Some(groups.join(" "))
        }
        _ => None,
    }
}

/// `QChar::isLetter` / `QChar::isDigit` on one UTF-16 unit: a character
/// outside the BMP is two surrogates, neither.
fn qchar(table: &[(u16, u16)], c: char) -> bool {
    let Ok(u) = u16::try_from(u32::from(c)) else {
        return false;
    };
    table
        .binary_search_by(|&(a, b)| {
            if b < u {
                std::cmp::Ordering::Less
            } else if a > u {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn is_letter(c: char) -> bool {
    qchar(qchar::LETTERS, c)
}

fn is_digit(c: char) -> bool {
    qchar(qchar::DIGITS, c)
}

/// `QalculateEngine::findPrefix`'s names (`s_commonBaseMappings`); also
/// any `base<n>`.
const PREFIXES: &[&str] = &[
    "roman",
    "time",
    "bin",
    "oct",
    "dec",
    "duo",
    "hex",
    "sexa",
    "pi",
    "e",
    "sqrt2",
    "golden",
    "supergolden",
    "unicode",
    "bijective",
    "b26",
    "fp16",
    "fp32",
    "fp64",
    "fp80",
    "fp128",
    "sexa2",
    "sexa3",
    "latitude",
    "latitude2",
    "longitude",
    "longitude2",
    "bcd",
];

/// `([a-zA-Z]+[0-9]*)\(.+\)`, searched: the name of the first function
/// call.
fn function_call(cmd: &str) -> Option<String> {
    let b = cmd.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_alphabetic() {
            let start = i;
            while i < b.len() && b[i].is_ascii_alphabetic() {
                i += 1;
            }
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            // `.+\)`: one character at least, then a `)`.
            if i < b.len() && b[i] == b'(' && cmd[i + 1..].chars().skip(1).any(|c| c == ')') {
                return Some(cmd[start..i].to_owned());
            }
        } else {
            i += 1;
        }
    }
    None
}

/// `QLocale().decimalPoint()` and `groupSeparator()`, from the locale the
/// environment names for numbers (`LC_ALL`, `LC_NUMERIC`, `LANG`), as Qt's
/// system locale reads it; Qt's C locale (`.` and `,`) when it names none.
fn numeric() -> &'static (String, String) {
    static N: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    N.get_or_init(|| {
        let c = (".".to_owned(), ",".to_owned());
        let name = ["LC_ALL", "LC_NUMERIC", "LANG"]
            .iter()
            .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
            .unwrap_or_default();
        if name.is_empty() || name == "C" || name.starts_with("C.") || name == "POSIX" {
            return c;
        }
        let Ok(cname) = std::ffi::CString::new(name) else {
            return c;
        };
        // SAFETY: a valid locale name; the strings nl_langinfo_l returns
        // are copied before the locale is freed.
        unsafe {
            let loc = libc::newlocale(libc::LC_NUMERIC_MASK, cname.as_ptr(), std::ptr::null_mut());
            if loc.is_null() {
                return c;
            }
            let get = |item| {
                let p = libc::nl_langinfo_l(item, loc);
                if p.is_null() {
                    String::new()
                } else {
                    std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            let out = (get(libc::RADIXCHAR), get(libc::THOUSEP));
            libc::freelocale(loc);
            if out.0.is_empty() { c } else { out }
        }
    })
}

/// `CalculatorRunner::userFriendlySubstitutions`.
fn substitutions(cmd: &mut String) {
    let (point, group) = numeric();
    if point != "." {
        *cmd = cmd.replace(point.as_str(), ".");
    } else if !cmd.contains('[') && !cmd.contains(']') {
        if !group.is_empty() {
            *cmd = cmd.replace(group.as_str(), "");
        }
        *cmd = cmd.replace(',', ".");
    }
}

/// What `CalculatorRunner::match` decides before calculating.
#[derive(Debug, PartialEq)]
enum Gate {
    /// "life" or "universe".
    Answer,
    /// Calculate `cmd`, printing in the base the lower-cased `prefix`
    /// names if one was found, once `function` (if any) is known.
    Calculate {
        cmd: String,
        prefix: Option<String>,
        function: Option<String>,
    },
}

/// `CalculatorRunner::match` up to the calculation.
fn gate(term: &str) -> Option<Gate> {
    let mut cmd: String = term.trim().chars().filter(|c| *c != ' ').collect();
    if super::letters(&cmd) < 2 {
        return None;
    }
    if cmd.eq_ignore_ascii_case("universe") || cmd.eq_ignore_ascii_case("life") {
        return Some(Gate::Answer);
    }
    let mut prefix = None;
    if let Some(eq) = cmd.find('=')
        && eq != cmd.len() - 1
    {
        let p = cmd[..eq].to_lowercase();
        if p.is_empty() || PREFIXES.contains(&p.as_str()) || p.starts_with("base") {
            prefix = Some(p);
        }
    }
    let hex = {
        let l = cmd.to_lowercase();
        l.match_indices("0x")
            .any(|(i, _)| l[i + 2..].starts_with(|c: char| c.is_ascii_hexdigit()))
    };
    if !hex {
        // `userFriendlyMultiplication`: × and an `x` between digits.
        let c: Vec<char> = cmd.replace('×', "*").chars().collect();
        cmd = (0..c.len())
            .map(|i| {
                let between = i > 0
                    && i + 1 < c.len()
                    && is_digit(c[i - 1])
                    && (is_digit(c[i + 1]) || c[i + 1] == ',' || c[i + 1] == '.');
                if c[i] == 'x' && between { '*' } else { c[i] }
            })
            .collect();
    }
    let mut function = None;
    if prefix.is_some() {
        cmd = cmd[cmd.find('=').map_or(0, |i| i + 1)..].to_owned();
    } else if cmd.ends_with('=') {
        cmd.pop();
    } else if let Some(f) = function_call(&cmd) {
        function = Some(f);
    } else if !hex && (cmd.chars().any(|c| is_letter(c) && c != '!') || !cmd.chars().any(is_digit))
    {
        return None;
    }
    if cmd.is_empty() {
        return None;
    }
    substitutions(&mut cmd);
    Some(Gate::Calculate {
        cmd,
        prefix,
        function,
    })
}

/// The match for a calculation's printed result, `.` made the locale's
/// decimal point, if the runner shows it.
fn result(term: &str, cmd: &str, prefix: bool, printed: &str, approx: bool) -> Option<Match> {
    let text = printed.replace('.', &numeric().0);
    (!text.is_empty() && (prefix || text != cmd)).then(|| {
        let mut m = matched(term, text, cr::HIGH);
        if approx {
            m.subtext = "Approximation".into();
        }
        m
    })
}

fn matched(term: &str, text: String, cat: u8) -> Match {
    Match {
        info: &INFO,
        id: term.to_owned(),
        text: text.clone(),
        subtext: String::new(),
        icon: "accessories-calculator".into(),
        category: String::new(),
        category_relevance: cat,
        relevance: 0.7,
        run: Run::Query(text.clone()),
        actions: vec![Act {
            text: "Copy to Clipboard".into(),
            icon: "edit-copy".into(),
            run: Run::Copy(text),
        }],
        app: None,
        multiline: false,
        image: None,
    }
}

/// `CalculatorRunner::match`, the part that answers at once: "life" and
/// "universe", and calculations when libqalculate is not there (the
/// built-in evaluator); with it, [`query`] calculates.
pub fn run(term: &str, out: &mut Vec<Match>) {
    match gate(term) {
        Some(Gate::Answer) => {
            let mut x = matched(term, "42".into(), cr::MODERATE);
            x.actions.clear();
            out.push(x);
        }
        Some(Gate::Calculate {
            cmd,
            prefix,
            function,
        }) if !helper::available() => {
            out.extend(builtin(term, &cmd, prefix.as_deref(), function.as_deref()));
        }
        _ => {}
    }
}

/// The built-in evaluator in place of libqalculate.
fn builtin(term: &str, cmd: &str, prefix: Option<&str>, function: Option<&str>) -> Option<Match> {
    if function.is_some_and(|f| !FUNCTIONS.contains(&f.to_lowercase().as_str())) {
        return None;
    }
    let base = match prefix {
        None | Some("" | "dec") => 10,
        Some("hex") => 16,
        Some("oct") => 8,
        Some("bin") => 2,
        // Bases only libqalculate prints.
        Some(_) => return None,
    };
    let v = evaluate(cmd)?;
    let (text, approx) = match base {
        10 => format(v),
        b => match in_base(v, b) {
            Some(s) => (s, false),
            None => format(v),
        },
    };
    result(term, cmd, prefix.is_some(), &text, approx)
}

/// `CalculatorRunner::match`'s calculation through libqalculate (the
/// `caelum-qalc` helper): `reply` gets the match, if any, on another
/// thread. Returns whether the helper was asked (else `reply` is
/// dropped).
pub fn query(term: &str, reply: super::worker::Reply) -> bool {
    let Some(Gate::Calculate {
        cmd,
        prefix,
        function,
    }) = gate(term)
    else {
        return false;
    };
    if !helper::available() {
        return false;
    }
    let term = term.to_owned();
    let has_prefix = prefix.is_some();
    helper::ask(
        function.as_deref(),
        prefix.as_deref(),
        &cmd.clone(),
        Box::new(move |r| {
            reply(
                r.and_then(|(printed, approx)| result(&term, &cmd, has_prefix, &printed, approx))
                    .into_iter()
                    .collect(),
            );
        }),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The built-in evaluator's answer, helper or not.
    fn one(q: &str) -> Option<(String, String)> {
        let mut v = Vec::new();
        match gate(q) {
            Some(Gate::Calculate {
                cmd,
                prefix,
                function,
            }) => v.extend(builtin(q, &cmd, prefix.as_deref(), function.as_deref())),
            _ => run(q, &mut v),
        }
        v.into_iter().next().map(|m| (m.text, m.subtext))
    }

    /// libqalculate's answer through the helper: `None` without the
    /// helper. A reply of nothing is asked again, in case another test's
    /// query took its place.
    fn qalc(q: &str) -> Option<Option<(String, String)>> {
        if !helper::available() {
            return None;
        }
        let mut last = None;
        for _ in 0..3 {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut answer = Vec::new();
            run(q, &mut answer);
            if !query(
                q,
                Box::new(move |m| {
                    let _ = tx.send(m.into_iter().next().map(|m| (m.text, m.subtext)));
                }),
            ) {
                return Some(answer.into_iter().next().map(|m| (m.text, m.subtext)));
            }
            last = rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("caelum-qalc answers");
            if last.is_some() {
                break;
            }
        }
        Some(last)
    }

    /// KDE's results through the installed libqalculate: the upstream
    /// test table (`calculatorrunnertest.cpp`), big integers and the
    /// cases the built-in evaluator cannot give.
    #[test]
    fn libqalculate() {
        if qalc("1+1").is_none() {
            eprintln!("caelum-qalc not built or no libqalculate: skipped");
            return;
        }
        let exact = |q: &str, want: &str| {
            assert_eq!(
                qalc(q).flatten(),
                Some((want.to_owned(), String::new())),
                "{q}"
            );
        };
        let approx = |q: &str, want: &str| {
            assert_eq!(
                qalc(q).flatten(),
                Some((want.to_owned(), "Approximation".to_owned())),
                "{q}"
            );
        };
        let none = |q: &str| assert_eq!(qalc(q).flatten(), None, "{q}");
        for (q, want) in [
            ("1+1", "2"),
            ("2-1", "1"),
            ("2*2", "4"),
            ("6/2", "3"),
            ("2^3", "8"),
            ("25x4", "100"),
            ("5!", "120"),
            ("2³", "8"),
            ("0xf", "15"),
            ("0xF", "15"),
            ("=0xF", "15"),
            ("hex=15", "0xF"),
            ("hex=15+15", "0x1E"),
            ("0xF+0xF", "30"),
            ("0xF*0xF", "225"),
            ("0x12+1", "19"),
            ("1+0x12", "19"),
            ("life", "42"),
            ("universe", "42"),
            ("sqrt(4)", "2"),
            ("=sqrt(4)", "2"),
            ("=sqrt 4", "2"),
            ("1 + sqrt(4)", "3"),
            ("factorial2(4)", "8"),
            // Arbitrary precision: exact, printed to 16 digits.
            ("2^100", "1.267650600228229e30"),
            ("100!", "9.332621544394415e157"),
            ("2^64", "1.844674407370955e19"),
            ("2^53+1", "9007199254740993"),
            ("1/3", "0.3333333333333333"),
            ("0.1+0.2", "0.3"),
            ("2-5", "\u{2212}3"),
            // Prefixes only libqalculate prints.
            ("roman=1999", "MCMXCIX"),
            ("base3=10", "101"),
            ("bin=10", "0000 1010"),
            ("bin=255", "0000 0000 1111 1111"),
            ("bin=-5", "1111 1011"),
            ("oct=10", "012"),
            ("oct=-8", "\u{2212}010"),
            ("hex=-1", "\u{2212}0x1"),
        ] {
            exact(q, want);
        }
        approx("5^1234567", "2.001442445042645e862925");
        approx("sqrt(2)", "1.414213562373095");
        none("sqrt 4");
        none("SDL_VIDEODRIVER=");
        none("foo(2)");
        none("42");
        none("firefox");
        if numeric() == &(".".to_owned(), ",".to_owned()) {
            // The group separator goes (BUG 406388).
            exact("1,000+1", "1001");
        }
    }

    /// The upstream runner's test table (`calculatorrunnertest.cpp`).
    #[test]
    fn upstream_cases() {
        for (q, want) in [
            ("1+1", "2"),
            ("2-1", "1"),
            ("2*2", "4"),
            ("6/2", "3"),
            ("2^3", "8"),
            ("25x4", "100"),
            ("5!", "120"),
            ("2³", "8"),
            ("0xf", "15"),
            ("0xF", "15"),
            ("=0xF", "15"),
            ("hex=15", "0xF"),
            ("hex=15+15", "0x1E"),
            ("0xF+0xF", "30"),
            ("0xF*0xF", "225"),
            ("0x12+1", "19"),
            ("1+0x12", "19"),
            ("life", "42"),
            ("universe", "42"),
        ] {
            assert_eq!(one(q).map(|x| x.0).as_deref(), Some(want), "{q}");
        }
        assert!(one("SDL_VIDEODRIVER=").is_none());
        assert!(one("sqrt(4)").is_some());
        assert!(one("=sqrt(4)").is_some());
        assert_eq!(one("=sqrt 4").map(|x| x.0).as_deref(), Some("2"));
        assert!(one("sqrt 4").is_none());
        assert!(one("1 + sqrt(4)").is_some());
        assert!(one("42").is_none());
        assert!(one("firefox").is_none());
    }

    /// The gate's details: `.+` in the function pattern, Qt's letter and
    /// digit classes per UTF-16 unit, the group separator.
    #[test]
    fn gate_details() {
        assert_eq!(function_call("f()"), None);
        assert_eq!(function_call("f(1)").as_deref(), Some("f"));
        assert_eq!(function_call("2*ab12(x)").as_deref(), Some("ab12"));
        assert_eq!(function_call("ab+c(\u{e9})").as_deref(), Some("c"));
        // Not digits to Qt: superscripts and fractions (No), astral Nd.
        assert!(gate("\u{bd}+\u{bd}").is_none());
        assert!(gate("\u{1d7cf}+\u{1d7cf}").is_none());
        // Digits to Qt: other scripts' Nd. Letters stop the gate.
        assert!(gate("\u{661}+\u{662}").is_some());
        assert!(gate("2+\u{3c0}").is_none());
        // A letter-number (Nl) is no letter to Qt.
        assert!(gate("2+\u{2167}").is_some());
        if numeric() == &(".".to_owned(), ",".to_owned()) {
            assert_eq!(
                gate("1,000.5+1"),
                Some(Gate::Calculate {
                    cmd: "1000.5+1".into(),
                    prefix: None,
                    function: None
                })
            );
        }
    }

    #[test]
    fn printing() {
        assert_eq!(one("bin=-5"), Some(("1111 1011".into(), String::new())));
        assert_eq!(
            one("bin=255"),
            Some(("0000 0000 1111 1111".into(), String::new()))
        );
        assert_eq!(one("oct=10"), Some(("012".into(), String::new())));
        assert_eq!(one("roman=12"), None);
        assert_eq!(
            one("1/3"),
            Some(("0.3333333333333333".into(), "Approximation".into()))
        );
        assert_eq!(one("0.1+0.2"), Some(("0.3".into(), String::new())));
        assert_eq!(one("1/4"), Some(("0.25".into(), String::new())));
        assert_eq!(one("2-5"), Some(("\u{2212}3".into(), String::new())));
        assert_eq!(
            one("2^100"),
            Some(("1.267650600228229e30".into(), "Approximation".into()))
        );
    }
}

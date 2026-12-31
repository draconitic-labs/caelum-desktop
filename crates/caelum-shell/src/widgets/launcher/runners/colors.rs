//! Colors (kdeplasma-addons `runners/colors`) and Special Characters
//! (`runners/characters`): a colour written as `#hex`, `0x`hex, bare hex,
//! an SVG name or an `rgb(a)` triplet shows that colour with its other
//! notations; `#` and a hexadecimal code point shows the character. Both
//! copy to the clipboard.

use super::{Match, Run, RunnerInfo, cr, rank};

pub static COLORS: RunnerInfo = RunnerInfo {
    rank: rank::COLORS,
    name: "Colors",
    unique: false,
    weak: false,
};

pub static CHARS: RunnerInfo = RunnerInfo {
    rank: rank::CHARS,
    name: "Special Characters",
    unique: false,
    weak: false,
};

/// `QColor::colorNames()` and their values (ARGB), as Qt 6.11's `rgbTbl`
/// holds them, in its (alphabetical) order.
const NAMED: [(&str, u32); 148] = [
    ("aliceblue", 0xfff0f8ff),
    ("antiquewhite", 0xfffaebd7),
    ("aqua", 0xff00ffff),
    ("aquamarine", 0xff7fffd4),
    ("azure", 0xfff0ffff),
    ("beige", 0xfff5f5dc),
    ("bisque", 0xffffe4c4),
    ("black", 0xff000000),
    ("blanchedalmond", 0xffffebcd),
    ("blue", 0xff0000ff),
    ("blueviolet", 0xff8a2be2),
    ("brown", 0xffa52a2a),
    ("burlywood", 0xffdeb887),
    ("cadetblue", 0xff5f9ea0),
    ("chartreuse", 0xff7fff00),
    ("chocolate", 0xffd2691e),
    ("coral", 0xffff7f50),
    ("cornflowerblue", 0xff6495ed),
    ("cornsilk", 0xfffff8dc),
    ("crimson", 0xffdc143c),
    ("cyan", 0xff00ffff),
    ("darkblue", 0xff00008b),
    ("darkcyan", 0xff008b8b),
    ("darkgoldenrod", 0xffb8860b),
    ("darkgray", 0xffa9a9a9),
    ("darkgreen", 0xff006400),
    ("darkgrey", 0xffa9a9a9),
    ("darkkhaki", 0xffbdb76b),
    ("darkmagenta", 0xff8b008b),
    ("darkolivegreen", 0xff556b2f),
    ("darkorange", 0xffff8c00),
    ("darkorchid", 0xff9932cc),
    ("darkred", 0xff8b0000),
    ("darksalmon", 0xffe9967a),
    ("darkseagreen", 0xff8fbc8f),
    ("darkslateblue", 0xff483d8b),
    ("darkslategray", 0xff2f4f4f),
    ("darkslategrey", 0xff2f4f4f),
    ("darkturquoise", 0xff00ced1),
    ("darkviolet", 0xff9400d3),
    ("deeppink", 0xffff1493),
    ("deepskyblue", 0xff00bfff),
    ("dimgray", 0xff696969),
    ("dimgrey", 0xff696969),
    ("dodgerblue", 0xff1e90ff),
    ("firebrick", 0xffb22222),
    ("floralwhite", 0xfffffaf0),
    ("forestgreen", 0xff228b22),
    ("fuchsia", 0xffff00ff),
    ("gainsboro", 0xffdcdcdc),
    ("ghostwhite", 0xfff8f8ff),
    ("gold", 0xffffd700),
    ("goldenrod", 0xffdaa520),
    ("gray", 0xff808080),
    ("green", 0xff008000),
    ("greenyellow", 0xffadff2f),
    ("grey", 0xff808080),
    ("honeydew", 0xfff0fff0),
    ("hotpink", 0xffff69b4),
    ("indianred", 0xffcd5c5c),
    ("indigo", 0xff4b0082),
    ("ivory", 0xfffffff0),
    ("khaki", 0xfff0e68c),
    ("lavender", 0xffe6e6fa),
    ("lavenderblush", 0xfffff0f5),
    ("lawngreen", 0xff7cfc00),
    ("lemonchiffon", 0xfffffacd),
    ("lightblue", 0xffadd8e6),
    ("lightcoral", 0xfff08080),
    ("lightcyan", 0xffe0ffff),
    ("lightgoldenrodyellow", 0xfffafad2),
    ("lightgray", 0xffd3d3d3),
    ("lightgreen", 0xff90ee90),
    ("lightgrey", 0xffd3d3d3),
    ("lightpink", 0xffffb6c1),
    ("lightsalmon", 0xffffa07a),
    ("lightseagreen", 0xff20b2aa),
    ("lightskyblue", 0xff87cefa),
    ("lightslategray", 0xff778899),
    ("lightslategrey", 0xff778899),
    ("lightsteelblue", 0xffb0c4de),
    ("lightyellow", 0xffffffe0),
    ("lime", 0xff00ff00),
    ("limegreen", 0xff32cd32),
    ("linen", 0xfffaf0e6),
    ("magenta", 0xffff00ff),
    ("maroon", 0xff800000),
    ("mediumaquamarine", 0xff66cdaa),
    ("mediumblue", 0xff0000cd),
    ("mediumorchid", 0xffba55d3),
    ("mediumpurple", 0xff9370db),
    ("mediumseagreen", 0xff3cb371),
    ("mediumslateblue", 0xff7b68ee),
    ("mediumspringgreen", 0xff00fa9a),
    ("mediumturquoise", 0xff48d1cc),
    ("mediumvioletred", 0xffc71585),
    ("midnightblue", 0xff191970),
    ("mintcream", 0xfff5fffa),
    ("mistyrose", 0xffffe4e1),
    ("moccasin", 0xffffe4b5),
    ("navajowhite", 0xffffdead),
    ("navy", 0xff000080),
    ("oldlace", 0xfffdf5e6),
    ("olive", 0xff808000),
    ("olivedrab", 0xff6b8e23),
    ("orange", 0xffffa500),
    ("orangered", 0xffff4500),
    ("orchid", 0xffda70d6),
    ("palegoldenrod", 0xffeee8aa),
    ("palegreen", 0xff98fb98),
    ("paleturquoise", 0xffafeeee),
    ("palevioletred", 0xffdb7093),
    ("papayawhip", 0xffffefd5),
    ("peachpuff", 0xffffdab9),
    ("peru", 0xffcd853f),
    ("pink", 0xffffc0cb),
    ("plum", 0xffdda0dd),
    ("powderblue", 0xffb0e0e6),
    ("purple", 0xff800080),
    ("red", 0xffff0000),
    ("rosybrown", 0xffbc8f8f),
    ("royalblue", 0xff4169e1),
    ("saddlebrown", 0xff8b4513),
    ("salmon", 0xfffa8072),
    ("sandybrown", 0xfff4a460),
    ("seagreen", 0xff2e8b57),
    ("seashell", 0xfffff5ee),
    ("sienna", 0xffa0522d),
    ("silver", 0xffc0c0c0),
    ("skyblue", 0xff87ceeb),
    ("slateblue", 0xff6a5acd),
    ("slategray", 0xff708090),
    ("slategrey", 0xff708090),
    ("snow", 0xfffffafa),
    ("springgreen", 0xff00ff7f),
    ("steelblue", 0xff4682b4),
    ("tan", 0xffd2b48c),
    ("teal", 0xff008080),
    ("thistle", 0xffd8bfd8),
    ("tomato", 0xffff6347),
    ("transparent", 0x00000000),
    ("turquoise", 0xff40e0d0),
    ("violet", 0xffee82ee),
    ("wheat", 0xfff5deb3),
    ("white", 0xffffffff),
    ("whitesmoke", 0xfff5f5f5),
    ("yellow", 0xffffff00),
    ("yellowgreen", 0xff9acd32),
];

/// `QColor::fromString`: `#rgb`, `#rrggbb`, `#aarrggbb`,
/// `#rrrgggbbb`, `#rrrrggggbbbb`, or a name (case and spaces ignored).
/// ARGB, 8 bits a channel.
fn parse(s: &str) -> Option<u32> {
    if let Some(h) = s.strip_prefix('#') {
        if !h.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let ch = |i: usize, n: usize| u32::from_str_radix(&h[i * n..(i + 1) * n], 16).ok();
        // Wider channels keep their top 8 bits, as Qt's 16-bit storage
        // then `red()` do.
        let top = |v: u32, n: usize| if n >= 2 { v >> (4 * (n - 2)) } else { v * 17 };
        return match h.len() {
            3 | 6 | 9 | 12 => {
                let n = h.len() / 3;
                let (r, g, b) = (top(ch(0, n)?, n), top(ch(1, n)?, n), top(ch(2, n)?, n));
                Some(0xff00_0000 | r << 16 | g << 8 | b)
            }
            8 => u32::from_str_radix(h, 16).ok(),
            _ => None,
        };
    }
    let key: String = s
        .chars()
        .filter(|c| *c != ' ')
        .collect::<String>()
        .to_lowercase();
    NAMED.iter().find(|(n, _)| *n == key).map(|(_, v)| *v)
}

/// The colors runner's `rgb(a)` expression, matched greedily as the regex
/// engine matches it here: `^(rgba?)?\s*\(?\s*(\d{1,3})[,\s]\s*(\d{1,3})[,\s]\s*(\d{1,3})[,\s]{0,1}\s*(\d{1,3})?\)?$`.
fn rgb(q: &str) -> Option<u32> {
    let b = q.as_bytes();
    let mut i = 0;
    let prefix = if q.starts_with("rgba") {
        i = 4;
        Some(true)
    } else if q.starts_with("rgb") {
        i = 3;
        Some(false)
    } else {
        None
    };
    let ws = |i: &mut usize| {
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
    };
    let num = |i: &mut usize| -> Option<u32> {
        let s = *i;
        while *i < b.len() && *i - s < 3 && b[*i].is_ascii_digit() {
            *i += 1;
        }
        (*i > s).then(|| q[s..*i].parse().ok()).flatten()
    };
    let sep = |i: &mut usize| -> bool {
        let ok = *i < b.len() && (b[*i] == b',' || b[*i].is_ascii_whitespace());
        if ok {
            *i += 1;
        }
        ok
    };
    ws(&mut i);
    if i < b.len() && b[i] == b'(' {
        i += 1;
    }
    ws(&mut i);
    let r = num(&mut i)?;
    if !sep(&mut i) {
        return None;
    }
    ws(&mut i);
    let g = num(&mut i)?;
    if !sep(&mut i) {
        return None;
    }
    ws(&mut i);
    let bl = num(&mut i)?;
    sep(&mut i);
    ws(&mut i);
    let a = num(&mut i);
    if i < b.len() && b[i] == b')' {
        i += 1;
    }
    if i != b.len() {
        return None;
    }
    match (prefix, a) {
        (Some(true), None) | (Some(false), Some(_)) => return None,
        _ => {}
    }
    let a = a.unwrap_or(255);
    // `QColor(r, g, b, a)` is invalid outside 0..=255.
    if [r, g, bl, a].iter().any(|v| *v > 255) {
        return None;
    }
    Some(a << 24 | r << 16 | g << 8 | bl)
}

/// `QColor::getCmykF`, as percentages rounded.
fn cmyk(argb: u32) -> [f32; 4] {
    let ch = |s: u32| ((argb >> s) & 0xff) as f32 / 255.0;
    let (mut c, mut m, mut y) = (1.0 - ch(16), 1.0 - ch(8), 1.0 - ch(0));
    let k = c.min(m).min(y);
    if (k - 1.0).abs() > 1e-5 {
        c = (c - k) / (1.0 - k);
        m = (m - k) / (1.0 - k);
        y = (y - k) / (1.0 - k);
    } else {
        (c, m, y) = (0.0, 0.0, 0.0);
    }
    [c, m, y, k].map(|v| (v * 100.0).round())
}

pub fn colors(q: &str, out: &mut Vec<Match>) {
    if super::letters(q) < 3 {
        return;
    }
    let color = parse(q)
        .or_else(|| {
            (matches!(q.len(), 6 | 8))
                .then(|| parse(&format!("#{q}")))
                .flatten()
        })
        .or_else(|| q.strip_prefix("0x").and_then(|h| parse(&format!("#{h}"))))
        .or_else(|| rgb(q));
    let Some(c) = color else { return };
    let (a, r, g, b) = (c >> 24, (c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff);
    let hex = if a < 255 {
        format!("#{c:08x}")
    } else {
        format!("#{:06x}", c & 0xff_ffff)
    };
    let name = NAMED
        .iter()
        .find(|(_, v)| *v == c)
        .map(|(n, _)| (*n).to_owned());
    let mut lines = Vec::new();
    let text = match name {
        Some(n) => {
            lines.push(hex.clone());
            n
        }
        None => hex.clone(),
    };
    lines.push(if a < 255 {
        format!("RGBA: {r}, {g}, {b}, {a}")
    } else {
        format!("RGB: {r}, {g}, {b}")
    });
    let [cc, m, y, k] = cmyk(c);
    lines.push(format!("CMYK: {cc}%, {m}%, {y}%, {k}%"));
    out.push(Match {
        info: &COLORS,
        id: String::new(),
        text,
        subtext: lines.join("\n"),
        icon: format!("color:{hex}"),
        category: String::new(),
        category_relevance: cr::MODERATE,
        relevance: 0.7,
        run: Run::Copy(hex),
        actions: Vec::new(),
        app: None,
        multiline: false,
        image: None,
    });
}

/// `CharacterRunner::match`: the trigger `#` and a code point (spaces
/// ignored) up to U+FFFF.
pub fn chars(q: &str, out: &mut Vec<Match>) {
    if !q.starts_with('#') || super::letters(q) < 2 {
        return;
    }
    let term: String = q.chars().filter(|c| *c != ' ').skip(1).collect();
    let digits = term
        .strip_prefix("0x")
        .or_else(|| term.strip_prefix("0X"))
        .unwrap_or(&term);
    let Ok(code) = u32::from_str_radix(digits, 16) else {
        return;
    };
    let Some(ch) = char::from_u32(code).filter(|_| code <= 0xffff) else {
        return;
    };
    out.push(Match {
        info: &CHARS,
        id: String::new(),
        text: ch.to_string(),
        subtext: String::new(),
        icon: "accessories-character-map".into(),
        category: String::new(),
        category_relevance: cr::HIGHEST,
        relevance: 0.7,
        run: Run::Copy(ch.to_string()),
        actions: Vec::new(),
        app: None,
        multiline: false,
        image: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(q: &str) -> Option<(String, String)> {
        let mut v = Vec::new();
        colors(q, &mut v);
        v.into_iter()
            .next()
            .map(|m| (m.text, m.subtext.lines().next().unwrap_or("").to_owned()))
    }

    /// The upstream runner's test table (`colorrunnertest.cpp`): the text
    /// shown (the name, else the hex).
    #[test]
    fn upstream_cases() {
        for (q, want) in [
            ("#53A3D8", "#53a3d8"),
            ("#53a3d8", "#53a3d8"),
            ("#8053A3D8", "#8053a3d8"),
            ("#5A9", "#55aa99"),
            ("53A3D8", "#53a3d8"),
            ("0x53A3D8", "#53a3d8"),
            ("fuchsia", "fuchsia"),
            ("FUCHSIA", "fuchsia"),
            ("fUcHsIA", "fuchsia"),
            ("#ff00ff", "fuchsia"),
            ("cyan", "aqua"),
            ("83 163 216", "#53a3d8"),
            ("83,163,216", "#53a3d8"),
            ("83, 163, 216", "#53a3d8"),
            ("83,     163,     216", "#53a3d8"),
            ("rgb83 163 216", "#53a3d8"),
            ("rgb 83,163,216", "#53a3d8"),
            ("rgb(83 163 216)", "#53a3d8"),
            ("rgb( 83 163 216 )", "#53a3d8"),
            ("rgb (83 163 216)", "#53a3d8"),
            ("rgb(83, 163, 216", "#53a3d8"),
            ("83 163 216 128", "#8053a3d8"),
            ("83, 163, 216, 128", "#8053a3d8"),
        ] {
            assert_eq!(one(q).map(|x| x.0).as_deref(), Some(want), "{q}");
        }
        assert!(one("rgb(83, 163, 216, 128)").is_none());
        assert!(one("rgba(83, 163, 216)").is_none());
        assert!(one("300 1 1").is_none());
        assert!(one("firefox").is_none());
        let mut v = Vec::new();
        colors("red", &mut v);
        assert_eq!(
            v[0].subtext,
            "#ff0000\nRGB: 255, 0, 0\nCMYK: 0%, 100%, 100%, 0%"
        );
    }

    #[test]
    fn characters() {
        let mut v = Vec::new();
        chars("#41", &mut v);
        chars("# 2 0 a c", &mut v);
        chars("#zz", &mut v);
        chars("#10000", &mut v);
        assert_eq!(
            v.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            ["A", "€"]
        );
    }
}

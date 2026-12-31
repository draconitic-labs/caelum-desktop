//! Icon labels: where a file name may wrap, and the two-line, right-elided
//! label Plasma shows (`FolderItemDelegate.qml`: `Text.Wrap`,
//! `maximumLineCount: 2`, centred).
//!
//! KDE prepares names for wrapping (`KStringHandler::preProcessWrap`): a
//! break is allowed after punctuation and symbols unless a space follows,
//! before an opening bracket, and between camelCase parts of names without
//! spaces. Here those are break positions, so no invisible characters go
//! into the text.

/// Byte offsets where a line may end (the break comes before that byte).
pub fn breaks(text: &str) -> Vec<usize> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let spaced = chars.iter().any(|(_, c)| c.is_whitespace());
    let mut out = Vec::new();
    for (k, &(_, c)) in chars.iter().enumerate() {
        let Some(&(next_at, next)) = chars.get(k + 1) else {
            break;
        };
        let opening = |c: char| matches!(c, '(' | '[' | '{');
        let punct_or_symbol = c.is_ascii_punctuation()
            || (!c.is_alphanumeric() && !c.is_whitespace() && !c.is_control());
        let after = (c.is_whitespace() && !next.is_whitespace())
            || (punct_or_symbol && !opening(c) && c != '\'' && !next.is_whitespace())
            || (!spaced && c.is_lowercase() && next.is_uppercase())
            || (opening(next) && !c.is_whitespace());
        if after {
            out.push(next_at);
        }
    }
    out
}

/// The label's lines: greedy wrapping at [`breaks`] (or inside a word too
/// long for a line), at most `max_lines`, the last one elided with "…"
/// when text remains. `width` measures a string.
pub fn lines(
    text: &str,
    max_width: f32,
    max_lines: usize,
    width: &mut dyn FnMut(&str) -> f32,
) -> Vec<String> {
    let text = text.trim();
    let opportunities = breaks(text);
    let mut out = Vec::new();
    let mut start = 0;
    while start < text.len() && out.len() < max_lines {
        let rest = &text[start..];
        if out.len() + 1 == max_lines || width(rest.trim_end()) <= max_width {
            out.push(elide(rest.trim(), max_width, width));
            break;
        }
        // The last break that fits, else as many characters as fit.
        let fit = opportunities
            .iter()
            .filter(|&&b| b > start)
            .take_while(|&&b| width(text[start..b].trim_end()) <= max_width)
            .last()
            .copied();
        let end = fit.unwrap_or_else(|| {
            let mut end = start + rest.chars().next().map_or(1, char::len_utf8);
            for (i, c) in rest.char_indices().skip(1) {
                if width(&rest[..i + c.len_utf8()]) > max_width {
                    break;
                }
                end = start + i + c.len_utf8();
            }
            end
        });
        out.push(text[start..end].trim().to_owned());
        start = end;
        while text[start..].starts_with(char::is_whitespace) {
            start += text[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    out
}

/// `text` cut to fit `max_width` with "…" at the end, or whole if it fits.
pub fn elide(text: &str, max_width: f32, width: &mut dyn FnMut(&str) -> f32) -> String {
    if width(text) <= max_width {
        return text.to_owned();
    }
    let ends: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .skip(1)
        .chain([text.len()])
        .collect();
    // The longest prefix that fits with the ellipsis (binary search: width
    // grows with the prefix).
    let (mut lo, mut hi) = (0usize, ends.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate = format!("{}…", text[..ends[mid - 1]].trim_end());
        if width(&candidate) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_owned()
    } else {
        format!("{}…", text[..ends[lo - 1]].trim_end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character one unit wide.
    fn mono(s: &str) -> f32 {
        s.chars().count() as f32
    }

    fn at<'a>(text: &'a str, b: &[usize]) -> Vec<&'a str> {
        b.iter().map(|&i| &text[i..]).collect()
    }

    #[test]
    fn break_positions_follow_kde() {
        let t = "btc-solana_eth.desktop";
        assert_eq!(
            at(t, &breaks(t)),
            ["solana_eth.desktop", "eth.desktop", "desktop"]
        );
        let t = "OpenTTD";
        assert_eq!(at(t, &breaks(t)), ["TTD"], "camelCase without spaces");
        let t = "Market Midterms";
        assert_eq!(
            at(t, &breaks(t)),
            ["Midterms"],
            "camelCase rule off with spaces; space breaks"
        );
        let t = "Game(1)";
        assert_eq!(at(t, &breaks(t)), ["(1)"], "before an opening bracket");
        let t = "it's";
        assert!(breaks(t).is_empty(), "never at a quote");
    }

    #[test]
    fn two_lines_then_elided() {
        let mut w = mono;
        assert_eq!(
            lines("Market Biotech", 10.0, 2, &mut w),
            ["Market", "Biotech"]
        );
        assert_eq!(lines("Deskloop", 10.0, 2, &mut w), ["Deskloop"]);
        assert_eq!(
            lines("Market 15m Manual Observer", 10.0, 2, &mut w),
            ["Market 15m", "Manual Ob…"]
        );
        // A word longer than a line breaks inside it.
        assert_eq!(
            lines("Supercalifragilistic", 8.0, 2, &mut w),
            ["Supercal", "ifragil…"]
        );
        assert_eq!(elide("abc", 0.5, &mut w), "…");
    }
}

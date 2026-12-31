//! `COMPOUND_TEXT` decoding, for window titles.
//!
//! Xlib stores a title in `COMPOUND_TEXT` when the locale's text is not all
//! Latin-1 (`XmbTextListToTextProperty` with `XStdICCTextStyle`), and older
//! toolkits set no `_NET_WM_NAME` beside it, so such a title was empty. The
//! encoding is ISO 2022 (X Consortium, "Compound Text Encoding" 1.1): GL
//! starts as ASCII and GR as the right half of ISO 8859-1, escape sequences
//! designate other sets into either half, and `ESC % G` ... `ESC % @` holds
//! UTF-8. The sets Xlib writes are decoded: the ISO 8859 right halves,
//! JIS X 0201 Katakana, and GB 2312, JIS X 0208 and KS C 5601 (through
//! their EUC forms); a character of any other set becomes U+FFFD.

use encoding_rs::{
    Encoding, EUC_JP, EUC_KR, GBK, ISO_8859_10, ISO_8859_13, ISO_8859_14, ISO_8859_15, ISO_8859_16,
    ISO_8859_2, ISO_8859_3, ISO_8859_4, ISO_8859_5, ISO_8859_6, ISO_8859_7, ISO_8859_8, WINDOWS_1254,
};

const ESC: u8 = 0x1b;
const CSI: u8 = 0x9b;

/// A character set designated into GL or GR.
#[derive(Clone, Copy)]
enum Set {
    /// ASCII (or JIS X 0201 Roman, ASCII but for two signs).
    Ascii,
    /// The right half of ISO 8859-1.
    Latin1,
    /// The right half of another ISO 8859 part.
    Iso8859(&'static Encoding),
    /// JIS X 0201 Katakana (half-width).
    Katakana,
    /// A 94x94 set, read through its EUC form.
    Double(&'static Encoding),
    /// A set not decoded here, with its bytes per character.
    Unknown(usize),
}

/// The 96-character set an `ESC - F` designates (ISO-IR final bytes).
fn set96(f: u8) -> Set {
    match f {
        b'A' => Set::Latin1,
        b'B' => Set::Iso8859(ISO_8859_2),
        b'C' => Set::Iso8859(ISO_8859_3),
        b'D' => Set::Iso8859(ISO_8859_4),
        b'F' => Set::Iso8859(ISO_8859_7),
        b'G' => Set::Iso8859(ISO_8859_6),
        b'H' => Set::Iso8859(ISO_8859_8),
        b'L' => Set::Iso8859(ISO_8859_5),
        // ISO 8859-9's right half is windows-1254's.
        b'M' => Set::Iso8859(WINDOWS_1254),
        b'V' => Set::Iso8859(ISO_8859_10),
        b'Y' => Set::Iso8859(ISO_8859_13),
        b'_' => Set::Iso8859(ISO_8859_14),
        b'b' => Set::Iso8859(ISO_8859_15),
        b'f' => Set::Iso8859(ISO_8859_16),
        _ => Set::Unknown(1),
    }
}

/// The 94-character set an `ESC ( F` or `ESC ) F` designates.
fn set94(f: u8) -> Set {
    match f {
        b'B' | b'J' => Set::Ascii,
        b'I' => Set::Katakana,
        _ => Set::Unknown(1),
    }
}

/// The 94x94 set an `ESC $ ( F` or `ESC $ ) F` designates.
fn set94x94(f: u8) -> Set {
    match f {
        b'A' => Set::Double(GBK),
        b'@' | b'B' => Set::Double(EUC_JP),
        b'C' => Set::Double(EUC_KR),
        _ => Set::Unknown(2),
    }
}

/// Decodes `bytes` with `encoding`, appending to `out`.
fn push_decoded(out: &mut String, encoding: &'static Encoding, bytes: &[u8]) {
    out.push_str(&encoding.decode_without_bom_handling(bytes).0);
}

/// Appends the character(s) of `set` at `bytes[i..]` (GL or GR bytes);
/// returns the bytes taken.
fn push_char(out: &mut String, set: Set, bytes: &[u8], i: usize) -> usize {
    let b = bytes[i];
    match set {
        Set::Ascii => {
            out.push(char::from(b & 0x7f));
            1
        }
        Set::Latin1 => {
            out.push(char::from(b | 0x80));
            1
        }
        Set::Iso8859(encoding) => {
            push_decoded(out, encoding, &[b | 0x80]);
            1
        }
        Set::Katakana => {
            // 0x21..=0x5f (GL) or 0xa1..=0xdf (GR) map to U+FF61..=U+FF9F.
            let c = (b & 0x7f).wrapping_sub(0x21);
            out.push(if c <= 0x3e {
                char::from_u32(0xff61 + c as u32).unwrap_or('\u{fffd}')
            } else {
                '\u{fffd}'
            });
            1
        }
        Set::Double(encoding) => match bytes.get(i + 1) {
            Some(&second) if second & 0x7f >= 0x21 && second & 0x7f <= 0x7e => {
                push_decoded(out, encoding, &[b | 0x80, second | 0x80]);
                2
            }
            _ => {
                out.push('\u{fffd}');
                1
            }
        },
        Set::Unknown(width) => {
            out.push('\u{fffd}');
            width.min(bytes.len() - i)
        }
    }
}

/// Decodes `COMPOUND_TEXT` bytes.
pub(super) fn decode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let (mut gl, mut gr) = (Set::Ascii, Set::Latin1);
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            ESC => {
                // ESC, intermediate bytes (0x20..=0x2f), a final byte.
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                    j += 1;
                }
                let Some(&f) = bytes.get(j) else {
                    break;
                };
                i = j + 1;
                match &bytes[start..j] {
                    b"(" => gl = set94(f),
                    b")" => gr = set94(f),
                    b"-" => gr = set96(f),
                    // `ESC $ A`, `ESC $ @`, `ESC $ B`: the old forms into G0.
                    b"$" | b"$(" => gl = set94x94(f),
                    b"$)" => gr = set94x94(f),
                    b"%" if f == b'G' => {
                        // UTF-8 up to `ESC % @` (or the end).
                        let end = bytes[i..]
                            .windows(3)
                            .position(|w| w == b"\x1b%@")
                            .map_or(bytes.len(), |p| i + p);
                        out.push_str(&String::from_utf8_lossy(&bytes[i..end]));
                        i = (end + 3).min(bytes.len());
                    }
                    b"%/" => {
                        // An extended segment: `ESC % / F M L`, then M L bytes
                        // holding an encoding name, STX, and the text.
                        let (Some(&m), Some(&l)) = (bytes.get(i), bytes.get(i + 1)) else {
                            break;
                        };
                        let len = ((m & 0x7f) as usize) << 7 | (l & 0x7f) as usize;
                        let data = &bytes[(i + 2).min(bytes.len())..(i + 2 + len).min(bytes.len())];
                        i = (i + 2 + len).min(bytes.len());
                        if let Some(stx) = data.iter().position(|&c| c == 0x02) {
                            let (name, text) = (&data[..stx], &data[stx + 1..]);
                            if name.eq_ignore_ascii_case(b"utf-8") || name.eq_ignore_ascii_case(b"iso10646-1") {
                                out.push_str(&String::from_utf8_lossy(text));
                            } else if let Some(encoding) = Encoding::for_label(name) {
                                push_decoded(&mut out, encoding, text);
                            } else if !text.is_empty() {
                                out.push('\u{fffd}');
                            }
                        }
                    }
                    // Other sequences (revision, `ESC % @` alone) change nothing.
                    _ => {}
                }
            }
            CSI => {
                // Directionality (`CSI 1 ]`, `CSI 2 ]`, `CSI ]`): skipped
                // up to its final byte.
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i += 1;
            }
            b'\n' | b'\t' => {
                out.push(char::from(b));
                i += 1;
            }
            // Space is space in every 94-character set.
            b' ' => {
                out.push(' ');
                i += 1;
            }
            0x21..=0x7e => i += push_char(&mut out, gl, bytes, i),
            0xa0..=0xff => i += push_char(&mut out, gr, bytes, i),
            // Other C0 and C1 controls.
            _ => i += 1,
        }
    }
    out
}

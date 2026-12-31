//! The parts of an EDID that `--check`, output naming and colour
//! management use: the manufacturer, the monitor name, the vertical refresh
//! range, the detailed timings of the base block and of CTA-861 extensions
//! (where high-refresh modes live), the primaries and the physical size.
//! Read from sysfs, so no device is opened.

use crate::backend::kms::ModeKey;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Edid {
    /// PNP id, e.g. `ACI`.
    pub manufacturer: String,
    /// The display product name descriptor.
    pub name: Option<String>,
    /// Vertical refresh range in Hz from the range-limits descriptor.
    pub vrange: Option<(u16, u16)>,
    /// Detailed timings, the preferred one first.
    pub timings: Vec<ModeKey>,
    /// Chromaticity of red, green, blue and white as (x, y) pairs in
    /// 1024ths (bytes 25–34).
    pub chromaticity: [u16; 8],
    /// The picture's size in millimetres, as KWin reads it
    /// (`determineScreenPhysicalSizeMm`): the first base-block detailed
    /// timing whose image size has the mode's aspect ratio (within 0.1),
    /// else the basic size in centimetres (bytes 21–22) times ten.
    pub size_mm: Option<(u32, u32)>,
}

const HEADER: [u8; 8] = [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0];

pub fn parse(data: &[u8]) -> Option<Edid> {
    if data.len() < 128 || data[..8] != HEADER {
        return None;
    }
    let id = u16::from_be_bytes([data[8], data[9]]);
    let letter = |shift: u16| char::from(b'@' + ((id >> shift) & 0x1f) as u8);
    // Two low bits of each value in bytes 25–26, the high eight in 27–34.
    let low = |i: usize| (u16::from(data[25 + i / 4]) >> (6 - 2 * (i % 4))) & 3;
    let chromaticity = std::array::from_fn(|i| (u16::from(data[27 + i]) << 2) | low(i));
    let mut edid = Edid {
        manufacturer: [letter(10), letter(5), letter(0)].iter().collect(),
        chromaticity,
        ..Edid::default()
    };
    for d in data[54..126].chunks_exact(18) {
        if d[0] != 0 || d[1] != 0 {
            edid.timings.extend(timing(d));
            if edid.size_mm.is_none() {
                edid.size_mm = image_size(d);
            }
            continue;
        }
        match d[3] {
            0xfc => edid.name = Some(text(&d[5..])),
            0xfd => {
                let min = d[5] as u16 + if d[4] & 1 != 0 { 255 } else { 0 };
                let max = d[6] as u16 + if d[4] & 2 != 0 { 255 } else { 0 };
                edid.vrange = Some((min, max));
            }
            _ => {}
        }
    }
    if let Some(first) = edid.timings.first_mut() {
        first.preferred = true;
    }
    if edid.size_mm.is_none() && data[21] != 0 && data[22] != 0 {
        edid.size_mm = Some((u32::from(data[21]) * 10, u32::from(data[22]) * 10));
    }
    for block in data[128..].chunks_exact(128) {
        // CTA-861: detailed timings from byte `block[2]` up to the checksum.
        if block[0] == 0x02 && block[2] >= 4 {
            let start = block[2] as usize;
            for d in block[start.min(127)..127].chunks_exact(18) {
                match timing(d) {
                    Some(t) => edid.timings.push(t),
                    None if d[0] == 0 && d[1] == 0 => break,
                    None => {}
                }
            }
        }
    }
    Some(edid)
}

/// A detailed timing descriptor, with the refresh rounded to mHz the way
/// the kernel and Smithay compute it. Interlaced timings are skipped.
fn timing(d: &[u8]) -> Option<ModeKey> {
    let clock_khz = u16::from_le_bytes([d[0], d[1]]) as u64 * 10;
    if clock_khz == 0 || d[17] & 0x80 != 0 {
        return None;
    }
    let w = d[2] as u64 | ((d[4] as u64 & 0xf0) << 4);
    let hblank = d[3] as u64 | ((d[4] as u64 & 0x0f) << 8);
    let h = d[5] as u64 | ((d[7] as u64 & 0xf0) << 4);
    let vblank = d[6] as u64 | ((d[7] as u64 & 0x0f) << 8);
    let (htotal, vtotal) = (w + hblank, h + vblank);
    if htotal == 0 || vtotal == 0 {
        return None;
    }
    let refresh_mhz = (clock_khz * 1_000_000 / htotal + vtotal / 2) / vtotal;
    Some(ModeKey {
        w: w as i32,
        h: h as i32,
        refresh_mhz: refresh_mhz as i32,
        preferred: false,
    })
}

/// A detailed timing's image size in millimetres, if it is sane: both
/// sides non-zero and the physical aspect ratio within 0.1 of the mode's
/// (square pixels), as KWin checks it.
fn image_size(d: &[u8]) -> Option<(u32, u32)> {
    let w = u32::from(d[2]) | ((u32::from(d[4]) & 0xf0) << 4);
    let h = u32::from(d[5]) | ((u32::from(d[7]) & 0xf0) << 4);
    let wmm = u32::from(d[12]) | ((u32::from(d[14]) & 0xf0) << 4);
    let hmm = u32::from(d[13]) | ((u32::from(d[14]) & 0x0f) << 8);
    if w == 0 || h == 0 || wmm == 0 || hmm == 0 {
        return None;
    }
    let physical = f64::from(wmm) / f64::from(hmm);
    let mode = f64::from(w) / f64::from(h);
    ((physical - mode).abs() <= 0.1).then_some((wmm, hmm))
}

fn text(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|b| *b == b'\n')
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An 18-byte detailed timing descriptor.
    fn dtd(clock_10khz: u16, w: u16, hblank: u16, h: u16, vblank: u16) -> [u8; 18] {
        let mut d = [0u8; 18];
        d[0..2].copy_from_slice(&clock_10khz.to_le_bytes());
        d[2] = w as u8;
        d[3] = hblank as u8;
        d[4] = (((w >> 8) as u8) << 4) | (hblank >> 8) as u8;
        d[5] = h as u8;
        d[6] = vblank as u8;
        d[7] = (((h >> 8) as u8) << 4) | (vblank >> 8) as u8;
        d
    }

    fn descriptor(tag: u8, body: &[u8]) -> [u8; 18] {
        let mut d = [0u8; 18];
        d[3] = tag;
        d[5..5 + body.len()].copy_from_slice(body);
        d
    }

    /// A synthetic monitor: 1080p60 preferred, a 48–240 Hz range, a name,
    /// and CTA timings for 144 and 239.76 Hz.
    fn sample() -> Vec<u8> {
        let mut e = vec![0u8; 256];
        e[..8].copy_from_slice(&HEADER);
        e[8..10].copy_from_slice(&0x0469u16.to_be_bytes()); // "ACI"
        e[54..72].copy_from_slice(&dtd(14850, 1920, 280, 1080, 45));
        e[72..90].copy_from_slice(&descriptor(0xfd, &[48, 240, 255, 255, 66]));
        e[90..108].copy_from_slice(&descriptor(0xfc, b"TEST 240\n   "));
        e[108..126].copy_from_slice(&descriptor(0xff, b"0000\n"));
        e[126] = 1;
        let x = &mut e[128..256];
        x[0] = 0x02;
        x[1] = 3;
        x[2] = 4;
        x[4..22].copy_from_slice(&dtd(32508, 1920, 136, 1080, 18));
        x[22..40].copy_from_slice(&dtd(59427, 1920, 120, 1080, 135));
        e
    }

    #[test]
    fn parses_name_range_and_timings() {
        let edid = parse(&sample()).expect("valid header");
        assert_eq!(edid.manufacturer, "ACI");
        assert_eq!(edid.name.as_deref(), Some("TEST 240"));
        assert_eq!(edid.vrange, Some((48, 240)));
        let modes: Vec<(i32, i32, i32, bool)> = edid
            .timings
            .iter()
            .map(|m| (m.w, m.h, m.refresh_mhz, m.preferred))
            .collect();
        assert_eq!(
            modes,
            [
                (1920, 1080, 60_000, true),
                (1920, 1080, 144_001, false),
                (1920, 1080, 239_760, false)
            ]
        );
    }

    #[test]
    fn chromaticity_of_the_vg259qm() {
        // Bytes 25–34 of DP-3's EDID.
        let mut e = sample();
        e[25..35].copy_from_slice(&[0x08, 0x75, 0xa6, 0x57, 0x4e, 0xa3, 0x26, 0x0c, 0x50, 0x54]);
        let c = parse(&e).unwrap().chromaticity;
        assert_eq!(c, [664, 348, 314, 652, 153, 51, 321, 337]);
    }

    /// DP-3's VG259QM: the detailed timing says 544×303 mm (what KWin
    /// reports), the basic size 54×30 cm (the connector's 540×300).
    #[test]
    fn physical_size_prefers_the_detailed_timing() {
        let mut e = sample();
        e[21] = 54;
        e[22] = 30;
        // 544 = 0x220, 303 = 0x12f: low bytes, then the high nibbles.
        e[54 + 12] = 0x20;
        e[54 + 13] = 0x2f;
        e[54 + 14] = 0x21;
        assert_eq!(parse(&e).unwrap().size_mm, Some((544, 303)));
        // An image size that does not match the mode's shape is ignored.
        e[54 + 13] = 0x00;
        e[54 + 14] = 0x22;
        assert_eq!(parse(&e).unwrap().size_mm, Some((540, 300)));
        // Neither: unknown (a projector), the connector's size is used.
        e[21] = 0;
        assert_eq!(parse(&e).unwrap().size_mm, None);
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse(&[0u8; 128]), None);
        assert_eq!(parse(&HEADER), None);
    }
}

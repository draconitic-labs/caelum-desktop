//! Custom modes: an output's `custom_modes` are X modelines, the form `cvt` and
//! `xrandr --newmode` use (`"173.00 1920 2048 2248 2576 1080 1083 1088
//! 1120 -hsync +vsync"`), so a mode keeps its exact timings, as KWin keeps
//! them in `kwinoutputconfig.json`. New ones get VESA CVT timings as KWin
//! makes them with libxcvt (`libxcvt_gen_mode_info`, from X.Org's
//! `xf86CVTMode`): standard blanking (CVT 1.1) or reduced blanking
//! (CVT-RB v1), no interlace, no margins. The tests hold it to libxcvt
//! 0.1.2's output.

/// A mode's timings (DRM's `drm_mode_modeinfo` fields).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timings {
    /// kHz.
    pub clock: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    /// `DRM_MODE_FLAG_*`: ±hsync, ±vsync (the only flags kept).
    pub flags: u32,
}

/// The `DRM_MODE_FLAG_*` a modeline names.
const FLAG_NAMES: [(&str, u32); 4] = [
    ("+hsync", PHSYNC),
    ("-hsync", NHSYNC),
    ("+vsync", PVSYNC),
    ("-vsync", NVSYNC),
];

const PHSYNC: u32 = 0x1;
const NHSYNC: u32 = 0x2;
const PVSYNC: u32 = 0x4;
const NVSYNC: u32 = 0x8;

impl Timings {
    /// The refresh rate in mHz, as smithay computes a DRM mode's.
    pub fn refresh_mhz(&self) -> u32 {
        let (h, v) = (u64::from(self.htotal), u64::from(self.vtotal));
        if h == 0 || v == 0 {
            return 0;
        }
        ((u64::from(self.clock) * 1_000_000 / h + v / 2) / v) as u32
    }

    /// The X modeline: clock in MHz, the horizontal and vertical numbers,
    /// the sync flags.
    pub fn modeline(&self) -> String {
        let mut s = format!(
            "{}.{:02} {} {} {} {} {} {} {} {}",
            self.clock / 1000,
            self.clock % 1000 / 10,
            self.hdisplay,
            self.hsync_start,
            self.hsync_end,
            self.htotal,
            self.vdisplay,
            self.vsync_start,
            self.vsync_end,
            self.vtotal
        );
        for (name, bit) in FLAG_NAMES {
            if self.flags & bit != 0 {
                s.push(' ');
                s.push_str(name);
            }
        }
        s
    }

    /// Reads an X modeline, with or without the `Modeline "name"` that
    /// `cvt` prints before it. Timings that cannot be a mode are refused.
    pub fn parse(line: &str) -> Option<Timings> {
        let mut words = line.split_whitespace().peekable();
        if words.peek().is_some_and(|w| w.eq_ignore_ascii_case("modeline")) {
            words.next();
            words.next();
        }
        let clock: f64 = words.next()?.parse().ok()?;
        let mut n = [0u16; 8];
        for v in &mut n {
            *v = words.next()?.parse().ok()?;
        }
        let mut flags = 0;
        for w in words {
            flags |= FLAG_NAMES
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(w))?
                .1;
        }
        let t = Timings {
            clock: (clock * 1000.0).round() as u32,
            hdisplay: n[0],
            hsync_start: n[1],
            hsync_end: n[2],
            htotal: n[3],
            vdisplay: n[4],
            vsync_start: n[5],
            vsync_end: n[6],
            vtotal: n[7],
            flags,
        };
        t.valid().then_some(t)
    }

    /// Ordered as a mode's timings must be, with a clock.
    pub fn valid(&self) -> bool {
        self.clock > 0
            && self.hdisplay > 0
            && self.hdisplay <= self.hsync_start
            && self.hsync_start <= self.hsync_end
            && self.hsync_end <= self.htotal
            && self.vdisplay > 0
            && self.vdisplay <= self.vsync_start
            && self.vsync_start <= self.vsync_end
            && self.vsync_end <= self.vtotal
    }
}

/// CVT timings for `w`×`h` at `hz`, with reduced blanking or not.
pub fn timings(w: u32, h: u32, hz: f32, reduced: bool) -> Option<Timings> {
    // libxcvt takes the rate as a float.
    let hz = f64::from(hz);
    const H_GRANULARITY: u32 = 8;
    const MIN_V_PORCH: u32 = 3;
    const MIN_V_BPORCH: u32 = 6;
    const CLOCK_STEP: u32 = 250;
    if w < H_GRANULARITY || h == 0 || !hz.is_finite() || hz <= 0.0 || w > 8192 || h > 8192 {
        return None;
    }
    let hdisplay = w - w % H_GRANULARITY;
    let vdisplay = h;
    // The vsync width tells the aspect ratio.
    let vsync = if h.is_multiple_of(3) && h * 4 / 3 == w {
        4
    } else if h.is_multiple_of(9) && h * 16 / 9 == w {
        5
    } else if h.is_multiple_of(10) && h * 16 / 10 == w {
        6
    } else if (h.is_multiple_of(4) && h * 5 / 4 == w) || (h.is_multiple_of(9) && h * 15 / 9 == w) {
        7
    } else {
        10
    };
    let (hperiod, htotal, hsync_start, hsync_end, vtotal, vsync_start) = if !reduced {
        const MIN_VSYNC_BP: f64 = 550.0;
        const HSYNC_PERCENT: u32 = 8;
        // The blanking formula's M' and C' (M 600, C 40, K 128, J 20).
        const M_PRIME: f64 = 600.0 * 128.0 / 256.0;
        const C_PRIME: f64 = (40.0 - 20.0) * 128.0 / 256.0 + 20.0;
        let hperiod =
            (1_000_000.0 / hz - MIN_VSYNC_BP) / f64::from(vdisplay + MIN_V_PORCH);
        let mut vsync_bp = (MIN_VSYNC_BP / hperiod) as u32 + 1;
        vsync_bp = vsync_bp.max(vsync + MIN_V_PORCH);
        let vtotal = vdisplay + vsync_bp + MIN_V_PORCH;
        let blank = (C_PRIME - M_PRIME * hperiod / 1000.0).max(20.0);
        let mut hblank = (f64::from(hdisplay) * blank / (100.0 - blank)) as u32;
        hblank -= hblank % (2 * H_GRANULARITY);
        let htotal = hdisplay + hblank;
        let hsync_end = hdisplay + hblank / 2;
        let mut hsync_start = hsync_end - htotal * HSYNC_PERCENT / 100;
        hsync_start += H_GRANULARITY - hsync_start % H_GRANULARITY;
        (hperiod, htotal, hsync_start, hsync_end, vtotal, vdisplay + MIN_V_PORCH)
    } else {
        const MIN_VBLANK: f64 = 460.0;
        const H_SYNC: u32 = 32;
        const H_BLANK: u32 = 160;
        const V_FPORCH: u32 = 3;
        let hperiod = (1_000_000.0 / hz - MIN_VBLANK) / f64::from(vdisplay);
        let mut vbi = (MIN_VBLANK / hperiod) as u32 + 1;
        vbi = vbi.max(V_FPORCH + vsync + MIN_V_BPORCH);
        let hsync_end = hdisplay + H_BLANK / 2;
        (
            hperiod,
            hdisplay + H_BLANK,
            hsync_end - H_SYNC,
            hsync_end,
            vdisplay + vbi,
            vdisplay + V_FPORCH,
        )
    };
    if !hperiod.is_finite() || hperiod <= 0.0 {
        return None;
    }
    let mut clock = (f64::from(htotal) * 1000.0 / hperiod) as u32;
    clock -= clock % CLOCK_STEP;
    // X.Org's fix-up: 1366x768 keeps its width, sync moved left by one.
    let (hdisplay, hsync_start, hsync_end) = if w == 1366 && h == 768 {
        (1366, hsync_start - 1, hsync_end - 1)
    } else {
        (hdisplay, hsync_start, hsync_end)
    };
    let u = |v: u32| u16::try_from(v).ok();
    Some(Timings {
        clock,
        hdisplay: u(hdisplay)?,
        hsync_start: u(hsync_start)?,
        hsync_end: u(hsync_end)?,
        htotal: u(htotal)?,
        vdisplay: u(vdisplay)?,
        vsync_start: u(vsync_start)?,
        vsync_end: u(vsync_start + vsync)?,
        vtotal: u(vtotal)?,
        flags: if reduced { PHSYNC | NVSYNC } else { NHSYNC | PVSYNC },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// libxcvt 0.1.2 (`libxcvt_gen_mode_info`, read through ctypes):
    /// clock, h display/start/end/total, v display/start/end/total, flags.
    #[test]
    fn as_libxcvt() {
        let cases = [
            ((1920, 1080, 60.0, false), [173000, 1920, 2048, 2248, 2576, 1080, 1083, 1088, 1120, 0x6]),
            ((1920, 1080, 60.0, true), [138500, 1920, 1968, 2000, 2080, 1080, 1083, 1088, 1111, 0x9]),
            ((2560, 1440, 144.0, true), [604000, 2560, 2608, 2640, 2720, 1440, 1443, 1448, 1543, 0x9]),
            ((1280, 800, 75.0, false), [106500, 1280, 1360, 1488, 1696, 800, 803, 809, 838, 0x6]),
            ((1366, 768, 60.0, false), [84750, 1366, 1431, 1567, 1776, 768, 771, 781, 798, 0x6]),
            ((3840, 2160, 30.0, true), [262750, 3840, 3888, 3920, 4000, 2160, 2163, 2168, 2191, 0x9]),
            // Widths off the 8-pixel grid round down, but for 1366x768.
            ((1370, 768, 60.0, false), [85250, 1368, 1440, 1576, 1784, 768, 771, 781, 798, 0x6]),
            ((1366, 700, 60.0, false), [76750, 1360, 1424, 1560, 1760, 700, 703, 713, 727, 0x6]),
            ((1366, 768, 60.0, true), [72000, 1366, 1407, 1439, 1520, 768, 771, 781, 790, 0x9]),
            ((1000, 1000, 50.0, false), [67000, 1000, 1056, 1152, 1304, 1000, 1003, 1013, 1032, 0x6]),
            ((1680, 1050, 59.95, false), [146000, 1680, 1784, 1960, 2240, 1050, 1053, 1059, 1089, 0x6]),
        ];
        for ((w, h, hz, rb), want) in cases {
            let t = timings(w, h, hz, rb).unwrap();
            let got = [
                t.clock,
                u32::from(t.hdisplay),
                u32::from(t.hsync_start),
                u32::from(t.hsync_end),
                u32::from(t.htotal),
                u32::from(t.vdisplay),
                u32::from(t.vsync_start),
                u32::from(t.vsync_end),
                u32::from(t.vtotal),
                t.flags,
            ];
            assert_eq!(got, want, "{w}x{h}@{hz} reduced {rb}");
        }
        // libxcvt's vrefresh for 1920x1080@60: 59.963 Hz.
        assert_eq!(timings(1920, 1080, 60.0, false).unwrap().refresh_mhz(), 59963);
        assert!(timings(0, 1080, 60.0, false).is_none());
        assert!(timings(1920, 1080, 0.0, false).is_none());
    }

    #[test]
    fn modelines_round_trip() {
        let t = timings(1920, 1080, 60.0, false).unwrap();
        // As `cvt 1920 1080 60` prints it.
        assert_eq!(t.modeline(), "173.00 1920 2048 2248 2576 1080 1083 1088 1120 -hsync +vsync");
        assert_eq!(
            Timings::parse(r#"Modeline "1920x1080_60.00"  173.00  1920 2048 2248 2576  1080 1083 1088 1120 -hsync +vsync"#),
            Some(t)
        );
        let rb = timings(2560, 1440, 144.0, true).unwrap();
        assert_eq!(Timings::parse(&rb.modeline()), Some(rb));
        assert_eq!(rb.refresh_mhz(), 143914);
        assert!(Timings::parse("173.00 1920 2048 2248 2576 1080 1083 1088").is_none());
        assert!(Timings::parse("173.00 1920 1800 2248 2576 1080 1083 1088 1120").is_none());
        assert!(Timings::parse("173.00 1920 2048 2248 2576 1080 1083 1088 1120 +csync").is_none());
    }
}

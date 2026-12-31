//! The screen brightness keys (`brightness_up/down { step }`:
//! XF86MonBrightnessUp/Down, 5 %, and with Shift 1 %), as Plasma runs
//! them:
//!
//! - each display has a level 0..=10000 (powerdevil's
//!   `KWinDisplayBrightness`), stepped by powerdevil's `BrightnessLogic`
//!   with 100 / step steps (B1), the first display that moves giving the
//!   delta for all, with an integer tracking error (B4);
//! - the monitor gets VCP 0x10 = round(level · max / 10000) over DDC/CI
//!   ([`ddc`]), which for the user's VG259QM (max 100) is the OSD's
//!   number (B3);
//! - the OSD is plasma-workspace's: one display, a level with the
//!   "video-display-brightness" icon; several, a "label: N%" line each.
//!
//! The monitor is the source of truth: a press reads it first unless a
//! read or write in the last [`Timing::fresh`] makes the model current.
//! A writer thread, started by the first press and asleep between
//! presses, writes 50 ms after a display's first unsynced change, always
//! the latest level, and checks again after each write (B5). A failing
//! write is retried after 1, 2 and 3 s, then the display is left alone
//! until the outputs change.
//!
//! The Display page's brightness for these displays comes through the same
//! model and writer: [`provider`] registers each display with the
//! compositor, as powerdevil does with KWin, and hands its requests to
//! [`Handle::request`]; the model tells it the levels the keys set.

pub mod ddc;
pub mod provider;

use super::power::{logic_step, percent, round_div};
use crate::osd::Osd;
use caelum_config::OutputConfig;
use caelum_ipc::OutputInfo;
use ddc::Bus;
use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The level's range (`KWinDisplayBrightness::maxBrightness`).
const LEVELS: i32 = 10000;
/// MCCS "Luminance".
const BRIGHTNESS: u8 = 0x10;
const ICON: &str = "video-display-brightness";

/// The waits of the model and the writer.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// From a display's first unsynced change to its write (powerdevil's
    /// `s_initialWriteDelay`).
    pub first_write: Duration,
    /// How long a read or write keeps the model current.
    pub fresh: Duration,
    /// Retries of a failed write (powerdevil's `s_backoffRetryIntervals`).
    pub backoff: [Duration; 3],
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            first_write: Duration::from_millis(50),
            fresh: Duration::from_secs(2),
            backoff: [1, 2, 3].map(Duration::from_secs),
        }
    }
}

/// Where the displays' buses are: `/dev/i2c-*`, or mock monitors.
pub trait Buses: Send + 'static {
    /// The DDC/CI adapter of output `name`, looked up afresh.
    fn find(&mut self, name: &str) -> Option<u32>;
    fn open(&mut self, bus: u32) -> io::Result<Box<dyn Bus>>;
    /// Output `name`'s EDID (on `bus`): its EEPROM's first 128 bytes.
    fn edid(&mut self, _name: &str, bus: u32) -> Option<Vec<u8>> {
        let mut b = self.open(bus).ok()?;
        ddc::read_edid(&mut *b).ok().map(|e| e.to_vec())
    }
}

struct System;

fn open_i2c(n: u32) -> io::Result<Box<dyn Bus>> {
    Ok(Box::new(ddc::I2c::open(n)?))
}

impl Buses for System {
    fn find(&mut self, name: &str) -> Option<u32> {
        ddc::find_bus(Path::new("/sys/class/drm"), name, &mut open_i2c)
    }

    fn open(&mut self, bus: u32) -> io::Result<Box<dyn Bus>> {
        open_i2c(bus)
    }

    /// The kernel's copy (no I2C traffic).
    fn edid(&mut self, name: &str, _bus: u32) -> Option<Vec<u8>> {
        ddc::connector_edid(Path::new("/sys/class/drm"), name)
    }
}

/// Steps over the level for a key's `step` percent: 20 for 5 %, 100 for
/// 1 %.
fn steps(step: u32) -> i32 {
    (100 / step.clamp(1, 100)) as i32
}

/// The VCP value for a level.
fn vcp_of(level: i32, vmax: u16) -> u16 {
    round_div(level as i64 * vmax as i64, LEVELS as i64) as u16
}

/// The level for a VCP value.
fn level_of(value: u16, vmax: u16) -> i32 {
    (round_div(value as i64 * LEVELS as i64, vmax.max(1) as i64) as i32).min(LEVELS)
}

/// The enabled outputs as (connector, OSD label), without those the config
/// keeps DDC/CI away from (KWin's `allowDdcCi`: never even read).
pub fn screens(outputs: &[OutputInfo], config: &[OutputConfig]) -> Vec<(String, String)> {
    let allowed = |name: &str| {
        config
            .iter()
            .find(|c| c.name == name)
            .is_none_or(|c| c.allow_ddc_ci)
    };
    outputs
        .iter()
        .filter(|o| o.enabled && allowed(&o.name))
        .map(|o| {
            let label = if o.model.is_empty() {
                &o.name
            } else {
                &o.model
            };
            (o.name.clone(), label.clone())
        })
        .collect()
}

struct Display {
    name: String,
    label: String,
    bus: u32,
    edid: Vec<u8>,
    vmax: u16,
    level: i32,
    /// powerdevil's tracking error, in level units.
    err: i32,
    /// What the monitor holds, as far as we know.
    hw: u16,
    /// When to write; none when nothing is to be written.
    due: Option<Instant>,
    failures: usize,
}

struct Press {
    up: bool,
    steps: i32,
    show: Box<dyn FnOnce(Osd) + Send>,
}

/// A display's reading; the EDID only on its first.
struct Found {
    name: String,
    label: String,
    bus: u32,
    edid: Option<Vec<u8>>,
    value: u16,
    vmax: u16,
}

/// A display as the Display page gets it ([`provider`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub name: String,
    pub edid: Vec<u8>,
    pub vmax: u16,
    /// The VCP value of its level.
    pub value: u16,
}

type Listener = Box<dyn FnMut(&[Shown]) + Send>;

#[derive(Default)]
struct Model {
    /// The enabled outputs at the last press, sorted.
    outputs: Vec<(String, String)>,
    /// The displays with DDC/CI brightness, sorted by name.
    displays: Vec<Display>,
    /// Outputs already looked at, with or without DDC/CI.
    probed: Vec<String>,
    /// Presses waiting for a read.
    queued: Vec<Press>,
    /// The last read or write.
    contact: Option<Instant>,
    stop: bool,
    /// A read is wanted without a press (the outputs changed).
    probe: bool,
    /// Told the displays and levels each time they change.
    listener: Option<Listener>,
    shown: Vec<Shown>,
}

impl Model {
    /// One press (powerdevil's `adjustBrightnessStep`): the OSD, none
    /// without a display.
    fn step(&mut self, up: bool, steps: i32, first_write: Duration, now: Instant) -> Option<Osd> {
        if self.displays.is_empty() {
            return None;
        }
        let delta = self
            .displays
            .iter()
            .map(|d| logic_step(d.level, LEVELS, steps, up) - d.level)
            .find(|&delta| delta != 0)
            .unwrap_or(0);
        if delta != 0 {
            for d in &mut self.displays {
                let target = d.level + delta + d.err;
                d.level = target.clamp(0, LEVELS);
                d.err = target - d.level;
                if vcp_of(d.level, d.vmax) != d.hw && d.due.is_none() {
                    d.due = Some(now + first_write);
                }
            }
        }
        // At an end the OSD still shows (Plasma's ShowIndicator).
        self.notify();
        Some(self.osd())
    }

    /// Tells the listener the displays, if they or their levels changed.
    fn notify(&mut self) {
        let Some(listener) = &mut self.listener else {
            return;
        };
        let shown: Vec<Shown> = self
            .displays
            .iter()
            .map(|d| Shown {
                name: d.name.clone(),
                edid: d.edid.clone(),
                vmax: d.vmax,
                value: vcp_of(d.level, d.vmax),
            })
            .collect();
        if shown != self.shown {
            listener(&shown);
            self.shown = shown;
        }
    }

    /// The Display page sets display `name` to VCP `value`: its level,
    /// written as a key's would be.
    fn request(&mut self, name: &str, value: u16, first_write: Duration, now: Instant) {
        if let Some(d) = self.displays.iter_mut().find(|d| d.name == name) {
            let value = value.min(d.vmax);
            d.level = level_of(value, d.vmax);
            d.err = 0;
            if value != d.hw && d.due.is_none() {
                d.due = Some(now + first_write);
            }
        }
        self.notify();
    }

    fn osd(&self) -> Osd {
        match self.displays.as_slice() {
            [d] => Osd::level(ICON, percent(d.level, LEVELS) as u32),
            ds => {
                let lines: Vec<String> = ds
                    .iter()
                    .map(|d| format!("{}: {}%", d.label, percent(d.level, LEVELS)))
                    .collect();
                Osd::text(ICON, lines.join("\n"))
            }
        }
    }

    /// Takes in a read: outputs that went are forgotten, new displays
    /// join, and a known display whose monitor no longer holds its level
    /// is re-based on the monitor.
    fn merge(&mut self, found: Vec<Found>, probed: Vec<String>) {
        let outputs = &self.outputs;
        let present = |n: &String| outputs.iter().any(|(o, _)| o == n);
        self.displays.retain(|d| present(&d.name));
        self.probed.retain(|n| present(n));
        self.probed.extend(probed);
        for f in found {
            match self.displays.iter_mut().find(|d| d.name == f.name) {
                Some(d) => {
                    if vcp_of(d.level, f.vmax) != f.value {
                        d.level = level_of(f.value, f.vmax);
                        d.err = 0;
                    }
                    d.vmax = f.vmax;
                    d.hw = f.value;
                }
                None => self.displays.push(Display {
                    level: level_of(f.value, f.vmax),
                    name: f.name,
                    label: f.label,
                    bus: f.bus,
                    edid: f.edid.unwrap_or_default(),
                    vmax: f.vmax,
                    err: 0,
                    hw: f.value,
                    due: None,
                    failures: 0,
                }),
            }
        }
        self.displays.sort_by(|a, b| a.name.cmp(&b.name));
        self.notify();
    }

    /// The outcome of writing `sent` to display `name`.
    fn written(&mut self, name: &str, sent: u16, r: io::Result<()>, timing: &Timing) {
        let now = Instant::now();
        let Some(i) = self.displays.iter().position(|d| d.name == name) else {
            return;
        };
        let d = &mut self.displays[i];
        match r {
            Ok(()) => {
                d.hw = sent;
                d.failures = 0;
                // Presses during the write: write again (B5).
                d.due = (vcp_of(d.level, d.vmax) != sent).then_some(now);
                self.contact = Some(now);
            }
            Err(e) if d.failures < timing.backoff.len() => {
                eprintln!(
                    "caelum-shell: brightness: {name} (i2c-{}): {e}; retrying",
                    d.bus
                );
                d.due = Some(now + timing.backoff[d.failures]);
                d.failures += 1;
            }
            Err(e) => {
                eprintln!(
                    "caelum-shell: brightness: {name} (i2c-{}): {e}; giving up on it",
                    d.bus
                );
                self.displays.remove(i);
                self.notify();
            }
        }
    }
}

struct Shared {
    model: Mutex<Model>,
    wake: Condvar,
    timing: Timing,
}

fn lock(m: &Mutex<Model>) -> MutexGuard<'_, Model> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The screen brightness keys' state; the writer starts at the first
/// press (or [`Brightness::serve`]) and ends when this is dropped.
#[derive(Default)]
pub struct Brightness {
    shared: Option<Arc<Shared>>,
    serving: bool,
}

/// The model, for the Display page's requests ([`provider`]).
#[derive(Clone)]
pub struct Handle(Arc<Shared>);

impl Handle {
    /// The Display page asks display `name` for VCP `value`.
    pub fn request(&self, name: &str, value: u16) {
        let mut m = lock(&self.0.model);
        m.request(name, value, self.0.timing.first_write, Instant::now());
        drop(m);
        self.0.wake.notify_all();
    }

    /// `listener` is told the displays and levels from now on.
    pub fn listen(&self, listener: impl FnMut(&[Shown]) + Send + 'static) {
        let mut m = lock(&self.0.model);
        m.listener = Some(Box::new(listener));
        m.shown.clear();
        m.notify();
    }
}

impl Drop for Brightness {
    fn drop(&mut self) {
        if let Some(s) = &self.shared {
            lock(&s.model).stop = true;
            s.wake.notify_all();
        }
    }
}

impl Brightness {
    /// A handle on `buses` (the tests' mock monitors).
    pub fn with(buses: impl Buses, timing: Timing) -> Brightness {
        Brightness {
            shared: Some(start(Box::new(buses), timing)),
            serving: false,
        }
    }

    /// The model's handle (starting it on the system's buses).
    pub fn handle(&mut self) -> Handle {
        let s = self
            .shared
            .get_or_insert_with(|| start(Box::new(System), Timing::default()));
        Handle(s.clone())
    }

    /// Registers the displays with the compositor from now on, for its
    /// Display page ([`provider`]); only in a Caelum session.
    pub fn serve(&mut self) {
        if !self.serving {
            self.serving = provider::start(self.handle());
        }
    }

    /// The enabled outputs ([`screens`]): while serving, a change reads
    /// their displays again, so the compositor learns of new ones.
    pub fn outputs(&mut self, mut outputs: Vec<(String, String)>) {
        if !self.serving {
            return;
        }
        let s = self.handle();
        outputs.sort();
        let mut m = lock(&s.0.model);
        if m.outputs != outputs || m.contact.is_none() {
            m.outputs = outputs;
            m.probe = true;
            drop(m);
            s.0.wake.notify_all();
        }
    }

    /// A brightness key on the enabled `outputs` ([`screens`]); `show`
    /// gets the OSD, which does not come without a DDC/CI display.
    pub fn press(
        &mut self,
        mut outputs: Vec<(String, String)>,
        up: bool,
        step: u32,
        show: impl FnOnce(Osd) + Send + 'static,
    ) {
        let s = self.handle().0;
        outputs.sort();
        let steps = steps(step);
        let now = Instant::now();
        let mut m = lock(&s.model);
        let current = m.queued.is_empty()
            && m.outputs == outputs
            && m.contact
                .is_some_and(|t| now.duration_since(t) < s.timing.fresh);
        if current {
            if let Some(osd) = m.step(up, steps, s.timing.first_write, now) {
                show(osd);
            }
        } else {
            m.outputs = outputs;
            m.queued.push(Press {
                up,
                steps,
                show: Box::new(show),
            });
        }
        drop(m);
        s.wake.notify_all();
    }
}

fn start(buses: Box<dyn Buses>, timing: Timing) -> Arc<Shared> {
    let shared = Arc::new(Shared {
        model: Mutex::default(),
        wake: Condvar::new(),
        timing,
    });
    let s = shared.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("caelum-ddc".into())
        .spawn(move || run(&s, buses))
    {
        eprintln!("caelum-shell: brightness: cannot start the DDC/CI thread: {e}");
    }
    shared
}

/// Reads every output's monitor: known displays again, new outputs
/// looked up once. Returns the readings and the outputs looked up.
fn read(
    buses: &mut dyn Buses,
    outputs: &[(String, String)],
    known: &[(String, u32)],
    probed: &[String],
) -> (Vec<Found>, Vec<String>) {
    let mut found = Vec::new();
    let mut looked = Vec::new();
    for (name, label) in outputs {
        let (bus, new) = match known.iter().find(|(n, _)| n == name) {
            Some(&(_, bus)) => (bus, false),
            None if probed.contains(name) => continue,
            None => {
                looked.push(name.clone());
                let Some(bus) = buses.find(name) else {
                    continue;
                };
                (bus, true)
            }
        };
        let edid = if new { buses.edid(name, bus) } else { None };
        match buses
            .open(bus)
            .and_then(|mut b| ddc::get_vcp(&mut *b, BRIGHTNESS))
        {
            Ok((value, vmax)) if vmax > 0 => found.push(Found {
                name: name.clone(),
                label: label.clone(),
                bus,
                edid,
                value,
                vmax,
            }),
            Ok(_) => {}
            Err(e) => eprintln!("caelum-shell: brightness: {name} (i2c-{bus}): {e}"),
        }
    }
    (found, looked)
}

/// The writer: reads for queued presses, then writes due displays, one
/// at a time, without holding the model during I2C.
fn run(s: &Shared, mut buses: Box<dyn Buses>) {
    let mut m = lock(&s.model);
    loop {
        if m.stop {
            return;
        }
        if !m.queued.is_empty() || m.probe {
            m.probe = false;
            let outputs = m.outputs.clone();
            let known: Vec<(String, u32)> =
                m.displays.iter().map(|d| (d.name.clone(), d.bus)).collect();
            let probed = m.probed.clone();
            drop(m);
            let (found, looked) = read(&mut *buses, &outputs, &known, &probed);
            m = lock(&s.model);
            if m.outputs == outputs {
                m.merge(found, looked);
                let now = Instant::now();
                m.contact = Some(now);
                for p in std::mem::take(&mut m.queued) {
                    if let Some(osd) = m.step(p.up, p.steps, s.timing.first_write, now) {
                        (p.show)(osd);
                    }
                }
            }
            // (Outputs changed during the read: read again.)
            continue;
        }
        let now = Instant::now();
        let next = m
            .displays
            .iter()
            .enumerate()
            .filter_map(|(i, d)| Some((d.due?, i)))
            .min();
        match next {
            None => m = s.wake.wait(m).unwrap_or_else(|e| e.into_inner()),
            Some((due, _)) if due > now => {
                m = s
                    .wake
                    .wait_timeout(m, due - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            Some((_, i)) => {
                let d = &mut m.displays[i];
                let value = vcp_of(d.level, d.vmax);
                if value == d.hw {
                    d.due = None;
                    continue;
                }
                let (name, bus) = (d.name.clone(), d.bus);
                drop(m);
                let r = buses
                    .open(bus)
                    .and_then(|mut b| ddc::set_vcp(&mut *b, BRIGHTNESS, value));
                m = lock(&s.model);
                m.written(&name, value, r, &s.timing);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ddc::mock::{Mock, Monitor, edid};
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn outputs_with_ddc_ci_off_are_left_out() {
        let out = |name: &str, model: &str, enabled| OutputInfo {
            name: name.into(),
            model: model.into(),
            enabled,
            ..Default::default()
        };
        let outputs = [
            out("DP-3", "VG27AQ", true),
            out("HDMI-A-1", "", true),
            out("DP-1", "Off", false),
        ];
        let conf = |name: &str, allow_ddc_ci| OutputConfig {
            name: name.into(),
            allow_ddc_ci,
            ..OutputConfig::default()
        };
        let names = |s: Vec<(String, String)>| s.into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        // Not in the config, or allowed: kept; the label is the model.
        assert_eq!(
            screens(&outputs, &[]),
            [
                ("DP-3".into(), "VG27AQ".into()),
                ("HDMI-A-1".into(), "HDMI-A-1".into())
            ]
        );
        assert_eq!(
            names(screens(&outputs, &[conf("DP-3", true)])),
            ["DP-3", "HDMI-A-1"]
        );
        // KWin's allowDdcCi off: never touched.
        assert_eq!(
            names(screens(&outputs, &[conf("DP-3", false)])),
            ["HDMI-A-1"]
        );
    }

    /// powerdevil's `increasedSmall`/`decreasedSmall` at max 10000.
    fn small(v: i32, up: bool) -> i32 {
        let p = percent(v, LEVELS) as i32 + if up { 1 } else { -1 };
        (round_div(LEVELS as i64 * p.max(0) as i64, 100) as i32).min(LEVELS)
    }

    #[test]
    fn steps_are_plasmas() {
        assert_eq!((steps(5), steps(1)), (20, 100));
        // B1 on the Rust code: Small is the rule with 100 steps.
        for v in 0..=LEVELS {
            assert_eq!(
                logic_step(v, LEVELS, 100, true),
                small(v, true),
                "up from {v}"
            );
            assert_eq!(
                logic_step(v, LEVELS, 100, false),
                small(v, false),
                "down from {v}"
            );
        }
        let up = |v| logic_step(v, LEVELS, 20, true);
        let down = |v| logic_step(v, LEVELS, 20, false);
        assert_eq!(
            [down(10000), down(9700), down(9500), down(540), down(0)],
            [9500, 9500, 9000, 0, 0]
        );
        // 4.6 % shows as 5 %, so the next step is 10 %.
        assert_eq!(
            [up(0), up(460), up(9960), up(10000)],
            [500, 1000, 10000, 10000]
        );
    }

    #[test]
    fn levels_and_vcp_round_trip() {
        // B3 on the Rust code.
        for vmax in [1, 3, 50, 100, 255, 1000, 10000] {
            for c in 0..=vmax {
                assert_eq!(vcp_of(level_of(c, vmax), vmax), c, "vmax {vmax}, value {c}");
            }
        }
        for v in 0..=LEVELS {
            assert_eq!(vcp_of(v, 100) as i64, percent(v, LEVELS));
        }
    }

    fn display(name: &str, level: i32) -> Display {
        Display {
            name: name.into(),
            label: name.into(),
            bus: 0,
            edid: Vec::new(),
            vmax: 100,
            level,
            err: 0,
            hw: vcp_of(level, 100),
            due: None,
            failures: 0,
        }
    }

    #[test]
    fn displays_follow_the_first_and_come_back() {
        let mut m = Model {
            displays: vec![display("DP-1", 5000), display("DP-2", 9700)],
            ..Model::default()
        };
        let now = Instant::now();
        let osd = m.step(true, 20, Duration::ZERO, now).unwrap();
        assert_eq!([m.displays[0].level, m.displays[1].level], [5500, 10000]);
        assert_eq!(osd, Osd::text(ICON, "DP-1: 55%\nDP-2: 100%"));
        m.step(false, 20, Duration::ZERO, now);
        // B4: DP-2 returns to 97 %.
        assert_eq!([m.displays[0].level, m.displays[1].level], [5000, 9700]);
        assert!(m.displays.iter().all(|d| d.due.is_some()));
    }

    /// Mock monitors by output name.
    struct Mocks(Vec<(String, u32, Mock)>);

    impl Buses for Mocks {
        fn find(&mut self, name: &str) -> Option<u32> {
            self.0.iter().find(|(n, ..)| n == name).map(|(_, b, _)| *b)
        }

        fn open(&mut self, bus: u32) -> io::Result<Box<dyn Bus>> {
            let m = self
                .0
                .iter()
                .find(|(_, b, _)| *b == bus)
                .map(|(.., m)| m.clone());
            m.map(|m| Box::new(m) as Box<dyn Bus>)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENXIO))
        }
    }

    fn fast() -> Timing {
        Timing {
            first_write: Duration::from_millis(50),
            fresh: Duration::from_secs(10),
            backoff: [Duration::from_millis(20); 3],
        }
    }

    struct Rig {
        b: Brightness,
        dp3: Mock,
        osd: mpsc::Receiver<Osd>,
        tx: mpsc::Sender<Osd>,
    }

    impl Rig {
        fn new(value: u16, timing: Timing) -> Rig {
            let dp3 = Mock::new(Monitor::new(value, 100, edid(1, "AUS", "VG259QM")));
            let b = Brightness::with(Mocks(vec![("DP-3".into(), 13, dp3.clone())]), timing);
            let (tx, osd) = mpsc::channel();
            Rig { b, dp3, osd, tx }
        }

        fn press(&mut self, up: bool, step: u32) {
            let tx = self.tx.clone();
            let outputs = vec![("DP-3".into(), "VG259QM".into())];
            self.b
                .press(outputs, up, step, move |o| tx.send(o).unwrap());
        }

        fn osd(&self) -> Osd {
            self.osd
                .recv_timeout(Duration::from_secs(2))
                .expect("an OSD")
        }

        /// Waits until the monitor's sets are `want`.
        fn sets(&self, want: &[u16]) {
            let end = Instant::now() + Duration::from_secs(3);
            while self.dp3.get().sets != want && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(self.dp3.get().sets, want);
        }
    }

    #[test]
    fn keys_drive_the_monitor() {
        let mut r = Rig::new(100, fast());
        r.press(false, 5);
        assert_eq!(r.osd(), Osd::level(ICON, 95));
        r.sets(&[95]);
        r.press(true, 5);
        assert_eq!(r.osd(), Osd::level(ICON, 100));
        r.sets(&[95, 100]);
        // At the top: the OSD, no write.
        r.press(true, 5);
        assert_eq!(r.osd(), Osd::level(ICON, 100));
        r.press(false, 1);
        assert_eq!(r.osd(), Osd::level(ICON, 99));
        r.sets(&[95, 100, 99]);
        // One read, at the first press; no read before a write.
        assert_eq!(r.dp3.get().gets, 1);
    }

    #[test]
    fn quick_presses_make_one_write() {
        let mut r = Rig::new(100, fast());
        for _ in 0..4 {
            r.press(false, 5);
        }
        let shown: Vec<Osd> = (0..4).map(|_| r.osd()).collect();
        assert_eq!(shown, [95, 90, 85, 80].map(|p| Osd::level(ICON, p)));
        r.sets(&[80]);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(r.dp3.get().sets, [80]);
    }

    #[test]
    fn presses_during_a_write_are_written_after_it() {
        let mut r = Rig::new(100, fast());
        r.press(false, 5);
        r.osd();
        // Wait for the write to start (its 50 ms wait runs after the set).
        r.sets(&[95]);
        r.press(false, 5);
        r.press(false, 5);
        assert_eq!([r.osd(), r.osd()], [90, 85].map(|p| Osd::level(ICON, p)));
        r.sets(&[95, 85]);
    }

    #[test]
    fn an_old_model_reads_the_monitor_again() {
        let mut r = Rig::new(
            100,
            Timing {
                fresh: Duration::from_millis(100),
                ..fast()
            },
        );
        r.press(false, 5);
        r.osd();
        r.sets(&[95]);
        // The monitor's own buttons.
        r.dp3.get().value = 40;
        std::thread::sleep(Duration::from_millis(250));
        r.press(true, 5);
        assert_eq!(r.osd(), Osd::level(ICON, 45));
        r.sets(&[95, 45]);
        assert_eq!(r.dp3.get().gets, 2);
    }

    #[test]
    fn failing_writes_retry_then_stop() {
        let mut r = Rig::new(100, fast());
        // One whole set fails (all its tries), the retry lands.
        r.dp3.get().fail_sets = 4;
        r.press(false, 5);
        r.osd();
        r.sets(&[95]);
        // Every set fails: three retries, then the display is dropped.
        r.dp3.get().fail_sets = usize::MAX;
        r.press(false, 5);
        assert_eq!(r.osd(), Osd::level(ICON, 90));
        let end = Instant::now() + Duration::from_secs(5);
        while !lock(&r.b.shared.as_ref().unwrap().model)
            .displays
            .is_empty()
            && Instant::now() < end
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        r.press(false, 5);
        assert!(
            r.osd.recv_timeout(Duration::from_millis(300)).is_err(),
            "no OSD without a display"
        );
        assert_eq!(r.dp3.get().value, 95);
    }

    #[test]
    fn no_ddc_no_osd() {
        let mut b = Brightness::with(Mocks(Vec::new()), fast());
        let (tx, rx) = mpsc::channel();
        b.press(vec![("HDMI-A-1".into(), "x".into())], true, 5, move |o| {
            tx.send(o).unwrap()
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    /// The Display page ([`provider`]'s side, without Wayland): the
    /// displays come with their EDID, a request is written as a key's
    /// would be, and the keys' levels are told.
    #[test]
    fn the_display_page_shares_the_keys_model() {
        let mut r = Rig::new(40, fast());
        let h = r.b.handle();
        let (tx, told) = mpsc::channel::<Vec<Shown>>();
        h.listen(move |s| tx.send(s.to_vec()).unwrap());
        // Not serving: outputs are ignored (the tests' shells read nothing).
        r.b.outputs(vec![("DP-3".into(), "VG259QM".into())]);
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
        r.b.serving = true;
        r.b.outputs(vec![("DP-3".into(), "VG259QM".into())]);
        let dp3 = |value| Shown {
            name: "DP-3".into(),
            edid: edid(1, "AUS", "VG259QM").to_vec(),
            vmax: 100,
            value,
        };
        let next = || told.recv_timeout(Duration::from_secs(2)).expect("told");
        assert_eq!(next(), [dp3(40)]);
        // The same outputs again: no read.
        r.b.outputs(vec![("DP-3".into(), "VG259QM".into())]);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(r.dp3.get().gets, 1);
        // The page asks 70: written once, after the first-write wait.
        h.request("DP-3", 70);
        assert_eq!(next(), [dp3(70)]);
        r.sets(&[70]);
        // Above the maximum: the maximum.
        h.request("DP-3", 1000);
        assert_eq!(next(), [dp3(100)]);
        r.sets(&[70, 100]);
        // A key from there (the model is current): told, and written.
        r.press(false, 5);
        assert_eq!(r.osd(), Osd::level(ICON, 95));
        assert_eq!(next(), [dp3(95)]);
        r.sets(&[70, 100, 95]);
        // The output goes: the display goes.
        r.b.outputs(Vec::new());
        assert_eq!(next(), []);
        // An unknown name changes nothing.
        h.request("HDMI-A-1", 10);
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
    }

    /// The user's monitor, read only: `cargo test -p caelum-shell --bins
    /// real_monitor -- --ignored --nocapture`. Finds DP-3's adapter and
    /// reads VCP 0x10; nothing here can write to the monitor.
    #[test]
    #[ignore]
    fn real_monitor_read_only() {
        let mut sys = System;
        let bus = sys.find("DP-3").expect("DP-3's adapter");
        let mut b = sys.open(bus).unwrap();
        let (value, vmax) = ddc::get_vcp(&mut *b, BRIGHTNESS).unwrap();
        println!(
            "DP-3: i2c-{bus}, VCP 0x10 = {value} of {vmax}, level {}",
            level_of(value, vmax)
        );
    }
}

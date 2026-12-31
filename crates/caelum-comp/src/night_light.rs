//! Night Light, KWin's (`plugins/nightlight`, 6.8.4): the screens' colour
//! temperature follows the day, or stays at the night value.
//!
//! [`Engine`] is KWin's `NightLightManager` with its three timers made
//! deadlines: quick adjustment after a change (2 s to the target, an
//! eighth of that while previewing), the slow walk across a transition in
//! 50 K steps, and the start of the next transition. The temperature
//! becomes sRGB channel factors ([`channel_factors`]) that the colour
//! pipeline folds into each output's description (`color.rs`,
//! `Description::night_light`), as KWin 6.8's `applyNightLight`.
//!
//! The day and night times come, as KWin's, from knighttime
//! ([`Schedule`], a port of `KDarkLightSchedule`): the `org.kde.NightTime`
//! daemon's schedule (`kwin/night_light_dbus.rs`), else the one KWin last
//! kept in `kwinstaterc` (`[NightLight] State`), else a forecast of 06:00
//! and 18:00 with 30-minute transitions.

use caelum_config::{NightLight as Settings, NightLightMode as Mode};

pub const MIN_TEMPERATURE: u32 = 1000;
pub const DAY_TEMPERATURE: u32 = 6500;
const QUICK_ADJUST_MS: i64 = 2000;
const STEP: u32 = 50;
const PREVIEW_MS: i64 = 15_000;

/// The whites of a black body at 100 K steps, gamma-encoded (KWin's
/// `s_blackbodyColor`, from redshift: Ingo Thies, 2013), up to 6500 K.
const BLACKBODY: [[f64; 3]; 56] = [
    [1.00000000, 0.18172716, 0.00000000], // 1000 K
    [1.00000000, 0.25503671, 0.00000000], // 1100 K
    [1.00000000, 0.30942099, 0.00000000], // 1200 K
    [1.00000000, 0.35357379, 0.00000000], // 1300 K
    [1.00000000, 0.39091524, 0.00000000], // 1400 K
    [1.00000000, 0.42322816, 0.00000000], // 1500 K
    [1.00000000, 0.45159884, 0.00000000], // 1600 K
    [1.00000000, 0.47675916, 0.00000000], // 1700 K
    [1.00000000, 0.49923747, 0.00000000], // 1800 K
    [1.00000000, 0.51943421, 0.00000000], // 1900 K
    [1.00000000, 0.54360078, 0.08679949], // 2000 K
    [1.00000000, 0.56618736, 0.14065513], // 2100 K
    [1.00000000, 0.58734976, 0.18362641], // 2200 K
    [1.00000000, 0.60724493, 0.22137978], // 2300 K
    [1.00000000, 0.62600248, 0.25591950], // 2400 K
    [1.00000000, 0.64373109, 0.28819679], // 2500 K
    [1.00000000, 0.66052319, 0.31873863], // 2600 K
    [1.00000000, 0.67645822, 0.34786758], // 2700 K
    [1.00000000, 0.69160518, 0.37579588], // 2800 K
    [1.00000000, 0.70602449, 0.40267128], // 2900 K
    [1.00000000, 0.71976951, 0.42860152], // 3000 K
    [1.00000000, 0.73288760, 0.45366838], // 3100 K
    [1.00000000, 0.74542112, 0.47793608], // 3200 K
    [1.00000000, 0.75740814, 0.50145662], // 3300 K
    [1.00000000, 0.76888303, 0.52427322], // 3400 K
    [1.00000000, 0.77987699, 0.54642268], // 3500 K
    [1.00000000, 0.79041843, 0.56793692], // 3600 K
    [1.00000000, 0.80053332, 0.58884417], // 3700 K
    [1.00000000, 0.81024551, 0.60916971], // 3800 K
    [1.00000000, 0.81957693, 0.62893653], // 3900 K
    [1.00000000, 0.82854786, 0.64816570], // 4000 K
    [1.00000000, 0.83717703, 0.66687674], // 4100 K
    [1.00000000, 0.84548188, 0.68508786], // 4200 K
    [1.00000000, 0.85347859, 0.70281616], // 4300 K
    [1.00000000, 0.86118227, 0.72007777], // 4400 K
    [1.00000000, 0.86860704, 0.73688797], // 4500 K
    [1.00000000, 0.87576611, 0.75326132], // 4600 K
    [1.00000000, 0.88267187, 0.76921169], // 4700 K
    [1.00000000, 0.88933596, 0.78475236], // 4800 K
    [1.00000000, 0.89576933, 0.79989606], // 4900 K
    [1.00000000, 0.90198230, 0.81465502], // 5000 K
    [1.00000000, 0.90963069, 0.82838210], // 5100 K
    [1.00000000, 0.91710889, 0.84190889], // 5200 K
    [1.00000000, 0.92441842, 0.85523742], // 5300 K
    [1.00000000, 0.93156127, 0.86836903], // 5400 K
    [1.00000000, 0.93853986, 0.88130458], // 5500 K
    [1.00000000, 0.94535695, 0.89404470], // 5600 K
    [1.00000000, 0.95201559, 0.90658983], // 5700 K
    [1.00000000, 0.95851906, 0.91894041], // 5800 K
    [1.00000000, 0.96487079, 0.93109690], // 5900 K
    [1.00000000, 0.97107439, 0.94305985], // 6000 K
    [1.00000000, 0.97713351, 0.95482993], // 6100 K
    [1.00000000, 0.98305189, 0.96640795], // 6200 K
    [1.00000000, 0.98883326, 0.97779486], // 6300 K
    [1.00000000, 0.99448139, 0.98899179], // 6400 K
    [1.00000000, 1.00000000, 1.00000000], // 6500 K
];

/// KWin's `sampleColorTemperature`: linear sRGB channel factors for `t`
/// kelvin (white at 6500 K and above).
pub fn channel_factors(t: u32) -> [f64; 3] {
    if t >= DAY_TEMPERATURE {
        return [1.0; 3];
    }
    let t = t.max(MIN_TEMPERATURE);
    let i = ((t - MIN_TEMPERATURE) / 100) as usize;
    let blend = f64::from(t % 100) / 100.0;
    let (lo, hi) = (BLACKBODY[i], BLACKBODY[i + 1]);
    // Gamma 2.2 from 0 to 1 nits: the table is encoded.
    [0, 1, 2].map(|c| (lo[c] * (1.0 - blend) + hi[c] * blend).powf(2.2))
}

// ------------------------------------------------------------ local time

/// Wall-clock fields in the local time zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Local {
    year: i32,
    month: i32,
    day: i32,
    /// Milliseconds since local midnight.
    ms: i64,
}

fn local(epoch_ms: i64) -> Local {
    let secs: libc::time_t = epoch_ms.div_euclid(1000);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` and `tm` are valid for the call; localtime_r is
    // thread-safe.
    unsafe { libc::localtime_r(&secs, &mut tm) };
    Local {
        year: tm.tm_year + 1900,
        month: tm.tm_mon + 1,
        day: tm.tm_mday,
        ms: (i64::from(tm.tm_hour) * 3600 + i64::from(tm.tm_min) * 60 + i64::from(tm.tm_sec))
            * 1000
            + epoch_ms.rem_euclid(1000),
    }
}

/// The instant of local date `day` (days added to `l`'s date) at
/// `ms` after its midnight (Qt's `QDateTime(date, time)`: mktime with
/// the zone's own daylight saving).
fn at_local(l: Local, add_days: i32, ms: i64) -> i64 {
    let secs = ms.div_euclid(1000);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = l.year - 1900;
    tm.tm_mon = l.month - 1;
    tm.tm_mday = l.day + add_days;
    tm.tm_hour = (secs / 3600) as i32;
    tm.tm_min = ((secs / 60) % 60) as i32;
    tm.tm_sec = (secs % 60) as i32;
    tm.tm_isdst = -1;
    // SAFETY: `tm` is a valid, initialized struct; mktime normalizes it.
    let t: i64 = unsafe { libc::mktime(&mut tm) };
    t * 1000 + ms.rem_euclid(1000)
}

// -------------------------------------------------------------- schedule

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Morning,
    Evening,
}

/// A transition between day and night, in milliseconds since the epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transition {
    pub kind: Kind,
    pub start: i64,
    pub end: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Relation {
    Upcoming,
    InProgress,
    Passed,
}

/// Qt's `secsTo`: whole seconds, truncated.
fn secs_to(from: i64, to: i64) -> i64 {
    (to - from) / 1000
}

impl Transition {
    /// `KDarkLightTransition::test`, with its 60 s tolerance.
    fn test(&self, now: i64) -> Relation {
        const TOLERANCE: i64 = 60;
        if secs_to(now, self.start) > TOLERANCE {
            Relation::Upcoming
        } else if secs_to(now, self.end) > TOLERANCE {
            Relation::InProgress
        } else {
            Relation::Passed
        }
    }

    fn shifted_days(&self, days: i32) -> Transition {
        let shift = |t: i64| {
            let l = local(t);
            at_local(l, days, l.ms)
        };
        Transition {
            kind: self.kind,
            start: shift(self.start),
            end: shift(self.end),
        }
    }
}

/// One day: its solar noon and its two transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cycle {
    pub noon: i64,
    pub morning: Transition,
    pub evening: Transition,
}

impl Cycle {
    fn next(&self, now: i64) -> Option<Transition> {
        [self.morning, self.evening]
            .into_iter()
            .find(|t| t.test(now) == Relation::Upcoming)
    }

    fn previous(&self, now: i64) -> Option<Transition> {
        [self.evening, self.morning]
            .into_iter()
            .find(|t| t.test(now) != Relation::Upcoming)
    }

    /// `KDarkLightCycle::extrapolated`: this cycle moved to `now`'s local
    /// date, at the same local time of noon.
    fn extrapolated(&self, now: i64) -> Cycle {
        let noon = at_local(local(now), 0, local(self.noon).ms);
        let moved = |t: Transition| Transition {
            kind: t.kind,
            start: noon - (self.noon - t.start),
            end: noon - (self.noon - t.end),
        };
        Cycle {
            noon,
            morning: moved(self.morning),
            evening: moved(self.evening),
        }
    }
}

/// knighttime's `KDarkLightSchedule`: some days of transitions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schedule {
    pub cycles: Vec<Cycle>,
}

const HALF_DAY_MS: i64 = 12 * 3600 * 1000;

impl Schedule {
    /// The cycle whose noon is nearest `now` (the first on a tie).
    fn closest(&self, now: i64) -> Option<(usize, i64)> {
        let mut best: Option<(usize, i64)> = None;
        for (i, c) in self.cycles.iter().enumerate() {
            let score = (c.noon - now).abs();
            if best.is_none_or(|(_, s)| score < s) {
                best = Some((i, score));
            }
        }
        best
    }

    pub fn previous(&self, now: i64) -> Option<Transition> {
        let (i, diff) = self.closest(now)?;
        let cycle = &self.cycles[i];
        if diff <= HALF_DAY_MS {
            if let Some(t) = cycle.previous(now) {
                return Some(t);
            }
            if i > 0
                && let Some(t) = self.cycles[i - 1].previous(now)
            {
                return Some(t);
            }
        }
        let e = cycle.extrapolated(now);
        Some(e.previous(now).unwrap_or_else(|| e.evening.shifted_days(-1)))
    }

    pub fn next(&self, now: i64) -> Option<Transition> {
        let (i, diff) = self.closest(now)?;
        let cycle = &self.cycles[i];
        if diff <= HALF_DAY_MS {
            if let Some(t) = cycle.next(now) {
                return Some(t);
            }
            if let Some(t) = self.cycles.get(i + 1).and_then(|c| c.next(now)) {
                return Some(t);
            }
        }
        let e = cycle.extrapolated(now);
        Some(e.next(now).unwrap_or_else(|| e.morning.shifted_days(1)))
    }

    /// `KDarkLightSchedule::forecast` with fixed times: `morning` and
    /// `evening` (ms after local midnight) and `transition` ms, from the
    /// day before `now` for `days` days.
    pub fn forecast(now: i64, morning: i64, evening: i64, transition: i64, days: i32) -> Schedule {
        const DAY: i64 = 86_400_000;
        let daylight = if morning < evening {
            evening - morning
        } else {
            DAY - (morning - evening)
        };
        // Whole seconds, as knighttime's.
        let half = daylight / 1000 / 2 * 1000;
        let noon = (morning + half).rem_euclid(DAY);
        let today = local(now);
        let cycles = (-1..days)
            .map(|d| {
                let noon = at_local(today, d, noon);
                let (m, e) = (noon - half, noon + half);
                Cycle {
                    noon,
                    morning: Transition {
                        kind: Kind::Morning,
                        start: m,
                        end: m + transition,
                    },
                    evening: Transition {
                        kind: Kind::Evening,
                        start: e,
                        end: e + transition,
                    },
                }
            })
            .collect();
        Schedule { cycles }
    }

    /// The default forecast: 06:00 and 18:00, 30 minutes, a week.
    pub fn default_forecast(now: i64) -> Schedule {
        Schedule::forecast(now, 6 * 3_600_000, 18 * 3_600_000, 1_800_000, 7)
    }

    /// knighttime's `fromState`: base64 of a Qt data stream (big-endian):
    /// version 1, a count, and per cycle noon, then type, start and end
    /// of the morning and of the evening.
    pub fn from_state(state: &str) -> Option<Schedule> {
        let bytes = base64_decode(state.trim())?;
        let mut r = Reader(&bytes);
        if r.i32()? != 1 {
            return None;
        }
        let n = r.i32()?;
        let mut cycles = Vec::new();
        for _ in 0..n.max(0) {
            let noon = r.i64()?;
            let mut t = || -> Option<Transition> {
                let kind = match r.i32()? {
                    0 => Kind::Morning,
                    1 => Kind::Evening,
                    _ => return None,
                };
                let (start, end) = (r.i64()?, r.i64()?);
                (start != 0 && end != 0).then_some(Transition { kind, start, end })
            };
            let (morning, evening) = (t()?, t()?);
            if noon == 0 {
                return None;
            }
            cycles.push(Cycle {
                noon,
                morning,
                evening,
            });
        }
        Some(Schedule { cycles })
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_at_checked(N)?;
        self.0 = rest;
        head.try_into().ok()
    }

    fn i32(&mut self) -> Option<i32> {
        self.take().map(i32::from_be_bytes)
    }

    fn i64(&mut self) -> Option<i64> {
        self.take().map(i64::from_be_bytes)
    }
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let mut acc = 0u32;
        for &c in chunk {
            acc = acc << 6 | value(c)?;
        }
        match chunk.len() {
            4 => out.extend_from_slice(&acc.to_be_bytes()[1..]),
            3 => out.extend_from_slice(&(acc << 6).to_be_bytes()[1..3]),
            2 => out.push((acc >> 4) as u8),
            _ => return None,
        }
    }
    Some(out)
}

// ---------------------------------------------------------------- engine

/// A repeating timer: steps of [`STEP`] kelvin towards `target`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ticker {
    target: u32,
    interval: i64,
    due: i64,
}

/// KWin's `NightLightManager`, with milliseconds since the epoch for time.
#[derive(Debug)]
pub struct Engine {
    active: bool,
    mode: Mode,
    day: u32,
    night: u32,
    inhibits: u32,
    toggled: bool,
    running: bool,
    current: u32,
    target: u32,
    daylight: bool,
    previous: Option<(i64, i64)>,
    scheduled: Option<(i64, i64)>,
    schedule: Option<Schedule>,
    preview_until: Option<i64>,
    quick: Option<Ticker>,
    slow: Option<Ticker>,
    slow_start: Option<i64>,
}

impl Default for Engine {
    fn default() -> Self {
        Engine {
            active: false,
            mode: Mode::DarkLight,
            day: DAY_TEMPERATURE,
            night: 4500,
            inhibits: 0,
            toggled: false,
            running: false,
            current: DAY_TEMPERATURE,
            target: DAY_TEMPERATURE,
            daylight: true,
            previous: None,
            scheduled: None,
            schedule: None,
            preview_until: None,
            quick: None,
            slow: None,
            slow_start: None,
        }
    }
}

fn toward(from: u32, to: u32) -> u32 {
    if from < to {
        (from + STEP).min(to)
    } else {
        from.saturating_sub(STEP).max(to)
    }
}

impl Engine {
    pub fn enabled(&self) -> bool {
        self.active
    }
    pub fn inhibited(&self) -> bool {
        self.inhibits > 0
    }
    pub fn running(&self) -> bool {
        self.running
    }
    pub fn current(&self) -> u32 {
        self.current
    }
    pub fn target(&self) -> u32 {
        self.target
    }
    /// KWin's `NightLightMode`: Constant 0, DarkLight 1.
    pub fn mode(&self) -> u32 {
        match self.mode {
            Mode::Constant => 0,
            Mode::DarkLight => 1,
        }
    }
    pub fn daylight(&self) -> bool {
        self.daylight
    }
    /// `previousTransitionDateTime` (s) and `previousTransitionDuration`
    /// (ms); zeros without one.
    pub fn previous(&self) -> (u64, u32) {
        timing(self.previous)
    }
    pub fn scheduled(&self) -> (u64, u32) {
        timing(self.scheduled)
    }

    /// Whether the times come from a schedule now (active, day and night).
    pub fn wants_schedule(&self) -> bool {
        self.active && self.mode == Mode::DarkLight
    }

    /// The earliest deadline, if any timer runs.
    pub fn deadline(&self) -> Option<i64> {
        [
            self.quick.map(|t| t.due),
            self.slow.map(|t| t.due),
            self.slow_start,
            self.preview_until,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Runs the timers due at `now`.
    pub fn wake(&mut self, now: i64) {
        if self.preview_until.is_some_and(|d| d <= now) {
            self.stop_preview(now);
        }
        if let Some(mut q) = self.quick.filter(|q| q.due <= now) {
            let next = toward(self.current, q.target);
            self.current = next;
            if next == q.target {
                self.quick = None;
                self.reset_slow(now);
            } else {
                q.due = now + q.interval;
                self.quick = Some(q);
            }
        }
        if let Some(mut s) = self.slow.filter(|s| s.due <= now) {
            let target = self.target;
            let next = toward(self.current, target);
            self.current = next;
            if next == target {
                self.slow = None;
            } else {
                s.due = now + s.interval;
                self.slow = Some(s);
            }
        }
        if self.slow_start.is_some_and(|d| d <= now) {
            self.reset_slow(now);
        }
    }

    /// `readConfig` and `reconfigure`.
    pub fn configure(&mut self, s: &Settings, now: i64) {
        self.cancel();
        self.active = s.active;
        self.mode = s.mode;
        if !self.wants_schedule() {
            self.schedule = None;
        }
        let clamp = |t: u32| t.clamp(MIN_TEMPERATURE, DAY_TEMPERATURE);
        self.day = clamp(s.day_temperature);
        self.night = clamp(s.night_temperature);
        self.reset_all(now);
    }

    /// A schedule arrived (the daemon's, or a fallback).
    pub fn set_schedule(&mut self, schedule: Schedule, now: i64) {
        if self.schedule.as_ref() == Some(&schedule) {
            return;
        }
        self.schedule = Some(schedule);
        self.reset_all(now);
    }

    pub fn has_schedule(&self) -> bool {
        self.schedule.is_some()
    }

    /// `hardReset`: after an output appears or the session resumes.
    pub fn hard_reset(&mut self, now: i64) {
        self.cancel();
        self.timings(now);
        self.update_target();
        if self.active && !self.inhibited() {
            self.running = true;
            let t = self.current_target(now);
            self.current = t;
        }
        self.reset_all(now);
    }

    /// The Suspend/Resume Night Light shortcut.
    pub fn toggle(&mut self, now: i64) {
        self.toggled = !self.toggled;
        if self.toggled {
            self.inhibit(now);
        } else {
            self.uninhibit(now);
        }
    }

    pub fn inhibit(&mut self, now: i64) {
        self.inhibits += 1;
        if self.inhibits == 1 {
            self.reset_all(now);
        }
    }

    pub fn uninhibit(&mut self, now: i64) {
        self.inhibits = self.inhibits.saturating_sub(1);
        if self.inhibits == 0 {
            self.reset_all(now);
        }
    }

    pub fn preview(&mut self, t: u32, now: i64) {
        let t = t.clamp(MIN_TEMPERATURE, DAY_TEMPERATURE);
        self.reset_quick(t, now);
        self.preview_until = Some(now + PREVIEW_MS);
    }

    pub fn stop_preview(&mut self, now: i64) {
        if self.preview_until.take().is_some() {
            self.timings(now);
            self.update_target();
            let t = self.current_target(now);
            self.reset_quick(t, now);
        }
    }

    fn cancel(&mut self) {
        self.slow_start = None;
        self.slow = None;
        self.quick = None;
    }

    fn reset_all(&mut self, now: i64) {
        self.cancel();
        self.running = self.active && !self.inhibited();
        self.timings(now);
        self.update_target();
        let t = self.current_target(now);
        self.reset_quick(t, now);
    }

    fn reset_quick(&mut self, target: u32, now: i64) {
        let diff = target.abs_diff(self.current);
        if diff > STEP {
            self.cancel();
            let base = QUICK_ADJUST_MS / if self.preview_until.is_some() { 8 } else { 1 };
            let interval = (base / i64::from(diff / STEP)).max(1);
            self.quick = Some(Ticker {
                target,
                interval,
                due: now + interval,
            });
        } else {
            self.reset_slow(now);
        }
    }

    fn reset_slow(&mut self, now: i64) {
        self.slow_start = None;
        if !self.running || self.quick.is_some() || self.preview_until.is_some() {
            return;
        }
        if self.mode == Mode::Constant {
            return;
        }
        self.timings(now);
        self.update_target();
        let Some((next_start, _)) = self.scheduled else {
            return;
        };
        let diff = next_start - now;
        if diff <= 0 {
            tracing::error!("night light: error in time calculation; deactivating");
            return;
        }
        self.slow_start = Some(now + diff);
        self.slow = None;
        if self.current == self.target {
            return;
        }
        match self.previous {
            Some((_, end)) if now < end => {
                let interval = ((end - now) * i64::from(STEP)
                    / i64::from(self.target.abs_diff(self.current)))
                .max(1);
                self.slow = Some(Ticker {
                    target: self.target,
                    interval,
                    due: now + interval,
                });
            }
            _ => self.current = self.target,
        }
    }

    fn timings(&mut self, now: i64) {
        if !self.active {
            self.daylight = true;
            self.previous = None;
            self.scheduled = None;
        } else if self.mode == Mode::Constant {
            self.daylight = false;
            self.previous = None;
            self.scheduled = None;
        } else {
            let schedule = self
                .schedule
                .get_or_insert_with(|| Schedule::default_forecast(now));
            let (p, n) = (schedule.previous(now), schedule.next(now));
            let mut morning = false;
            let mut evening = false;
            for t in [p, n].into_iter().flatten() {
                if t.test(now) != Relation::Upcoming {
                    match t.kind {
                        Kind::Morning => morning = true,
                        Kind::Evening => evening = true,
                    }
                }
            }
            self.daylight = morning && !evening;
            self.previous = p.map(|t| (t.start, t.end));
            self.scheduled = n.map(|t| (t.start, t.end));
        }
    }

    fn current_target(&self, now: i64) -> u32 {
        if !self.running {
            return DAY_TEMPERATURE;
        }
        if self.mode == Mode::Constant {
            return self.night;
        }
        let (from, to) = if self.daylight {
            (self.night, self.day)
        } else {
            (self.day, self.night)
        };
        let Some((start, end)) = self.previous else {
            return to;
        };
        if now <= start {
            return from;
        }
        if now >= end {
            return to;
        }
        let progress = (now - start) as f64 / (end - start) as f64;
        // std::lerp, then the int conversion truncates.
        (f64::from(from) + progress * (f64::from(to) - f64::from(from))) as u32
    }

    fn update_target(&mut self) {
        let t = if self.mode != Mode::Constant && self.daylight {
            self.day
        } else {
            self.night
        };
        self.target = t;
    }
}

fn timing(t: Option<(i64, i64)>) -> (u64, u32) {
    t.map_or((0, 0), |(start, end)| {
        ((start / 1000).max(0) as u64, (end - start).clamp(0, i64::from(u32::MAX)) as u32)
    })
}

// ------------------------------------------------------------ event loop

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use smithay::reexports::calloop::channel::{self, Event as ChannelEvent};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::RegistrationToken;

use crate::kwin::night_light_dbus::{self, NightCall, Props};
use crate::state::State;

/// The engine in the event loop: its one timer, and the D-Bus thread's
/// channel.
#[derive(Default)]
pub struct Glue {
    pub engine: Engine,
    settings: Settings,
    timer: Option<RegistrationToken>,
    dbus: Option<async_channel::Sender<Props>>,
}

impl std::fmt::Debug for Glue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Glue").field("engine", &self.engine).finish()
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The schedule KWin kept last (`kwinstaterc`, `[NightLight] State`).
fn kept_schedule() -> Option<Schedule> {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".local/state")))?;
    let text = std::fs::read_to_string(state_home.join("kwinstaterc")).ok()?;
    let mut in_group = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_group = line == "[NightLight]";
        } else if in_group && let Some(v) = line.strip_prefix("State=") {
            return Schedule::from_state(v);
        }
    }
    None
}

/// Whether this compositor runs the session's names (as `kwin_start`).
fn own_names() -> bool {
    let caelum = std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|d| d.split(':').any(|n| n.eq_ignore_ascii_case("caelum")));
    caelum || std::env::var("CAELUM_OWN_NAMES").is_ok_and(|v| v == "1")
}

impl State {
    /// Starts Night Light with the config's settings (KWin's
    /// `NightLightManager` constructor: `readConfig`, `hardReset`), and,
    /// when this compositor runs the session and `dbus`, its D-Bus name
    /// and knighttime's schedule.
    pub fn night_light_start(&mut self, dbus: bool) {
        let now = now_ms();
        let g = &mut self.protocols.kwin.night;
        g.settings = self.config.night_light.clone();
        g.engine.configure(&g.settings, now);
        if g.engine.wants_schedule()
            && let Some(s) = kept_schedule()
        {
            g.engine.set_schedule(s, now);
        }
        g.engine.hard_reset(now);
        if dbus && own_names() {
            let (tx, rx) = channel::channel::<NightCall>();
            let inserted = self.loop_handle.insert_source(rx, |event, _, state| {
                if let ChannelEvent::Msg(call) = event {
                    state.night_light_call(call);
                }
            });
            match inserted {
                Ok(_) => {
                    let (props_tx, props_rx) = async_channel::unbounded();
                    self.protocols.kwin.night.dbus = Some(props_tx);
                    night_light_dbus::start(tx, props_rx);
                }
                Err(e) => tracing::warn!("night light calls source: {e}"),
            }
        }
        self.night_light_sync();
    }

    /// Hook: the config was reloaded (KWin's `reconfigure`).
    pub fn night_light_config_reloaded(&mut self) {
        let g = &mut self.protocols.kwin.night;
        if g.settings == self.config.night_light {
            return;
        }
        let now = now_ms();
        let wanted = g.engine.wants_schedule();
        g.settings = self.config.night_light.clone();
        g.engine.configure(&g.settings, now);
        if !wanted
            && g.engine.wants_schedule()
            && !g.engine.has_schedule()
            && let Some(s) = kept_schedule()
        {
            g.engine.set_schedule(s, now);
        }
        self.night_light_sync();
    }

    /// The Suspend/Resume Night Light shortcut.
    pub fn night_light_toggle(&mut self) {
        self.protocols.kwin.night.engine.toggle(now_ms());
        self.night_light_sync();
    }

    fn night_light_call(&mut self, call: NightCall) {
        let now = now_ms();
        let e = &mut self.protocols.kwin.night.engine;
        match call {
            NightCall::Inhibit => e.inhibit(now),
            NightCall::Uninhibit => e.uninhibit(now),
            NightCall::Preview(t) => e.preview(t, now),
            NightCall::StopPreview => e.stop_preview(now),
            NightCall::Schedule(s) => {
                if e.wants_schedule() {
                    e.set_schedule(s, now);
                }
            }
        }
        self.night_light_sync();
    }

    fn night_light_wake(&mut self) {
        self.protocols.kwin.night.timer = None;
        self.protocols.kwin.night.engine.wake(now_ms());
        self.night_light_sync();
    }

    /// After every engine call: the outputs' colour, the D-Bus
    /// properties, and the timer for the next deadline.
    fn night_light_sync(&mut self) {
        let t = self.protocols.kwin.night.engine.current();
        let outputs = self.protocols.color.set_night(Some(channel_factors(t)));
        if !outputs.is_empty() {
            tracing::debug!(kelvin = t, "night light");
        }
        for o in outputs {
            self.color_output_changed(&o);
        }
        let g = &mut self.protocols.kwin.night;
        if let Some(tx) = &g.dbus {
            let e = &g.engine;
            let _ = tx.try_send(Props {
                inhibited: e.inhibited(),
                enabled: e.enabled(),
                running: e.running(),
                current: e.current(),
                target: e.target(),
                mode: e.mode(),
                daylight: e.daylight(),
                previous: e.previous(),
                scheduled: e.scheduled(),
            });
        }
        if let Some(token) = g.timer.take() {
            self.loop_handle.remove(token);
        }
        let Some(deadline) = self.protocols.kwin.night.engine.deadline() else {
            return;
        };
        let wait = Duration::from_millis((deadline - now_ms()).max(0) as u64);
        let timer = Timer::from_deadline(Instant::now() + wait);
        match self.loop_handle.insert_source(timer, |_, _, state| {
            state.night_light_wake();
            TimeoutAction::Drop
        }) {
            Ok(token) => self.protocols.kwin.night.timer = Some(token),
            Err(e) => tracing::warn!("night light timer: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    fn settings(active: bool, mode: Mode) -> Settings {
        Settings {
            active,
            mode,
            day_temperature: 6500,
            night_temperature: 4500,
        }
    }

    /// Runs `e`'s timers until `until`, as the event loop would.
    fn run(e: &mut Engine, until: i64) {
        while let Some(d) = e.deadline().filter(|d| *d <= until) {
            e.wake(d);
        }
    }

    #[test]
    fn factors_are_kwins() {
        assert_eq!(channel_factors(6500), [1.0; 3]);
        assert_eq!(channel_factors(9000), [1.0; 3]);
        // 4500 K: row 35, gamma 2.2 (an independent computation from
        // KWin's table).
        let f = channel_factors(4500);
        assert!((f[1] - 0.733_518_985).abs() < 1e-6 && (f[2] - 0.510_838_036).abs() < 1e-6, "{f:?}");
        // Halfway between rows.
        let lo = BLACKBODY[35][1];
        let hi = BLACKBODY[36][1];
        assert!((channel_factors(4550)[1] - ((lo + hi) / 2.0).powf(2.2)).abs() < 1e-12);
    }

    #[test]
    fn state_round_trips_from_kwins_encoding() {
        // Two cycles in Qt's data stream, encoded by hand: version 1, 2
        // cycles, (noon, (0, s, e), (1, s, e)) each.
        let mut b = Vec::new();
        b.extend(1i32.to_be_bytes());
        b.extend(2i32.to_be_bytes());
        for day in 0..2i64 {
            let base = 1_766_400_000_000 + day * 86_400_000;
            b.extend((base + 43_200_000).to_be_bytes());
            b.extend(0i32.to_be_bytes());
            b.extend((base + 21_600_000).to_be_bytes());
            b.extend((base + 23_400_000).to_be_bytes());
            b.extend(1i32.to_be_bytes());
            b.extend((base + 64_800_000).to_be_bytes());
            b.extend((base + 66_600_000).to_be_bytes());
        }
        let text = base64_encode(&b);
        let s = Schedule::from_state(&text).unwrap();
        assert_eq!(s.cycles.len(), 2);
        assert_eq!(s.cycles[1].evening.kind, Kind::Evening);
        assert_eq!(s.cycles[1].evening.end, 1_766_400_000_000 + 86_400_000 + 66_600_000);
        assert!(Schedule::from_state("AAAAAg==").is_none(), "version 2");
        assert!(Schedule::from_state("!!").is_none());
    }

    fn base64_encode(b: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in b.chunks(3) {
            let n = c.iter().fold(0u32, |a, &x| a << 8 | u32::from(x)) << (8 * (3 - c.len()));
            for i in 0..4 {
                if i <= c.len() {
                    out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// A schedule of one fixed day: morning 06:00–06:30, evening
    /// 18:00–18:30, from a noon in UTC-independent milliseconds.
    fn day(noon: i64) -> Schedule {
        let t = |kind, start: i64| Transition {
            kind,
            start,
            end: start + 30 * MIN,
        };
        Schedule {
            cycles: (-1..3)
                .map(|d| {
                    let noon = noon + d * 86_400_000;
                    Cycle {
                        noon,
                        morning: t(Kind::Morning, noon - 360 * MIN),
                        evening: t(Kind::Evening, noon + 360 * MIN),
                    }
                })
                .collect(),
        }
    }

    #[test]
    fn transitions_as_knighttime() {
        let noon = 1_766_404_800_000;
        let s = day(noon);
        // Afternoon: the morning passed, the evening is next.
        let now = noon + 60 * MIN;
        assert_eq!(s.previous(now).unwrap().kind, Kind::Morning);
        assert_eq!(s.next(now).unwrap().start, noon + 360 * MIN);
        // During the evening transition: it is the previous one, and the
        // next is tomorrow's morning (from the next cycle).
        let now = noon + 370 * MIN;
        assert_eq!(s.previous(now).unwrap().kind, Kind::Evening);
        let n = s.next(now).unwrap();
        assert_eq!((n.kind, n.start), (Kind::Morning, noon + 86_400_000 - 360 * MIN));
        // 60 s tolerance: a transition starting in 30 s is under way.
        let now = noon - 360 * MIN - 30_000;
        assert_eq!(s.previous(now).unwrap().kind, Kind::Morning);
    }

    #[test]
    fn evening_walks_down_in_steps_then_holds() {
        let noon = 1_766_404_800_000;
        let mut e = Engine::default();
        e.set_schedule(day(noon), noon);
        e.configure(&settings(true, Mode::DarkLight), noon);
        run(&mut e, noon);
        assert_eq!((e.current(), e.target(), e.daylight()), (6500, 6500, true));
        // The slow-start timer fires at the evening's start; the walk
        // takes the 30 minutes in 50 K steps of 30 min / 40.
        let start = noon + 360 * MIN;
        assert_eq!(e.deadline(), Some(start));
        run(&mut e, start);
        assert_eq!((e.target(), e.daylight()), (4500, false));
        run(&mut e, start + 15 * MIN);
        let mid = e.current();
        assert!((5450..=5550).contains(&mid), "{mid}");
        run(&mut e, start + 31 * MIN);
        assert_eq!(e.current(), 4500);
        // Then nothing until the morning.
        assert_eq!(e.deadline(), Some(noon + 86_400_000 - 360 * MIN));
    }

    #[test]
    fn quick_adjust_takes_two_seconds_and_previews_an_eighth() {
        let noon = 1_766_404_800_000;
        let night = noon + 600 * MIN;
        let mut e = Engine::default();
        e.set_schedule(day(noon), night);
        e.configure(&settings(true, Mode::DarkLight), night);
        // 2000 K down at 2000 / 40 = 50 ms a step.
        assert_eq!(e.deadline(), Some(night + 50));
        run(&mut e, night + 1999);
        assert_eq!(e.current(), 4550);
        run(&mut e, night + 2000);
        assert_eq!(e.current(), 4500);
        // Inhibited: back to 6500 the same way; previews are 15 s and the
        // second one within them is eight times faster.
        e.inhibit(night + 3000);
        assert!(e.inhibited() && !e.running());
        run(&mut e, night + 6000);
        assert_eq!(e.current(), 6500);
        e.preview(2500, night + 7000);
        assert_eq!(e.deadline(), Some(night + 7000 + 25));
        e.preview(3500, night + 7001);
        assert_eq!(e.deadline(), Some(night + 7001 + 4));
        run(&mut e, night + 7001 + 14_000);
        assert_eq!(e.current(), 3500);
        // The preview ends; back to 6500 in 2 s.
        run(&mut e, night + 7001 + 15_000 + 2000);
        assert_eq!(e.current(), 6500);
        e.uninhibit(night + 30_000);
        run(&mut e, night + 40_000);
        assert_eq!(e.current(), 4500);
    }

    #[test]
    fn constant_mode_and_off() {
        let now = 1_766_404_800_000;
        let mut e = Engine::default();
        e.configure(&settings(true, Mode::Constant), now);
        run(&mut e, now + 5000);
        assert_eq!((e.current(), e.mode(), e.daylight(), e.scheduled()), (4500, 0, false, (0, 0)));
        e.configure(&settings(false, Mode::Constant), now + 6000);
        run(&mut e, now + 10_000);
        assert_eq!((e.current(), e.running(), e.enabled()), (6500, false, false));
    }

    #[test]
    fn forecast_spans_the_days_around_now() {
        let now = 1_766_404_800_000;
        let s = Schedule::default_forecast(now);
        assert_eq!(s.cycles.len(), 8);
        for c in &s.cycles {
            assert_eq!(c.evening.start - c.morning.start, 12 * 3_600_000);
            assert_eq!(c.morning.end - c.morning.start, 30 * MIN);
            assert_eq!(local(c.morning.start).ms, 6 * 3_600_000);
        }
        assert!(s.previous(now).is_some() && s.next(now).is_some());
    }
}

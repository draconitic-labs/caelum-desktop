//! The shell's one sensor sampler.
//!
//! Widgets declare a [`Need`]: which sensors and how often. The hub reads
//! each source at most once per wakeup, on ticks aligned to the wall clock,
//! so widgets with periods that divide one another wake the shell together
//! (`aligned_ticks_share_base`, `chain_union_is_one_progression`). Counters
//! that are turned into rates (CPU time, network bytes) keep one baseline
//! per period, so a 1 s graph and a 2 s graph each see their own interval.
//! The hub runs only while the panel is mapped and the session unlocked;
//! [`SensorHub::start`] takes fresh baselines, so the first values after a
//! pause describe the time since resuming, not the pause.

pub mod gpu;
pub mod hwmon;
pub mod proc;
pub mod schedule;

use proc::{CpuTime, Memory, NetBytes, ProcFile};
use std::path::Path;
use std::rc::Rc;

/// Which sensors a widget reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Sensors(pub u8);

impl Sensors {
    pub const NONE: Sensors = Sensors(0);
    /// `/proc/stat`: whole-machine and per-core usage.
    pub const CPU: Sensors = Sensors(1);
    /// `/proc/meminfo`.
    pub const MEMORY: Sensors = Sensors(2);
    /// `/proc/net/dev`: download and upload rates.
    pub const NETWORK: Sensors = Sensors(4);
    /// hwmon temperatures (CPU summary and every input).
    pub const TEMPS: Sensors = Sensors(8);
    /// GPU temperature and usage ([`gpu`]).
    pub const GPU: Sensors = Sensors(16);

    pub fn contains(self, other: Sensors) -> bool {
        self.0 & other.0 == other.0
    }

    /// The sensors behind KDE sensor ids such as `cpu/all/usage`,
    /// `memory/physical/used` or `gpu/gpu0/temperature`.
    pub fn for_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> Sensors {
        let mut s = Sensors::NONE;
        for id in ids {
            s = s | match id.split('/').next() {
                Some("cpu") if id.ends_with("Temperature") => Sensors::TEMPS,
                Some("cpu") => Sensors::CPU,
                Some("memory") => Sensors::MEMORY,
                Some("network") => Sensors::NETWORK,
                Some("gpu") => Sensors::GPU,
                _ => Sensors::NONE,
            };
        }
        s
    }
}

impl std::ops::BitOr for Sensors {
    type Output = Sensors;
    fn bitor(self, o: Sensors) -> Sensors {
        Sensors(self.0 | o.0)
    }
}

/// The GPUs behind KDE sensor ids: bit N for each `gpu/gpuN/...` id
/// (`gpu0` to `gpu7`).
pub fn gpu_mask<'a>(ids: impl IntoIterator<Item = &'a str>) -> u8 {
    ids.into_iter()
        .filter_map(|id| {
            id.strip_prefix("gpu/gpu")?
                .split('/')
                .next()?
                .parse::<u8>()
                .ok()
        })
        .filter(|&n| n < 8)
        .fold(0, |m, n| m | 1 << n)
}

/// What a widget asks of the hub: these sensors, every `period_ms`
/// milliseconds of the wall clock. A clock asks for no sensors and a period
/// of 60 000 to be woken on each minute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Need {
    pub sensors: Sensors,
    pub period_ms: u64,
    /// Which GPUs [`Sensors::GPU`] reads: bit N is `gpuN`. Only these are
    /// opened, so asking for `gpu0` does not wake a second GPU.
    pub gpus: u8,
}

impl Need {
    pub fn every(period_ms: u64) -> Need {
        Need {
            sensors: Sensors::NONE,
            period_ms,
            gpus: 0,
        }
    }
    pub fn with(mut self, sensors: Sensors) -> Need {
        self.sensors = self.sensors | sensors;
        self
    }
    /// The sensors and GPUs behind these KDE sensor ids
    /// ([`Sensors::for_ids`], [`gpu_mask`]).
    pub fn with_ids<'a>(mut self, ids: impl IntoIterator<Item = &'a str> + Clone) -> Need {
        self.sensors = self.sensors | Sensors::for_ids(ids.clone());
        self.gpus |= gpu_mask(ids);
        self
    }
}

/// The readings for one period's tick.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// The tick's time, wall-clock milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The period this snapshot's rates are measured over.
    pub period_ms: u64,
    /// Percent busy since the last tick of this period: the whole machine
    /// first, then each core in order. Empty without [`Sensors::CPU`].
    pub cpu: Vec<f32>,
    pub memory: Memory,
    /// Bytes per second over every interface but loopback.
    pub download: f64,
    pub upload: f64,
    /// The CPU chips' temperature inputs ([`hwmon`]).
    pub temps: Vec<hwmon::Temp>,
    /// Average, lowest and highest CPU temperature (°C).
    pub cpu_temp: Option<(f32, f32, f32)>,
    /// Indexed by `gpuN`; GPUs no widget asked for read as empty samples.
    pub gpus: Vec<gpu::GpuSample>,
}

impl Snapshot {
    /// A value by its KDE sensor id. Percentages are 0–100, memory in bytes,
    /// rates in bytes per second, temperatures in °C. `None` when the id is
    /// unknown or its sensor was not asked for.
    pub fn get(&self, id: &str) -> Option<f64> {
        let mut parts = id.split('/');
        let (a, b, c) = (parts.next()?, parts.next()?, parts.next()?);
        let pct = |used: u64, total: u64| (total > 0).then(|| used as f64 * 100.0 / total as f64);
        let m = &self.memory;
        let have_mem = m.total > 0;
        match (a, b, c) {
            ("cpu", "all", "usage") => self.cpu.first().map(|&v| v as f64),
            ("cpu", core, "usage") => self
                .cpu
                .get(core.strip_prefix("cpu")?.parse::<usize>().ok()? + 1)
                .map(|&v| v as f64),
            ("cpu", "all", "averageTemperature") => self.cpu_temp.map(|t| t.0 as f64),
            ("cpu", "all", "minimumTemperature") => self.cpu_temp.map(|t| t.1 as f64),
            ("cpu", "all", "maximumTemperature") => self.cpu_temp.map(|t| t.2 as f64),
            ("memory", "physical", key) if have_mem => match key {
                "total" => Some(m.total as f64),
                "used" => Some(m.used() as f64),
                "free" => Some(m.free as f64),
                "available" => Some(m.available as f64),
                "buffer" => Some(m.buffers as f64),
                "cache" => Some(m.cached as f64),
                "usedPercent" => pct(m.used(), m.total),
                "freePercent" => pct(m.available, m.total),
                _ => None,
            },
            ("memory", "swap", key) if have_mem => match key {
                "total" => Some(m.swap_total as f64),
                "used" => Some(m.swap_used() as f64),
                "free" => Some(m.swap_free as f64),
                "usedPercent" => pct(m.swap_used(), m.swap_total),
                _ => None,
            },
            ("network", "all", "download") => Some(self.download),
            ("network", "all", "upload") => Some(self.upload),
            ("gpu", g, key) => {
                let s = self
                    .gpus
                    .get(g.strip_prefix("gpu")?.parse::<usize>().ok()?)?;
                match key {
                    "temperature" => s.temperature.map(f64::from),
                    "usage" => s.usage.map(f64::from),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Every value an id names; `cpu/cpu.*/usage` (KDE's pattern for all
    /// cores) gives one per core, any other id at most one.
    pub fn values(&self, id: &str) -> Vec<f64> {
        if id == "cpu/cpu.*/usage" {
            return self.cpu.iter().skip(1).map(|&v| v as f64).collect();
        }
        self.get(id).into_iter().collect()
    }
}

/// Counter readings that rates are computed between.
#[derive(Clone, Debug, Default)]
struct Counters {
    at_ms: u64,
    cpu: Vec<CpuTime>,
    net: NetBytes,
}

struct Period {
    ms: u64,
    sensors: Sensors,
    gpus: u8,
    base: Counters,
}

/// The open sources, only those some widget needs.
#[derive(Default)]
struct Sources {
    stat: Option<ProcFile>,
    meminfo: Option<ProcFile>,
    netdev: Option<ProcFile>,
    hwmon: Option<hwmon::Hwmon>,
    gpu: Option<gpu::Gpu>,
}

impl Sources {
    fn open(root: &Path, s: Sensors, gpus: u8) -> Sources {
        let open = |want: Sensors, rel: &str| {
            if s.contains(want) {
                ProcFile::open(root.join(rel)).ok()
            } else {
                None
            }
        };
        Sources {
            stat: open(Sensors::CPU, "proc/stat"),
            meminfo: open(Sensors::MEMORY, "proc/meminfo"),
            netdev: open(Sensors::NETWORK, "proc/net/dev"),
            hwmon: s
                .contains(Sensors::TEMPS)
                .then(|| hwmon::Hwmon::scan(&root.join("sys/class/hwmon"))),
            gpu: s
                .contains(Sensors::GPU)
                .then(|| gpu::Gpu::open(&root.join("sys/class/drm"), gpus)),
        }
    }

    /// Reads the counters in `s`, once.
    fn counters(&mut self, s: Sensors, at_ms: u64) -> Counters {
        let mut c = Counters {
            at_ms,
            ..Counters::default()
        };
        if s.contains(Sensors::CPU)
            && let Some(text) = self.stat.as_mut().and_then(|f| f.read().ok())
        {
            proc::parse_stat(text, &mut c.cpu);
        }
        if s.contains(Sensors::NETWORK)
            && let Some(text) = self.netdev.as_mut().and_then(|f| f.read().ok())
        {
            c.net = proc::parse_net_dev(text);
        }
        c
    }
}

/// Rates over `since..now` and instantaneous readings, as one snapshot.
fn rates(since: &Counters, now: &Counters, period_ms: u64, sensors: Sensors) -> Snapshot {
    let mut s = Snapshot {
        at_ms: now.at_ms,
        period_ms,
        ..Snapshot::default()
    };
    if sensors.contains(Sensors::CPU) {
        s.cpu = now
            .cpu
            .iter()
            .enumerate()
            .map(|(i, c)| c.usage_since(since.cpu.get(i).copied().unwrap_or_default()))
            .collect();
    }
    let secs = now.at_ms.saturating_sub(since.at_ms) as f64 / 1000.0;
    if sensors.contains(Sensors::NETWORK) && secs > 0.0 {
        s.download = now.net.rx.saturating_sub(since.net.rx) as f64 / secs;
        s.upload = now.net.tx.saturating_sub(since.net.tx) as f64 / secs;
    }
    s
}

/// The shared sampler. Lives on the UI thread; reading a few small kernel
/// files costs microseconds, far less than handing them across threads.
pub struct SensorHub {
    root: std::path::PathBuf,
    sources: Option<Sources>,
    periods: Vec<Period>,
    last_ms: u64,
    running: bool,
}

impl SensorHub {
    /// A hub for these needs, reading the real `/proc` and `/sys`.
    pub fn new(needs: impl IntoIterator<Item = Need>) -> SensorHub {
        SensorHub::with_root("/", needs)
    }

    /// A hub reading `proc/` and `sys/` under `root` (for tests).
    pub fn with_root(
        root: impl Into<std::path::PathBuf>,
        needs: impl IntoIterator<Item = Need>,
    ) -> SensorHub {
        let mut periods: Vec<Period> = Vec::new();
        for n in needs.into_iter().filter(|n| n.period_ms > 0) {
            match periods.iter_mut().find(|p| p.ms == n.period_ms) {
                Some(p) => {
                    p.sensors = p.sensors | n.sensors;
                    p.gpus |= n.gpus;
                }
                None => periods.push(Period {
                    ms: n.period_ms,
                    sensors: n.sensors,
                    gpus: n.gpus,
                    base: Counters::default(),
                }),
            }
        }
        periods.sort_by_key(|p| p.ms);
        SensorHub {
            root: root.into(),
            sources: None,
            periods,
            last_ms: 0,
            running: false,
        }
    }

    fn all_sensors(&self) -> Sensors {
        self.periods
            .iter()
            .fold(Sensors::NONE, |a, p| a | p.sensors)
    }

    pub fn running(&self) -> bool {
        self.running
    }

    /// Starts (or resumes) sampling at `now_ms`, with fresh baselines.
    pub fn start(&mut self, now_ms: u64) {
        let all = self.all_sensors();
        let gpus = self.periods.iter().fold(0, |m, p| m | p.gpus);
        let sources = self
            .sources
            .get_or_insert_with(|| Sources::open(&self.root, all, gpus));
        let base = sources.counters(all, now_ms);
        for p in &mut self.periods {
            p.base = base.clone();
        }
        self.last_ms = now_ms;
        self.running = true;
    }

    /// Stops sampling until the next [`SensorHub::start`].
    pub fn stop(&mut self) {
        self.running = false;
    }

    /// When the next tick is due, if the hub is running and anything needs one.
    pub fn next_due(&self, now_ms: u64) -> Option<u64> {
        if !self.running {
            return None;
        }
        self.periods
            .iter()
            .map(|p| schedule::next_due(p.ms, now_ms))
            .min()
    }

    /// Samples for every period with a tick in `(last, now]`, reading each
    /// source once, and returns one snapshot per such period. An early
    /// wakeup returns nothing; a late one still catches every period it
    /// passed (`tick_in_span_iff`).
    pub fn tick(&mut self, now_ms: u64) -> Vec<Rc<Snapshot>> {
        if !self.running || now_ms <= self.last_ms {
            return Vec::new();
        }
        let last = self.last_ms;
        let mut due_any = false;
        let due = self
            .periods
            .iter()
            .filter(|p| schedule::due_in(p.ms, last, now_ms))
            .fold(Sensors::NONE, |a, p| {
                due_any = true;
                a | p.sensors
            });
        if !due_any {
            return Vec::new();
        }
        let Some(sources) = self.sources.as_mut() else {
            return Vec::new();
        };
        let now = sources.counters(due, now_ms);
        let memory = if due.contains(Sensors::MEMORY) {
            sources
                .meminfo
                .as_mut()
                .and_then(|f| f.read().ok())
                .map(proc::parse_meminfo)
                .unwrap_or_default()
        } else {
            Memory::default()
        };
        let temps = if due.contains(Sensors::TEMPS) {
            sources.hwmon.as_mut().map(|h| h.read()).unwrap_or_default()
        } else {
            Vec::new()
        };
        let gpus = if due.contains(Sensors::GPU) {
            sources.gpu.as_mut().map(|g| g.sample()).unwrap_or_default()
        } else {
            Vec::new()
        };
        let cpu_temp = hwmon::cpu_summary(&temps);
        let mut out = Vec::new();
        for p in self
            .periods
            .iter_mut()
            .filter(|p| schedule::due_in(p.ms, last, now_ms))
        {
            let mut s = rates(&p.base, &now, p.ms, p.sensors);
            if p.sensors.contains(Sensors::MEMORY) {
                s.memory = memory;
            }
            if p.sensors.contains(Sensors::TEMPS) {
                s.temps.clone_from(&temps);
                s.cpu_temp = cpu_temp;
            }
            if p.sensors.contains(Sensors::GPU) {
                s.gpus.clone_from(&gpus);
            }
            // Only the counters this period reads move its baseline.
            if p.sensors.contains(Sensors::CPU) {
                p.base.cpu.clone_from(&now.cpu);
            }
            if p.sensors.contains(Sensors::NETWORK) {
                p.base.net = now.net;
            }
            p.base.at_ms = now_ms;
            out.push(Rc::new(s));
        }
        self.last_ms = now_ms;
        out
    }
}

/// A fresh directory for one test's fake `/sys` tree, under `~/.cache`
/// (scratch files never go to `/tmp` on this machine).
#[cfg(test)]
pub(crate) fn scratch_dir(name: &str) -> std::path::PathBuf {
    let home = std::env::var_os("HOME").expect("HOME is set");
    let dir = std::path::Path::new(&home)
        .join(".cache/caelum-shell-tests")
        .join(format!("{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_name_their_sensors() {
        let s = Sensors::for_ids([
            "cpu/cpu.*/usage",
            "memory/physical/used",
            "cpu/all/maximumTemperature",
            "gpu/gpu0/temperature",
        ]);
        assert_eq!(
            s,
            Sensors::CPU | Sensors::MEMORY | Sensors::TEMPS | Sensors::GPU
        );
        assert_eq!(Sensors::for_ids(["network/all/download"]), Sensors::NETWORK);
    }

    #[test]
    fn gpu_ids_name_their_gpus() {
        assert_eq!(gpu_mask(["gpu/gpu0/temperature", "cpu/all/usage"]), 0b1);
        assert_eq!(gpu_mask(["gpu/gpu2/usage", "gpu/gpu0/temperature"]), 0b101);
        assert_eq!(gpu_mask(["gpu/all/usage", "gpu/gpu9/temperature"]), 0);
        let n = Need::every(1000).with_ids(["cpu/all/averageTemperature", "gpu/gpu0/temperature"]);
        assert_eq!(n.sensors, Sensors::TEMPS | Sensors::GPU);
        assert_eq!(n.gpus, 1);
    }

    #[test]
    fn rates_are_per_period_interval() {
        let a = Counters {
            at_ms: 1000,
            cpu: vec![
                CpuTime {
                    busy: 10,
                    total: 100,
                },
                CpuTime { busy: 5, total: 50 },
            ],
            net: NetBytes { rx: 1000, tx: 0 },
        };
        let b = Counters {
            at_ms: 3000,
            cpu: vec![
                CpuTime {
                    busy: 60,
                    total: 300,
                },
                CpuTime {
                    busy: 5,
                    total: 150,
                },
            ],
            net: NetBytes { rx: 5000, tx: 200 },
        };
        let s = rates(&a, &b, 2000, Sensors::CPU | Sensors::NETWORK);
        assert_eq!(s.cpu, vec![25.0, 0.0]);
        assert_eq!((s.download, s.upload), (2000.0, 100.0));
        assert_eq!(s.get("cpu/all/usage"), Some(25.0));
        assert_eq!(s.get("cpu/cpu0/usage"), Some(0.0));
        assert_eq!(s.values("cpu/cpu.*/usage"), vec![0.0]);
        assert_eq!(s.get("network/all/download"), Some(2000.0));
        assert_eq!(
            s.get("memory/physical/used"),
            None,
            "memory was not asked for"
        );
    }

    #[test]
    fn memory_ids_follow_kde() {
        let s = Snapshot {
            memory: Memory {
                total: 1000,
                available: 250,
                ..Memory::default()
            },
            ..Snapshot::default()
        };
        assert_eq!(s.get("memory/physical/used"), Some(750.0));
        assert_eq!(s.get("memory/physical/usedPercent"), Some(75.0));
        assert_eq!(s.get("memory/physical/total"), Some(1000.0));
        assert_eq!(s.get("bogus"), None);
    }

    #[test]
    fn periods_share_wakeups_and_keep_their_own_baselines() {
        let mut hub = SensorHub::new([
            Need::every(1000).with(Sensors::CPU),
            Need::every(2000).with(Sensors::CPU | Sensors::MEMORY),
            Need::every(60_000),
        ]);
        assert_eq!(hub.next_due(10_500), None, "not running before start");
        hub.start(10_500);
        assert_eq!(hub.next_due(10_500), Some(11_000));
        assert!(
            hub.tick(10_900).is_empty(),
            "an early wakeup samples nothing"
        );
        let a = hub.tick(11_000);
        assert_eq!(
            a.iter().map(|s| s.period_ms).collect::<Vec<_>>(),
            vec![1000]
        );
        assert!(!a[0].cpu.is_empty() && a[0].memory.total == 0);
        let b = hub.tick(12_000);
        assert_eq!(
            b.iter().map(|s| s.period_ms).collect::<Vec<_>>(),
            vec![1000, 2000]
        );
        assert!(b[1].memory.total > 0);
        // A late wakeup past several ticks yields each period once.
        let c = hub.tick(60_050);
        assert_eq!(
            c.iter().map(|s| s.period_ms).collect::<Vec<_>>(),
            vec![1000, 2000, 60_000]
        );
        assert_eq!(hub.next_due(60_050), Some(61_000));
        hub.stop();
        assert!(hub.tick(61_000).is_empty());
        assert_eq!(hub.next_due(61_000), None);
    }
}

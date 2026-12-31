//! GPU sensors (`gpu/gpuN/temperature`).
//!
//! GPUs are numbered as KDE's ksystemstats numbers them: the DRM cards
//! (`/sys/class/drm/cardN`, not their connectors) sorted by device path.
//! On the user's machine that makes `gpu0` the RTX 5060 Ti
//! (`0000:01:00.0`), `gpu1` the Intel iGPU and `gpu2` the RTX 4060.
//!
//! Only the GPUs a widget asks for are opened ([`Need::gpus`](super::Need)).
//! NVIDIA's driver has no hwmon node. An NVIDIA GPU is read from the
//! telemetry page the driver shares with user space ([`rusd`]): no library,
//! one 4 KB page, two loads per reading. That is where NVML reads the
//! temperature too; NVML is the fallback, for a driver without the page or
//! with a layout [`rusd`] does not know.
//!
//! NVML is loaded at run time with `dlopen` (a system library used through
//! its interface), only when the page cannot be read. NVML's init is
//! lazy (`nvmlInit_v2` semantics); the device is looked up by its PCI
//! address. `NVML_INIT_FLAG_NO_ATTACH` was tried and makes that lookup fail
//! (`NVML_ERROR_NOT_FOUND`). Measured cost of loading NVML 620.85.02: about
//! 10 ms, one idle thread, and 26 MB resident (it loads `libcuda` and keeps
//! a 20 MB private mapping); a reading then takes about 0.1 µs. Other GPUs (amdgpu, xe, …) are read from
//! their own `device/hwmon/*/temp1_input`.
//!
//! Usage (`gpu/gpuN/usage`) is not read; no widget of the user's asks
//! for it.

use super::proc::ProcFile;
use std::path::{Path, PathBuf};

#[cfg_attr(target_os = "wasi", path = "../web/rusd.rs")]
mod rusd;

/// One GPU's readings; `None` where the device does not report a value
/// or was not asked for.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuSample {
    pub temperature: Option<f32>,
    /// Percent busy (not read yet; always `None`).
    pub usage: Option<f32>,
}

/// A DRM card as KDE numbers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    /// The card's resolved sysfs path, which orders the cards.
    pub path: PathBuf,
    /// PCI vendor id (`0x10de` NVIDIA, `0x1002` AMD, `0x8086` Intel).
    pub vendor: u16,
    /// PCI address (`0000:01:00.0`), the device directory's name.
    pub pci: String,
}

/// The DRM cards under `drm` (normally `/sys/class/drm`), in KDE's `gpuN`
/// order.
pub fn cards(drm: &Path) -> Vec<Card> {
    let mut cards: Vec<Card> = std::fs::read_dir(drm)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|e| {
            let path = std::fs::canonicalize(e.path()).ok()?;
            let device = std::fs::canonicalize(e.path().join("device")).ok()?;
            let vendor = std::fs::read_to_string(device.join("vendor")).ok()?;
            let vendor = u16::from_str_radix(vendor.trim().trim_start_matches("0x"), 16).ok()?;
            let pci = device.file_name()?.to_string_lossy().into_owned();
            Some(Card { path, vendor, pci })
        })
        .collect();
    cards.sort_by(|a, b| a.path.cmp(&b.path));
    cards
}

const NVIDIA: u16 = 0x10de;

enum Reader {
    /// The driver's shared page, and the PCI address for the NVML fallback.
    Rusd(rusd::Device, String),
    Nvidia(nvml::Device),
    Hwmon(ProcFile),
}

/// The requested GPUs' readers, indexed by `gpuN`.
#[derive(Default)]
pub struct Gpu {
    readers: Vec<Option<Reader>>,
    /// Loaded only for an NVIDIA GPU whose shared page cannot be read; kept
    /// alive while any NVML reader exists; shut down on drop.
    nvml: Option<nvml::Nvml>,
}

impl Gpu {
    /// Opens a reader for each GPU whose bit is set in `mask` (bit N is
    /// `gpuN`), from the cards under `drm`.
    pub fn open(drm: &Path, mask: u8) -> Gpu {
        let mut gpu = Gpu::default();
        if mask == 0 {
            return gpu;
        }
        let last = 8 - mask.leading_zeros() as usize;
        for (i, card) in cards(drm).into_iter().enumerate().take(last) {
            if mask & (1 << i) == 0 {
                gpu.readers.resize_with(i + 1, || None);
                continue;
            }
            let reader = if card.vendor == NVIDIA {
                match rusd::Device::open(&card.pci) {
                    Some(d) => Some(Reader::Rusd(d, card.pci)),
                    None => gpu.nvidia(&card.pci),
                }
            } else {
                hwmon_temp(&card.path.join("device/hwmon")).map(Reader::Hwmon)
            };
            gpu.readers.resize_with(i, || None);
            gpu.readers.push(reader);
        }
        gpu
    }

    /// An NVML reader for the NVIDIA GPU at `pci`, loading NVML first.
    fn nvidia(&mut self, pci: &str) -> Option<Reader> {
        if self.nvml.is_none() {
            self.nvml = nvml::Nvml::load();
        }
        self.nvml
            .as_ref()
            .and_then(|n| n.device(pci))
            .map(Reader::Nvidia)
    }

    /// Each GPU's readings now, in `gpuN` order; GPUs that were not asked
    /// for read as empty samples.
    pub fn sample(&mut self) -> Vec<GpuSample> {
        let mut samples = Vec::with_capacity(self.readers.len());
        for i in 0..self.readers.len() {
            let mut fallback = None;
            let temperature = match &mut self.readers[i] {
                Some(Reader::Rusd(d, pci)) => match d.read() {
                    rusd::Reading::Celsius(c) => Some(c),
                    rusd::Reading::NotNow => None,
                    rusd::Reading::GiveUp => {
                        fallback = Some(std::mem::take(pci));
                        None
                    }
                },
                Some(Reader::Nvidia(d)) => self.nvml.as_ref().and_then(|n| n.temperature(d)),
                Some(Reader::Hwmon(f)) => f
                    .read()
                    .ok()
                    .and_then(|t| t.trim().parse::<f32>().ok())
                    .map(|m| m / 1000.0),
                None => None,
            };
            if let Some(pci) = fallback {
                self.readers[i] = self.nvidia(&pci);
            }
            samples.push(GpuSample {
                temperature,
                usage: None,
            });
        }
        samples
    }
}

/// The first `temp1_input` under a device's hwmon directory.
fn hwmon_temp(dir: &Path) -> Option<ProcFile> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs.iter()
        .find_map(|d| ProcFile::open(d.join("temp1_input")).ok())
}

/// The few NVML entry points the shell uses, loaded with `dlopen`.
mod nvml {
    use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};

    #[cfg(target_os = "wasi")]
    unsafe fn dlopen(_: *const c_char, _: c_int) -> *mut c_void {
        std::ptr::null_mut()
    }
    #[cfg(target_os = "wasi")]
    unsafe fn dlsym(_: *mut c_void, _: *const c_char) -> *mut c_void {
        std::ptr::null_mut()
    }
    #[cfg(not(target_os = "wasi"))]
    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    const RTLD_NOW: c_int = 2;

    const SUCCESS: c_int = 0;
    /// `NVML_TEMPERATURE_GPU`: the GPU die.
    const TEMPERATURE_GPU: c_int = 0;

    /// `nvmlTemperature_v1_t`.
    #[repr(C)]
    struct TemperatureV1 {
        version: c_uint,
        sensor_type: c_int,
        temperature: c_int,
    }
    /// `NVML_STRUCT_VERSION(Temperature, 1)`: the size, with the version in
    /// the top byte.
    const TEMPERATURE_V1: c_uint = std::mem::size_of::<TemperatureV1>() as c_uint | (1 << 24);

    type InitWithFlags = unsafe extern "C" fn(c_uint) -> c_int;
    type Shutdown = unsafe extern "C" fn() -> c_int;
    type HandleByPciBusId = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
    type TemperatureV = unsafe extern "C" fn(*mut c_void, *mut TemperatureV1) -> c_int;
    type Temperature = unsafe extern "C" fn(*mut c_void, c_int, *mut c_uint) -> c_int;

    /// An NVML device handle (owned by the library, valid until shutdown).
    pub struct Device(*mut c_void);

    /// The loaded and initialized library. The library stays mapped for
    /// the life of the process; dropping this calls `nvmlShutdown`.
    pub struct Nvml {
        shutdown: Shutdown,
        handle_by_pci: HandleByPciBusId,
        temperature_v: Option<TemperatureV>,
        temperature: Option<Temperature>,
    }

    /// Looks up `name` in `lib`.
    ///
    /// # Safety
    /// `T` must be the function pointer type of the C function `name`.
    unsafe fn symbol<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
        // SAFETY: `lib` is a handle from `dlopen` and `name` is NUL-terminated.
        let p = unsafe { dlsym(lib, name.as_ptr()) };
        if p.is_null() {
            return None;
        }
        debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
        // SAFETY: the caller names `T` as the symbol's function type, and a
        // function pointer has the size of a data pointer on this platform.
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
    }

    impl Nvml {
        /// Loads `libnvidia-ml.so.1` and initializes it (lazily: no device
        /// state until a device is looked up). `None` when the library or
        /// the driver is missing.
        pub fn load() -> Option<Nvml> {
            // SAFETY: a constant, NUL-terminated library name.
            let lib = unsafe { dlopen(c"libnvidia-ml.so.1".as_ptr(), RTLD_NOW) };
            if lib.is_null() {
                return None;
            }
            // SAFETY: each type below is the signature `nvml.h` declares for
            // that symbol.
            let (init, shutdown, handle_by_pci, temperature_v, temperature) = unsafe {
                (
                    symbol::<InitWithFlags>(lib, c"nvmlInitWithFlags")?,
                    symbol::<Shutdown>(lib, c"nvmlShutdown")?,
                    symbol::<HandleByPciBusId>(lib, c"nvmlDeviceGetHandleByPciBusId_v2")?,
                    symbol::<TemperatureV>(lib, c"nvmlDeviceGetTemperatureV"),
                    symbol::<Temperature>(lib, c"nvmlDeviceGetTemperature"),
                )
            };
            // SAFETY: a plain C call with a flags word.
            if unsafe { init(0) } != SUCCESS {
                return None;
            }
            Some(Nvml {
                shutdown,
                handle_by_pci,
                temperature_v,
                temperature,
            })
        }

        /// The device at a PCI address such as `0000:01:00.0`, attaching it.
        pub fn device(&self, pci: &str) -> Option<Device> {
            let bus = CString::new(pci).ok()?;
            let mut dev = std::ptr::null_mut();
            // SAFETY: `bus` is NUL-terminated and `dev` is a valid out pointer.
            let r = unsafe { (self.handle_by_pci)(bus.as_ptr(), &mut dev) };
            (r == SUCCESS && !dev.is_null()).then_some(Device(dev))
        }

        /// The GPU die temperature in °C.
        pub fn temperature(&self, d: &Device) -> Option<f32> {
            if let Some(f) = self.temperature_v {
                let mut t = TemperatureV1 {
                    version: TEMPERATURE_V1,
                    sensor_type: TEMPERATURE_GPU,
                    temperature: 0,
                };
                // SAFETY: `d.0` is a handle NVML returned and `t` is the
                // versioned struct it expects.
                if unsafe { f(d.0, &mut t) } == SUCCESS {
                    return Some(t.temperature as f32);
                }
            }
            let f = self.temperature?;
            let mut t: c_uint = 0;
            // SAFETY: as above, with the unversioned call.
            (unsafe { f(d.0, TEMPERATURE_GPU, &mut t) } == SUCCESS).then_some(t as f32)
        }
    }

    impl Drop for Nvml {
        fn drop(&mut self) {
            // SAFETY: balances the successful init in `load`.
            unsafe { (self.shutdown)() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A fake `/sys` with three cards in the user's layout: card0 is an
    /// NVIDIA GPU deep in the tree, card1 an Intel iGPU, card2 an NVIDIA GPU
    /// on the first root port.
    fn fake_sys(root: &Path) -> PathBuf {
        let drm = root.join("class/drm");
        std::fs::create_dir_all(&drm).unwrap();
        for (card, dev, vendor) in [
            (
                "card0",
                "devices/pci0000:00/0000:00:1c.4/0000:07:00.0",
                "0x10de",
            ),
            ("card1", "devices/pci0000:00/0000:00:02.0", "0x8086"),
            (
                "card2",
                "devices/pci0000:00/0000:00:01.0/0000:01:00.0",
                "0x10de",
            ),
        ] {
            let d = root.join(dev);
            std::fs::create_dir_all(d.join("drm").join(card)).unwrap();
            std::fs::write(d.join("vendor"), format!("{vendor}\n")).unwrap();
            symlink(&d, d.join("drm").join(card).join("device")).unwrap();
            symlink(d.join("drm").join(card), drm.join(card)).unwrap();
            // A connector, which is not a GPU.
            std::fs::create_dir_all(d.join("drm").join(format!("{card}-DP-1"))).unwrap();
            symlink(
                d.join("drm").join(format!("{card}-DP-1")),
                drm.join(format!("{card}-DP-1")),
            )
            .unwrap();
        }
        let hw = root.join("devices/pci0000:00/0000:00:02.0/hwmon/hwmon9");
        std::fs::create_dir_all(&hw).unwrap();
        std::fs::write(hw.join("temp1_input"), "41000\n").unwrap();
        drm
    }

    #[test]
    fn cards_are_numbered_by_device_path_like_kde() {
        let root = crate::sensors::scratch_dir("gpu-order");
        let drm = fake_sys(&root);
        let c = cards(&drm);
        let pcis: Vec<&str> = c.iter().map(|c| c.pci.as_str()).collect();
        assert_eq!(pcis, ["0000:01:00.0", "0000:00:02.0", "0000:07:00.0"]);
        assert_eq!(c[0].vendor, NVIDIA);
        assert_eq!(c[1].vendor, 0x8086);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_requested_gpus_are_opened() {
        let root = crate::sensors::scratch_dir("gpu-mask");
        let drm = fake_sys(&root);
        // gpu1 is the Intel card with a hwmon node.
        let mut g = Gpu::open(&drm, 0b010);
        assert!(g.nvml.is_none(), "no NVIDIA GPU was asked for");
        let s = g.sample();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].temperature, None);
        assert_eq!(s[1].temperature, Some(41.0));
        assert!(Gpu::open(&drm, 0).sample().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn status(key: &str) -> String {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find(|l| l.starts_with(key))
            .unwrap_or("")
            .to_owned()
    }

    /// Measures gpu0's reader (the shared page, else NVML):
    /// `cargo test -p caelum-shell --lib measure_nvml -- --ignored --nocapture`
    #[test]
    #[ignore = "measurement, prints costs"]
    fn measure_nvml() {
        let drm = Path::new("/sys/class/drm");
        let before = (status("VmRSS"), status("Threads"));
        let t0 = std::time::Instant::now();
        let mut g = Gpu::open(drm, 1);
        let open = t0.elapsed();
        let first = g.sample();
        let t1 = std::time::Instant::now();
        let n = 1000;
        for _ in 0..n {
            std::hint::black_box(g.sample());
        }
        let per = t1.elapsed() / n;
        eprintln!("gpu0 {first:?}; open {open:?}; per sample {per:?}");
        eprintln!(
            "before {before:?}; after ({}, {})",
            status("VmRSS"),
            status("Threads")
        );
    }

    #[test]
    fn the_live_gpu0_reads_a_sane_temperature() {
        let drm = Path::new("/sys/class/drm");
        let Some(first) = cards(drm).into_iter().next() else {
            return;
        };
        let mut g = Gpu::open(drm, 1);
        let s = g.sample();
        if first.vendor == NVIDIA && g.readers.first().is_none_or(Option::is_none) {
            return; // neither the shared page nor NVML on this machine
        }
        if let Some(t) = s.first().and_then(|s| s.temperature) {
            assert!((0.0..120.0).contains(&t), "{t}");
        }
    }
}

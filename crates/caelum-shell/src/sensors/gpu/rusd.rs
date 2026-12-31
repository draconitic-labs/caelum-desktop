//! An NVIDIA GPU's temperature without NVML: the page of telemetry the
//! driver shares with user space (RM user shared data, class `NV00DE`).
//!
//! NVML reads the temperature from this same page (it maps one read-only
//! page of `/dev/nvidiactl`), but loading NVML also loads `libcuda`, keeps a
//! 20 MB private mapping and a thread, and opens every GPU's node: 26 MB
//! resident in the shell. Here the shell is its own small RM client, with
//! the ioctls NVML makes (`nvidia-open` `src/nvidia/arch/nvalloc/unix`):
//!
//! 1. a root client (class `0x41`) on `/dev/nvidiactl`;
//! 2. the GPU's ids: `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`, then each id's
//!    PCI address (`_GET_PCI_INFO`) and device instance (`_GET_ID_INFO_V2`);
//! 3. with `/dev/nvidiaN` open (RM serves a device only to a process that
//!    holds its node; N is the "Device Minor" in
//!    `/proc/driver/nvidia/gpus/<pci>/information`, not the instance), a
//!    device (`0x80`), its subdevice (`0x2080`) and an `NV00DE` object
//!    asking for thermal polling (`NV00DE_RUSD_POLL_THERMAL`);
//! 4. `NV_ESC_RM_MAP_MEMORY` and `mmap` of the shared data, read-only.
//!
//! The GPU's firmware then writes the temperature into the page every
//! 250 ms (the driver's default); a reading is two loads and a compare, no
//! system call. Each slot is a timestamp and a value, read under the
//! driver's sequence rule (`RusdReadData` in `cl00de.h`): timestamp, value,
//! timestamp again; equal timestamps mean an untorn copy. A polled slot's
//! timestamp is the time it was written, in nanoseconds since the Unix
//! epoch, so a reading is also checked for being recent.
//!
//! The value's offset in `NV00DE_SHARED_DATA` comes from the driver's own
//! headers, computed with `offsetof` for each release: 2320 from 590 through 621.73.04,
//! 2304 in 580, 2168 in 575. An unlisted newer driver gets the newest
//! offset; a wrong offset cannot pass the recency check, and then
//! [`super::Gpu`] falls back to NVML.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// `NVOS21_PARAMETERS` (`NV_ESC_RM_ALLOC`).
#[repr(C)]
#[derive(Default)]
struct Alloc {
    root: u32,
    parent: u32,
    new: u32,
    class: u32,
    params: u64,
    size: u32,
    status: u32,
}

/// `NVOS54_PARAMETERS` (`NV_ESC_RM_CONTROL`).
#[repr(C)]
#[derive(Default)]
struct Control {
    client: u32,
    object: u32,
    cmd: u32,
    flags: u32,
    params: u64,
    size: u32,
    status: u32,
}

/// `NVOS00_PARAMETERS` (`NV_ESC_RM_FREE`).
#[repr(C)]
#[derive(Default)]
struct Free {
    root: u32,
    parent: u32,
    old: u32,
    status: u32,
}

/// `nv_ioctl_nvos33_parameters_with_fd` (`NV_ESC_RM_MAP_MEMORY`): the
/// `NVOS33_PARAMETERS` and the fd the mapping is then `mmap`ed through.
#[repr(C)]
#[derive(Default)]
struct Map {
    client: u32,
    device: u32,
    memory: u32,
    offset: u64,
    length: u64,
    address: u64,
    status: u32,
    flags: u32,
    fd: i32,
}

/// `NV0000_ALLOC_PARAMETERS` (root client).
#[repr(C)]
struct ClientParams {
    client: u32,
    pid: u32,
    name: [u8; 100],
    pid_info: u64,
}

/// `NV0080_ALLOC_PARAMETERS` (device).
#[repr(C)]
#[derive(Default)]
struct DeviceParams {
    instance: u32,
    client_share: u32,
    target_client: u32,
    target_device: u32,
    flags: u32,
    va_space_size: u64,
    va_start: u64,
    va_limit: u64,
    va_mode: u32,
}

/// `NV0000_CTRL_GPU_GET_PCI_INFO_PARAMS`.
#[repr(C)]
#[derive(Default)]
struct PciInfo {
    gpu: u32,
    domain: u32,
    bus: u16,
    slot: u16,
}

/// `NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS`.
#[repr(C)]
#[derive(Default)]
struct IdInfo {
    gpu: u32,
    flags: u32,
    device: u32,
    subdevice: u32,
    sli: u32,
    board: u32,
    instance: u32,
    numa: i32,
}

const _: () = {
    assert!(size_of::<Alloc>() == 32);
    assert!(size_of::<Control>() == 32);
    assert!(size_of::<Free>() == 16);
    assert!(size_of::<Map>() == 56);
    assert!(size_of::<ClientParams>() == 120);
    assert!(size_of::<DeviceParams>() == 56);
    assert!(size_of::<PciInfo>() == 12);
    assert!(size_of::<IdInfo>() == 32);
};

const ESC_FREE: u32 = 0x29;
const ESC_CONTROL: u32 = 0x2a;
const ESC_ALLOC: u32 = 0x2b;
const ESC_MAP_MEMORY: u32 = 0x4e;
const CLASS_CLIENT: u32 = 0x41;
const CLASS_DEVICE: u32 = 0x80;
const CLASS_SUBDEVICE: u32 = 0x2080;
const CLASS_SHARED_DATA: u32 = 0xde;
const CTRL_ATTACHED_IDS: u32 = 0x201;
const CTRL_ID_INFO_V2: u32 = 0x205;
const CTRL_PCI_INFO: u32 = 0x21b;
const POLL_THERMAL: u64 = 0x10;
const MAP_READ_ONLY: u32 = 1;
const INVALID_ID: u32 = u32::MAX;
/// Handles the shell picks for its objects (the client's is RM's).
const H_DEVICE: u32 = 0xca31_0080;
const H_SUBDEVICE: u32 = 0xca31_2080;
const H_SHARED: u32 = 0xca31_00de;
/// A polled slot's timestamps are below this; above it are sequence counts.
const SEQ_START: u64 = 0xff00_0000_0000_0000;
/// A reading older than this is not current (the firmware writes every
/// 250 ms).
const STALE: Duration = Duration::from_secs(5);
/// How long after opening a first valid reading may take before the
/// reader is given up for NVML.
const FIRST_READING: Duration = Duration::from_secs(3);

/// `_IOWR('F', nr, size)`.
const fn iowr(nr: u32, size: usize) -> u64 {
    ((3u32 << 30) | ((size as u32) << 16) | ((b'F' as u32) << 8) | nr) as u64
}

/// The GPU temperature's offset in `NV00DE_SHARED_DATA` for a driver
/// version (`/sys/module/nvidia/version`), from the release's headers.
pub fn temperature_offset(version: &str) -> Option<usize> {
    let major: u32 = version.trim().split('.').next()?.parse().ok()?;
    match major {
        590.. => Some(2320),
        580..590 => Some(2304),
        575..580 => Some(2168),
        _ => None,
    }
}

/// A slot's state, from its two timestamp reads and the clock.
#[derive(Debug, PartialEq)]
pub enum Slot {
    /// An untorn, recent value (the raw `NvTemp`, signed 24.8 fixed point).
    Value(i32),
    /// Torn, being written, not yet written, or old.
    NotNow,
}

/// The sequence rule for a polled slot: `t0` before the value, `t1` after.
pub fn judge(t0: u64, raw: i32, t1: u64, now_ns: u64) -> Slot {
    let polled = t0 != 0 && t0 < SEQ_START;
    let recent = now_ns.abs_diff(t0) < STALE.as_nanos() as u64;
    if t0 == t1 && polled && recent {
        Slot::Value(raw)
    } else {
        Slot::NotNow
    }
}

/// What a read gave.
#[derive(Debug, PartialEq)]
pub enum Reading {
    Celsius(f32),
    /// No current value this time.
    NotNow,
    /// No valid value since opening, past [`FIRST_READING`]: the layout or
    /// the clock is not what this module expects.
    GiveUp,
}

/// One GPU's shared telemetry page.
pub struct Device {
    /// Held: freeing the client frees every object under it.
    _rm: Client,
    /// The GPU's `/dev/nvidiaN`, held while the device object exists.
    _node: File,
    /// The `/dev/nvidiactl` fd the page is mapped through.
    _map_fd: File,
    page: *const u8,
    len: usize,
    offset: usize,
    opened: Instant,
    seen: bool,
}

impl Device {
    /// Opens the GPU at PCI address `pci` (`0000:01:00.0`); `None` when the
    /// driver, the GPU or any step is not there.
    pub fn open(pci: &str) -> Option<Device> {
        let version = std::fs::read_to_string("/sys/module/nvidia/version").ok()?;
        let offset = temperature_offset(&version)?;
        let info =
            std::fs::read_to_string(format!("/proc/driver/nvidia/gpus/{pci}/information")).ok()?;
        let minor: u32 = info
            .lines()
            .find_map(|l| l.strip_prefix("Device Minor:"))?
            .trim()
            .parse()
            .ok()?;
        let (domain, bus, slot) = parse_pci(pci)?;
        let rw = |p: &str| OpenOptions::new().read(true).write(true).open(p).ok();
        let ctl = rw("/dev/nvidiactl")?;
        let mut params = ClientParams {
            client: 0,
            pid: 0,
            name: [0; 100],
            pid_info: 0,
        };
        let client = alloc(&ctl, 0, 0, 0, CLASS_CLIENT, &mut params)?;
        // From here on, an early return drops `rm`, which frees the client.
        let rm = Client { ctl, client };
        let (instance, subdevice) = find(&rm, domain, bus, slot)?;
        let node = rw(&format!("/dev/nvidia{minor}"))?;
        let mut device = DeviceParams {
            instance,
            ..DeviceParams::default()
        };
        alloc(&rm.ctl, client, client, H_DEVICE, CLASS_DEVICE, &mut device)?;
        let mut sub = subdevice;
        alloc(
            &rm.ctl,
            client,
            H_DEVICE,
            H_SUBDEVICE,
            CLASS_SUBDEVICE,
            &mut sub,
        )?;
        let mut mask = POLL_THERMAL;
        alloc(
            &rm.ctl,
            client,
            H_SUBDEVICE,
            H_SHARED,
            CLASS_SHARED_DATA,
            &mut mask,
        )?;
        let map_fd = rw("/dev/nvidiactl")?;
        let len = offset + 8;
        let mut map = Map {
            client,
            device: H_SUBDEVICE,
            memory: H_SHARED,
            length: len as u64,
            flags: MAP_READ_ONLY,
            fd: map_fd.as_raw_fd(),
            ..Map::default()
        };
        // SAFETY: `map` is the `nv_ioctl_nvos33_parameters_with_fd` this
        // request number names, alive for the call.
        let r = unsafe {
            libc::ioctl(
                rm.ctl.as_raw_fd(),
                iowr(ESC_MAP_MEMORY, size_of::<Map>()) as _,
                &mut map,
            )
        };
        if r < 0 || map.status != 0 {
            return None;
        }
        // SAFETY: a fresh read-only shared mapping of the object RM just
        // associated with `map_fd`; no Rust reference aliases it.
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                map_fd.as_raw_fd(),
                0,
            )
        };
        if page == libc::MAP_FAILED {
            return None;
        }
        Some(Device {
            _rm: rm,
            _node: node,
            _map_fd: map_fd,
            page: page as *const u8,
            len,
            offset,
            opened: Instant::now(),
            seen: false,
        })
    }

    /// The temperature now.
    pub fn read(&mut self) -> Reading {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        for _ in 0..10 {
            // SAFETY: `offset - 8 .. offset + 4` lies in the `len` mapped
            // bytes, 8-aligned (the slot is `NV_DECLARE_ALIGNED(..., 8)`);
            // the firmware writes it concurrently, hence volatile loads
            // ordered by acquire fences, as `RusdReadData` does.
            let (t0, raw, t1) = unsafe {
                let ts = self.page.add(self.offset - 8) as *const u64;
                let t0 = ts.read_volatile();
                std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
                let raw = (self.page.add(self.offset) as *const i32).read_volatile();
                std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
                (t0, raw, ts.read_volatile())
            };
            if t0 != t1 {
                continue;
            }
            if let Slot::Value(raw) = judge(t0, raw, t1, now) {
                self.seen = true;
                return Reading::Celsius(raw as f32 / 256.0);
            }
            break;
        }
        if !self.seen && self.opened.elapsed() > FIRST_READING {
            Reading::GiveUp
        } else {
            Reading::NotNow
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: `page` and `len` are the mapping made in `open`.
        unsafe { libc::munmap(self.page as *mut libc::c_void, self.len) };
        // Then `_rm` frees the client and every object under it.
    }
}

/// An RM root client; dropping it frees the client and all it owns.
struct Client {
    ctl: File,
    client: u32,
}

impl Client {
    fn control<T>(&self, cmd: u32, params: &mut T) -> bool {
        let mut c = Control {
            client: self.client,
            object: self.client,
            cmd,
            params: params as *mut T as u64,
            size: size_of::<T>() as u32,
            ..Control::default()
        };
        // SAFETY: `c` is the `NVOS54_PARAMETERS` this request number names
        // and points at `params`, which outlives the call.
        let r = unsafe {
            libc::ioctl(
                self.ctl.as_raw_fd(),
                iowr(ESC_CONTROL, size_of::<Control>()) as _,
                &mut c,
            )
        };
        r == 0 && c.status == 0
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        free(&self.ctl, self.client);
    }
}

/// `NV_ESC_RM_ALLOC`: the new object's handle (RM's when `new` is 0).
fn alloc<T>(
    ctl: &File,
    root: u32,
    parent: u32,
    new: u32,
    class: u32,
    params: &mut T,
) -> Option<u32> {
    let mut a = Alloc {
        root,
        parent,
        new,
        class,
        params: params as *mut T as u64,
        size: size_of::<T>() as u32,
        status: 0,
    };
    // SAFETY: `a` is the `NVOS21_PARAMETERS` this request number names and
    // points at `params`, which outlives the call.
    let r = unsafe {
        libc::ioctl(
            ctl.as_raw_fd(),
            iowr(ESC_ALLOC, size_of::<Alloc>()) as _,
            &mut a,
        )
    };
    (r == 0 && a.status == 0).then_some(a.new)
}

/// Frees a root client and every object under it.
fn free(ctl: &File, client: u32) {
    let mut f = Free {
        root: client,
        parent: client,
        old: client,
        status: 0,
    };
    // SAFETY: `f` is the `NVOS00_PARAMETERS` this request number names.
    unsafe {
        libc::ioctl(
            ctl.as_raw_fd(),
            iowr(ESC_FREE, size_of::<Free>()) as _,
            &mut f,
        )
    };
}

/// The device and subdevice instance of the attached GPU at a PCI address.
fn find(rm: &Client, domain: u32, bus: u16, slot: u16) -> Option<(u32, u32)> {
    let mut ids = [INVALID_ID; 32];
    if !rm.control(CTRL_ATTACHED_IDS, &mut ids) {
        return None;
    }
    ids.into_iter()
        .take_while(|&id| id != INVALID_ID)
        .find_map(|gpu| {
            let mut pci = PciInfo {
                gpu,
                ..PciInfo::default()
            };
            let mut info = IdInfo {
                gpu,
                ..IdInfo::default()
            };
            (rm.control(CTRL_PCI_INFO, &mut pci)
                && (pci.domain, pci.bus, pci.slot) == (domain, bus, slot)
                && rm.control(CTRL_ID_INFO_V2, &mut info))
            .then_some((info.device, info.subdevice))
        })
}

/// `0000:01:00.0` as (domain, bus, slot).
pub fn parse_pci(pci: &str) -> Option<(u32, u16, u16)> {
    let mut it = pci.split([':', '.']);
    let domain = u32::from_str_radix(it.next()?, 16).ok()?;
    let bus = u16::from_str_radix(it.next()?, 16).ok()?;
    let slot = u16::from_str_radix(it.next()?, 16).ok()?;
    Some((domain, bus, slot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_follow_the_driver_headers() {
        assert_eq!(temperature_offset("620.85.02\n"), Some(2320));
        assert_eq!(temperature_offset("590.48.01"), Some(2320));
        assert_eq!(temperature_offset("700.1"), Some(2320));
        assert_eq!(temperature_offset("580.196.11"), Some(2304));
        assert_eq!(temperature_offset("575.64.05"), Some(2168));
        assert_eq!(temperature_offset("570.211.01"), None);
        assert_eq!(temperature_offset("junk"), None);
    }

    #[test]
    fn the_sequence_rule() {
        let now = 1_797_115_683_000_000_000;
        let t = now - 200_000_000;
        assert_eq!(judge(t, 9236, t, now), Slot::Value(9236));
        // Torn, never written, being written, a sequence count, old.
        assert_eq!(judge(t, 9236, t + 1, now), Slot::NotNow);
        assert_eq!(judge(0, 0, 0, now), Slot::NotNow);
        assert_eq!(judge(u64::MAX, 0, u64::MAX, now), Slot::NotNow);
        assert_eq!(judge(SEQ_START + 2, 1, SEQ_START + 2, now), Slot::NotNow);
        assert_eq!(
            judge(now - 6_000_000_000, 9236, now - 6_000_000_000, now),
            Slot::NotNow
        );
        // A wrong offset reads something that is not a recent time.
        assert_eq!(judge(9236, 0, 9236, now), Slot::NotNow);
    }

    #[test]
    fn pci_addresses_parse() {
        assert_eq!(parse_pci("0000:01:00.0"), Some((0, 1, 0)));
        assert_eq!(parse_pci("0001:af:1f.3"), Some((1, 0xaf, 0x1f)));
        assert_eq!(parse_pci("nope"), None);
    }

    /// Against the real GPU 0 (read-only RM client, as NVML is):
    /// `cargo test -p caelum-shell --lib rusd_reads_the_live_gpu -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn rusd_reads_the_live_gpu() {
        let pci = super::super::cards(std::path::Path::new("/sys/class/drm"))
            .into_iter()
            .find(|c| c.vendor == 0x10de)
            .expect("an NVIDIA GPU")
            .pci;
        let status = |key: &str| {
            std::fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .find(|l| l.starts_with(key))
                .unwrap()
                .to_owned()
        };
        let before = status("VmRSS");
        let t = Instant::now();
        let mut d = Device::open(&pci).expect("RUSD opens");
        let opened = t.elapsed();
        let mut r = d.read();
        while r == Reading::NotNow && t.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(50));
            r = d.read();
        }
        let t2 = Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(d.read());
        }
        println!(
            "{pci}: {r:?}; open {opened:?}, first reading after {:?}, a read {:?}; {before} -> {}",
            t.elapsed() - opened,
            t2.elapsed() / 1000,
            status("VmRSS")
        );
        let Reading::Celsius(c) = r else {
            panic!("no reading: {r:?}")
        };
        assert!((10.0..110.0).contains(&c));
    }
}

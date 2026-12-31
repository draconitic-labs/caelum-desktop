//! DDC/CI over Linux I2C, enough for one continuous VCP feature (0x10,
//! brightness), as ddcutil 3.0.2 speaks it (`src/base/ddc_packets.c`,
//! `src/base/parms.h`).
//!
//! - [`Bus`]: one I2C adapter. [`I2c`] is `/dev/i2c-N` through
//!   `ioctl(I2C_RDWR)`, held under `flock` as ddcutil holds it, so the two
//!   never interleave; the tests use a mock monitor ([`mock`]).
//! - [`get_vcp`] / [`set_vcp`]: the packets, their checksums and the
//!   spec's waits (40 ms before a reply, 50 ms after a set), with retries.
//! - [`find_bus`]: a DRM connector's adapter: the connector's `ddc` link in
//!   sysfs, else the card's adapter whose EDID (at 0x50) is the
//!   connector's.

use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// The monitor's DDC/CI address.
const DDC: u16 = 0x37;
/// The EDID EEPROM's address.
const EDID: u16 = 0x50;
/// From a request to reading the monitor's reply.
const REPLY_WAIT: Duration = Duration::from_millis(40);
/// After a set, and before a retry.
const SET_WAIT: Duration = Duration::from_millis(50);
/// Tries per exchange (ddcutil: 4 for writes, up to 10 for requests).
const TRIES: usize = 4;

/// One I2C adapter.
pub trait Bus {
    fn write(&mut self, addr: u16, data: &[u8]) -> io::Result<()>;
    fn read(&mut self, addr: u16, buf: &mut [u8]) -> io::Result<()>;
}

/// XOR of `bytes`, starting from `init` (0x6E, the monitor's write
/// address, for requests; 0x50 for replies).
fn checksum(init: u8, bytes: &[u8]) -> u8 {
    bytes.iter().fold(init, |c, b| c ^ b)
}

/// A request: `51, 80|n, payload…, checksum`.
fn request(payload: &[u8]) -> Vec<u8> {
    let mut p = vec![0x51, 0x80 | payload.len() as u8];
    p.extend_from_slice(payload);
    p.push(checksum(0x6e, &p));
    p
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("DDC/CI: {what}"))
}

/// Runs `f` up to [`TRIES`] times, [`SET_WAIT`] apart; an unsupported
/// feature is final.
fn retry<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut err = invalid("no try");
    for i in 0..TRIES {
        if i > 0 {
            sleep(SET_WAIT);
        }
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if e.kind() == io::ErrorKind::Unsupported => return Err(e),
            Err(e) => err = e,
        }
    }
    Err(err)
}

/// Reads the continuous VCP feature `code`: (current, maximum).
pub fn get_vcp(bus: &mut dyn Bus, code: u8) -> io::Result<(u16, u16)> {
    retry(|| {
        bus.write(DDC, &request(&[0x01, code]))?;
        sleep(REPLY_WAIT);
        let mut r = [0; 11];
        bus.read(DDC, &mut r)?;
        parse_reply(&r, code)
    })
}

/// `6E 88 02 rc code type mh ml sh sl checksum`.
fn parse_reply(r: &[u8; 11], code: u8) -> io::Result<(u16, u16)> {
    if r[0] != 0x6e {
        return Err(invalid("reply from another address"));
    }
    if r[1] == 0x80 {
        return Err(invalid("null reply (monitor busy)"));
    }
    if r[1] != 0x88 {
        return Err(invalid("reply length"));
    }
    if checksum(0x50, &r[..10]) != r[10] {
        return Err(invalid("reply checksum"));
    }
    if r[2] != 0x02 || r[4] != code {
        return Err(invalid("not the reply asked for"));
    }
    if r[3] != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "DDC/CI: unsupported VCP feature",
        ));
    }
    Ok((
        u16::from_be_bytes([r[8], r[9]]),
        u16::from_be_bytes([r[6], r[7]]),
    ))
}

/// Sets the continuous VCP feature `code` to `value`, then waits as the
/// spec asks before the next command.
pub fn set_vcp(bus: &mut dyn Bus, code: u8, value: u16) -> io::Result<()> {
    let [hi, lo] = value.to_be_bytes();
    let r = retry(|| bus.write(DDC, &request(&[0x03, code, hi, lo])));
    sleep(SET_WAIT);
    r
}

/// The first 128 bytes of the EDID on `bus`.
pub fn read_edid(bus: &mut dyn Bus) -> io::Result<[u8; 128]> {
    bus.write(EDID, &[0])?;
    let mut e = [0; 128];
    bus.read(EDID, &mut e)?;
    Ok(e)
}

/// `/dev/i2c-N`, locked against other DDC/CI users (ddcutil's `flock`).
pub struct I2c {
    file: File,
}

#[repr(C)]
struct I2cMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[repr(C)]
struct I2cRdwrData {
    msgs: *mut I2cMsg,
    nmsgs: u32,
}

/// `linux/i2c-dev.h`, `linux/i2c.h`.
const I2C_RDWR: u64 = 0x0707;
const I2C_M_RD: u16 = 0x0001;

impl I2c {
    /// Opens and locks adapter `n`, waiting up to 3 s for another user
    /// (ddcutil's `DEFAULT_FLOCK_MAX_WAIT_MILLISEC`).
    pub fn open(n: u32) -> io::Result<I2c> {
        let file = File::options()
            .read(true)
            .write(true)
            .open(format!("/dev/i2c-{n}"))?;
        let start = Instant::now();
        loop {
            // SAFETY: `flock` on a descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(I2c { file });
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::WouldBlock || start.elapsed() > Duration::from_secs(3) {
                return Err(e);
            }
            sleep(Duration::from_millis(100));
        }
    }

    fn transfer(&mut self, addr: u16, flags: u16, buf: &mut [u8]) -> io::Result<()> {
        let mut msg = I2cMsg {
            addr,
            flags,
            len: buf.len() as u16,
            buf: buf.as_mut_ptr(),
        };
        let mut data = I2cRdwrData {
            msgs: &mut msg,
            nmsgs: 1,
        };
        // SAFETY: one message over `buf`, which outlives the call; the
        // kernel reads it (write) or fills `len` bytes of it (read).
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), I2C_RDWR as _, &mut data) };
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Bus for I2c {
    fn write(&mut self, addr: u16, data: &[u8]) -> io::Result<()> {
        self.transfer(addr, 0, &mut data.to_vec())
    }

    fn read(&mut self, addr: u16, buf: &mut [u8]) -> io::Result<()> {
        self.transfer(addr, I2C_M_RD, buf)
    }
}

/// The adapter number of an `i2c-N` path.
fn adapter(path: &Path) -> Option<u32> {
    path.file_name()?
        .to_str()?
        .strip_prefix("i2c-")?
        .parse()
        .ok()
}

/// The connected connector `name` (`DP-3`) under `drm`: its card
/// (`card2`) and sysfs directory.
fn connector(drm: &Path, name: &str) -> Option<(String, PathBuf)> {
    for e in fs::read_dir(drm).ok()?.flatten() {
        let file = e.file_name();
        let Some((card, conn)) = file.to_str().and_then(|f| f.split_once('-')) else {
            continue;
        };
        if conn == name
            && card.starts_with("card")
            && fs::read_to_string(e.path().join("status")).is_ok_and(|s| s.trim() == "connected")
        {
            return Some((card.to_string(), e.path()));
        }
    }
    None
}

/// The EDID the kernel read from connector `name` under `drm`, if it is
/// connected.
pub fn connector_edid(drm: &Path, name: &str) -> Option<Vec<u8>> {
    let (_, dir) = connector(drm, name)?;
    fs::read(dir.join("edid")).ok().filter(|e| e.len() >= 128)
}

/// The first of `buses` whose EDID is `edid`'s first 128 bytes.
pub fn edid_bus(
    edid: &[u8],
    buses: impl IntoIterator<Item = u32>,
    open: &mut dyn FnMut(u32) -> io::Result<Box<dyn Bus>>,
) -> Option<u32> {
    let want = edid.get(..128)?;
    buses.into_iter().find(|&n| {
        open(n)
            .and_then(|mut b| read_edid(&mut *b))
            .is_ok_and(|e| e[..] == *want)
    })
}

/// The I2C adapter of the connected DRM connector `name` under `drm`
/// (`/sys/class/drm`); `open` opens adapters for the EDID comparison.
/// None without one, and for monitors KWin knows to break under DDC/CI.
pub fn find_bus(
    drm: &Path,
    name: &str,
    open: &mut dyn FnMut(u32) -> io::Result<Box<dyn Bus>>,
) -> Option<u32> {
    let (card, dir) = connector(drm, name)?;
    let edid = fs::read(dir.join("edid")).ok()?;
    if edid.len() < 128 || ddc_broken(&edid) {
        return None;
    }
    // Intel and AMD link the connector's adapter.
    if let Ok(link) = fs::read_link(dir.join("ddc")) {
        return adapter(&link);
    }
    // NVIDIA does not: compare EDIDs on the card's adapters, as ddcutil does.
    let mut buses: Vec<u32> = fs::read_dir(drm.join(card).join("device"))
        .ok()?
        .flatten()
        .filter_map(|e| adapter(&e.path()))
        .collect();
    buses.sort_unstable();
    edid_bus(&edid, buses, open)
}

/// The EDID's PNP manufacturer id (`SAM`).
fn manufacturer(edid: &[u8]) -> String {
    let id = u16::from_be_bytes([edid[8], edid[9]]);
    [10, 5, 0]
        .iter()
        .map(|s| char::from(b'A' - 1 + ((id >> s) & 0x1f) as u8))
        .collect()
}

/// The EDID's monitor name descriptor (tag 0xFC).
fn monitor_name(edid: &[u8]) -> Option<String> {
    edid[54..126]
        .chunks(18)
        .find(|d| d[..4] == [0, 0, 0, 0xfc])
        .map(|d| {
            let text = &d[5..];
            let end = text.iter().position(|&b| b == 0x0a).unwrap_or(text.len());
            String::from_utf8_lossy(&text[..end]).trim().to_string()
        })
}

/// KWin's `BackendOutput::isDdcCiKnownBroken` (`s_brokenDdcCi`).
fn ddc_broken(edid: &[u8]) -> bool {
    manufacturer(edid) == "SAM"
        && monitor_name(edid).is_some_and(|n| n == "Odyssey G5" || n == "LS24D60xU")
}

/// A monitor on a bus, for the tests (and the `ddc-fake-provider`
/// example): it checks every packet and the spec's waits, holds VCP 0x10
/// and an EDID, and can fail on demand.
pub mod mock {
    use super::*;
    use std::sync::{Arc, Mutex};

    pub struct Monitor {
        pub edid: [u8; 128],
        pub value: u16,
        pub max: u16,
        /// Every value set, in order.
        pub sets: Vec<u16>,
        /// Get requests received.
        pub gets: usize,
        /// The next this many set or get transfers fail (EIO).
        pub fail_sets: usize,
        pub fail_gets: usize,
        /// The next this many replies are null messages.
        pub busy: usize,
        asked: Option<(u8, Instant)>,
        set_at: Option<Instant>,
    }

    impl Monitor {
        pub fn new(value: u16, max: u16, edid: [u8; 128]) -> Monitor {
            Monitor {
                edid,
                value,
                max,
                sets: Vec::new(),
                gets: 0,
                fail_sets: 0,
                fail_gets: 0,
                busy: 0,
                asked: None,
                set_at: None,
            }
        }
    }

    #[derive(Clone)]
    pub struct Mock(pub Arc<Mutex<Monitor>>);

    impl Mock {
        pub fn new(m: Monitor) -> Mock {
            Mock(Arc::new(Mutex::new(m)))
        }

        pub fn get(&self) -> std::sync::MutexGuard<'_, Monitor> {
            self.0.lock().unwrap()
        }
    }

    fn eio() -> io::Error {
        io::Error::from_raw_os_error(libc::EIO)
    }

    impl Bus for Mock {
        fn write(&mut self, addr: u16, data: &[u8]) -> io::Result<()> {
            let mut m = self.get();
            if let Some(t) = m.set_at {
                assert!(
                    t.elapsed() >= SET_WAIT,
                    "a command less than 50 ms after a set"
                );
            }
            match addr {
                EDID => {
                    assert_eq!(data, [0], "EDID offset");
                    Ok(())
                }
                DDC => {
                    let n = (data[1] & 0x7f) as usize;
                    assert_eq!(data[0], 0x51, "source address");
                    assert!(data[1] & 0x80 != 0 && data.len() == n + 3, "length byte");
                    assert_eq!(
                        checksum(0x6e, &data[..n + 2]),
                        data[n + 2],
                        "request checksum"
                    );
                    match data[2] {
                        0x01 => {
                            m.gets += 1;
                            if m.fail_gets > 0 {
                                m.fail_gets -= 1;
                                return Err(eio());
                            }
                            m.asked = Some((data[3], Instant::now()));
                            Ok(())
                        }
                        0x03 => {
                            if m.fail_sets > 0 {
                                m.fail_sets -= 1;
                                return Err(eio());
                            }
                            assert_eq!(data[3], 0x10, "only brightness is set");
                            m.value = u16::from_be_bytes([data[4], data[5]]);
                            let v = m.value;
                            m.sets.push(v);
                            m.set_at = Some(Instant::now());
                            Ok(())
                        }
                        op => panic!("unexpected DDC/CI opcode {op:#x}"),
                    }
                }
                _ => Err(io::Error::from_raw_os_error(libc::ENXIO)),
            }
        }

        fn read(&mut self, addr: u16, buf: &mut [u8]) -> io::Result<()> {
            let mut m = self.get();
            match addr {
                EDID => {
                    buf.copy_from_slice(&m.edid[..buf.len()]);
                    Ok(())
                }
                DDC => {
                    let (code, t) = m.asked.take().expect("a reply read without a request");
                    assert!(t.elapsed() >= REPLY_WAIT, "reply read before 40 ms");
                    if m.busy > 0 {
                        m.busy -= 1;
                        buf[..3].copy_from_slice(&[0x6e, 0x80, 0xbe]);
                        return Ok(());
                    }
                    let [mh, ml] = m.max.to_be_bytes();
                    let [sh, sl] = m.value.to_be_bytes();
                    let rc = if code == 0x10 { 0 } else { 1 };
                    let mut r = [0x6e, 0x88, 0x02, rc, code, 0x00, mh, ml, sh, sl, 0];
                    r[10] = checksum(0x50, &r[..10]);
                    buf.copy_from_slice(&r);
                    Ok(())
                }
                _ => Err(io::Error::from_raw_os_error(libc::ENXIO)),
            }
        }
    }

    /// An EDID whose serial bytes are `id`, with a name descriptor.
    pub fn edid(id: u8, make: &str, name: &str) -> [u8; 128] {
        let mut e = [0u8; 128];
        e[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        let b = make.as_bytes();
        let id16 = ((b[0] - b'A' + 1) as u16) << 10
            | ((b[1] - b'A' + 1) as u16) << 5
            | (b[2] - b'A' + 1) as u16;
        e[8..10].copy_from_slice(&id16.to_be_bytes());
        e[12] = id;
        e[54..59].copy_from_slice(&[0, 0, 0, 0xfc, 0]);
        let mut text = [0x20u8; 13];
        text[..name.len()].copy_from_slice(name.as_bytes());
        if name.len() < 13 {
            text[name.len()] = 0x0a;
        }
        e[59..72].copy_from_slice(&text);
        e
    }
}

#[cfg(test)]
mod tests {
    use super::mock::{Mock, Monitor, edid};
    use super::*;

    #[test]
    fn checksums_match_the_spec_examples() {
        // ddcutil's `test_ddc_checksums` (DDC/CI 1.1 §6.3, §6.4, §7.4).
        assert_eq!(checksum(0x6e, &[0x51, 0x81, 0xb1]), 0x0f);
        assert_eq!(checksum(0x50, &[0x6e, 0x82, 0xa1, 0x00]), 0x1d);
        assert_eq!(checksum(0x50, &[0x6e, 0x80]), 0xbe);
        assert_eq!(request(&[0x01, 0x10]), [0x51, 0x82, 0x01, 0x10, 0xac]);
        assert_eq!(
            request(&[0x03, 0x10, 0x00, 0x5f]),
            [0x51, 0x84, 0x03, 0x10, 0x00, 0x5f, 0xf7]
        );
    }

    #[test]
    fn get_and_set_brightness() {
        let mut m = Mock::new(Monitor::new(100, 100, [0; 128]));
        assert_eq!(get_vcp(&mut m, 0x10).unwrap(), (100, 100));
        set_vcp(&mut m, 0x10, 95).unwrap();
        assert_eq!(get_vcp(&mut m, 0x10).unwrap(), (95, 100));
        assert_eq!(m.get().sets, [95]);
        // A feature the monitor lacks is not retried.
        let e = get_vcp(&mut m, 0x12).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        assert_eq!(m.get().gets, 3);
    }

    #[test]
    fn busy_and_failing_exchanges_are_retried() {
        let mut m = Mock::new(Monitor::new(40, 100, [0; 128]));
        m.get().busy = 2;
        m.get().fail_gets = 1;
        assert_eq!(get_vcp(&mut m, 0x10).unwrap(), (40, 100));
        assert_eq!(m.get().gets, 4);
        m.get().fail_sets = 3;
        set_vcp(&mut m, 0x10, 41).unwrap();
        assert_eq!(m.get().sets, [41]);
        m.get().fail_sets = TRIES;
        assert!(set_vcp(&mut m, 0x10, 42).is_err());
        assert_eq!(m.get().value, 41);
    }

    #[test]
    fn edid_picks_the_monitor_bus() {
        let mut buses: Vec<(u32, Mock)> = (12..16)
            .map(|n| {
                (
                    n,
                    Mock::new(Monitor::new(0, 100, edid(n as u8, "AUS", "VG259QM"))),
                )
            })
            .collect();
        buses.remove(0); // i2c-12: nothing connected
        let mut open = |n: u32| -> io::Result<Box<dyn Bus>> {
            buses
                .iter()
                .find(|(b, _)| *b == n)
                .map(|(_, m)| Box::new(m.clone()) as Box<dyn Bus>)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENXIO))
        };
        let mut sysfs = edid(14, "AUS", "VG259QM").to_vec();
        sysfs.extend([0; 128]); // an extension block
        assert_eq!(edid_bus(&sysfs, 12..16, &mut open), Some(14));
        assert_eq!(
            edid_bus(&edid(9, "AUS", "VG259QM"), 12..16, &mut open),
            None
        );
        assert_eq!(edid_bus(&sysfs[..100], 12..16, &mut open), None);
    }

    #[test]
    fn known_broken_monitors_are_left_alone() {
        assert!(ddc_broken(&edid(1, "SAM", "Odyssey G5")));
        assert!(ddc_broken(&edid(1, "SAM", "LS24D60xU")));
        assert!(!ddc_broken(&edid(1, "SAM", "Odyssey G7")));
        assert!(!ddc_broken(&edid(1, "AUS", "VG259QM")));
        assert_eq!(manufacturer(&edid(1, "AUS", "x")), "AUS");
    }

    #[test]
    fn this_machine_vg259qm_name() {
        // The user's DP-3 EDID header bytes (read from sysfs): "AUS".
        let e = fs::read("/sys/class/drm/card2-DP-3/edid").unwrap_or_default();
        if e.len() >= 128 {
            assert_eq!(manufacturer(&e), "AUS");
            assert_eq!(monitor_name(&e).as_deref(), Some("VG259QM"));
            assert!(!ddc_broken(&e));
        }
    }
}

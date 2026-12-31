//! Kernel counters from `/proc` and `/sys`: CPU times, memory, network
//! bytes. Each file stays open and is re-read from offset 0, which makes the
//! kernel regenerate it: one `pread` per tick into a reused buffer, no
//! allocation.

use std::fs::File;
use std::io;
#[cfg(not(target_os = "wasi"))]
use std::os::unix::fs::FileExt;
#[cfg(target_os = "wasi")]
use std::io::{Read, Seek};
use std::path::Path;

/// A `/proc` or `/sys` file read whole, again and again.
pub struct ProcFile {
    file: File,
    buf: Vec<u8>,
}

impl ProcFile {
    pub fn open(path: impl AsRef<Path>) -> io::Result<ProcFile> {
        Ok(ProcFile {
            file: File::open(path)?,
            buf: vec![0; 16 * 1024],
        })
    }

    /// The file's current contents.
    pub fn read(&mut self) -> io::Result<&str> {
        let mut len = 0;
        #[cfg(target_os = "wasi")]
        self.file.rewind()?;
        loop {
            if len == self.buf.len() {
                self.buf.resize(len * 2, 0);
            }
            #[cfg(target_os = "wasi")]
            let n = self.file.read(&mut self.buf[len..])?;
            #[cfg(not(target_os = "wasi"))]
            let n = self.file.read_at(&mut self.buf[len..], len as u64)?;
            if n == 0 {
                break;
            }
            len += n;
        }
        std::str::from_utf8(&self.buf[..len])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"))
    }
}

/// Jiffies a CPU spent busy and in total, from `/proc/stat`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuTime {
    pub busy: u64,
    pub total: u64,
}

impl CpuTime {
    /// Percent of `since..self` the CPU was busy (0 when no time passed).
    pub fn usage_since(self, since: CpuTime) -> f32 {
        let total = self.total.saturating_sub(since.total);
        if total == 0 {
            return 0.0;
        }
        (self.busy.saturating_sub(since.busy) as f64 * 100.0 / total as f64) as f32
    }
}

/// Parses `/proc/stat` into `out`: the whole machine first, then each core
/// in order. Idle and iowait count as idle; guest time is already in user.
pub fn parse_stat(text: &str, out: &mut Vec<CpuTime>) {
    out.clear();
    for line in text.lines() {
        if !line.starts_with("cpu") {
            break;
        }
        let mut fields = line.split_ascii_whitespace();
        let _name = fields.next();
        let v: [u64; 8] =
            std::array::from_fn(|_| fields.next().and_then(|f| f.parse().ok()).unwrap_or(0));
        let total: u64 = v.iter().sum();
        let idle = v[3] + v[4];
        out.push(CpuTime {
            busy: total - idle,
            total,
        });
    }
}

/// `/proc/meminfo`, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    pub total: u64,
    pub free: u64,
    pub available: u64,
    pub buffers: u64,
    pub cached: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

impl Memory {
    /// What KDE calls used physical memory: total minus available.
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }
    pub fn swap_used(&self) -> u64 {
        self.swap_total.saturating_sub(self.swap_free)
    }
}

pub fn parse_meminfo(text: &str) -> Memory {
    let mut m = Memory::default();
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let kib: u64 = rest
            .split_ascii_whitespace()
            .next()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let slot = match key {
            "MemTotal" => &mut m.total,
            "MemFree" => &mut m.free,
            "MemAvailable" => &mut m.available,
            "Buffers" => &mut m.buffers,
            "Cached" => &mut m.cached,
            "SwapTotal" => &mut m.swap_total,
            "SwapFree" => &mut m.swap_free,
            _ => continue,
        };
        *slot = kib * 1024;
    }
    m
}

/// Bytes received and sent since boot over every interface but loopback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetBytes {
    pub rx: u64,
    pub tx: u64,
}

pub fn parse_net_dev(text: &str) -> NetBytes {
    let mut n = NetBytes::default();
    for line in text.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let mut f = rest
            .split_ascii_whitespace()
            .map(|v| v.parse::<u64>().unwrap_or(0));
        n.rx += f.next().unwrap_or(0);
        n.tx += f.nth(7).unwrap_or(0);
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_lines_become_busy_and_total() {
        let text = "cpu  100 5 50 800 20 3 2 0 7 0\ncpu0 60 5 30 400 10 2 1 0 7 0\ncpu1 40 0 20 400 10 1 1 0 0 0\nintr 1 2 3\n";
        let mut v = Vec::new();
        parse_stat(text, &mut v);
        assert_eq!(v.len(), 3);
        assert_eq!(
            v[0],
            CpuTime {
                busy: 160,
                total: 980
            }
        );
        assert_eq!(
            v[2],
            CpuTime {
                busy: 62,
                total: 472
            }
        );
        let later = CpuTime {
            busy: 160 + 30,
            total: 980 + 100,
        };
        assert_eq!(later.usage_since(v[0]), 30.0);
        assert_eq!(v[0].usage_since(v[0]), 0.0);
    }

    #[test]
    fn meminfo_in_bytes() {
        let m = parse_meminfo(
            "MemTotal:       32000000 kB\nMemFree:  1000 kB\nMemAvailable:   12000000 kB\nSwapTotal: 8 kB\nSwapFree: 2 kB\n",
        );
        assert_eq!(m.total, 32_000_000 * 1024);
        assert_eq!(m.used(), 20_000_000 * 1024);
        assert_eq!(m.swap_used(), 6 * 1024);
    }

    #[test]
    fn net_dev_skips_loopback() {
        let text = "Inter-|   Receive |  Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes\n    lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0\n  eth0: 100 2 0 0 0 0 0 0 50 1 0 0 0 0 0 0\nwlan0: 7 1 0 0 0 0 0 0 3 1 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(text), NetBytes { rx: 107, tx: 53 });
    }

    #[test]
    fn the_live_files_parse() {
        let mut stat = ProcFile::open("/proc/stat").unwrap();
        let mut v = Vec::new();
        parse_stat(stat.read().unwrap(), &mut v);
        assert!(v.len() >= 2 && v[0].total >= v[1].total);
        // Read again from the same handle: the kernel regenerates it.
        let mut w = Vec::new();
        parse_stat(stat.read().unwrap(), &mut w);
        assert!(w[0].total >= v[0].total);
        let m = parse_meminfo(ProcFile::open("/proc/meminfo").unwrap().read().unwrap());
        assert!(m.total > 0 && m.available <= m.total);
    }
}

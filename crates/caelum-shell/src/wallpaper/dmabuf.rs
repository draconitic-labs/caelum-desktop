//! What the compositor accepts as dmabufs, from `zwp_linux_dmabuf_v1`'s
//! default feedback (v4): its main device and the format/modifier pairs of
//! its tranches. Small and shared: any wallpaper source that hands GPU
//! buffers to the compositor (Deskloop's renderer, a native engine) checks
//! here before importing.

use std::os::fd::{AsRawFd, OwnedFd};

/// fourcc codes used here.
pub mod fourcc {
    const fn code(s: &[u8; 4]) -> u32 {
        u32::from_le_bytes(*s)
    }
    pub const ARGB8888: u32 = code(b"AR24");
    pub const XRGB8888: u32 = code(b"XR24");
    pub const ABGR8888: u32 = code(b"AB24");
    pub const XBGR8888: u32 = code(b"XB24");
}

/// The opaque twin of a format with alpha (same bytes, alpha ignored), so
/// an opaque frame is composited as opaque and occludes what is beneath.
pub fn opaque(format: u32) -> u32 {
    match format {
        fourcc::ARGB8888 => fourcc::XRGB8888,
        fourcc::ABGR8888 => fourcc::XBGR8888,
        f => f,
    }
}

/// The default feedback, as it arrives and once it is done.
#[derive(Debug, Default)]
pub struct Feedback {
    table: Vec<(u32, u64)>,
    main: Option<u64>,
    tranche_device: Option<u64>,
    tranche: Vec<(u32, u64)>,
    pending: Vec<(u32, u64)>,
    /// The compositor's main device (`st_rdev`), once `done`.
    pub device: Option<u64>,
    /// Pairs the compositor can import, once `done`.
    pub formats: Vec<(u32, u64)>,
}

impl Feedback {
    /// `format_table`: 16-byte entries (`u32` format, padding, `u64` modifier).
    pub fn format_table(&mut self, fd: OwnedFd, size: u32) {
        self.table.clear();
        let len = size as usize;
        if len == 0 || len > 1 << 20 {
            return;
        }
        // SAFETY: a read-only private mapping of the compositor's table, of
        // the size it gave; read within it and unmapped at once.
        unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd.as_raw_fd(),
                0,
            );
            if p == libc::MAP_FAILED {
                return;
            }
            let bytes = std::slice::from_raw_parts(p.cast::<u8>(), len);
            for e in bytes.chunks_exact(16) {
                let format = u32::from_le_bytes(e[0..4].try_into().unwrap());
                let modifier = u64::from_le_bytes(e[8..16].try_into().unwrap());
                self.table.push((format, modifier));
            }
            libc::munmap(p, len);
        }
    }

    /// `main_device` and `tranche_target_device`: a `dev_t` in native order.
    pub fn device(bytes: &[u8]) -> Option<u64> {
        Some(u64::from_ne_bytes(bytes.get(..8)?.try_into().ok()?))
    }

    pub fn main_device(&mut self, bytes: &[u8]) {
        self.main = Feedback::device(bytes);
    }

    pub fn tranche_target_device(&mut self, bytes: &[u8]) {
        self.tranche_device = Feedback::device(bytes);
    }

    /// `tranche_formats`: `u16` indices into the table.
    pub fn tranche_formats(&mut self, indices: &[u8]) {
        for i in indices.chunks_exact(2) {
            let i = u16::from_ne_bytes([i[0], i[1]]) as usize;
            if let Some(&pair) = self.table.get(i) {
                self.tranche.push(pair);
            }
        }
    }

    /// `tranche_done`: keeps the tranche's pairs if it targets the main device.
    pub fn tranche_done(&mut self) {
        let pairs = std::mem::take(&mut self.tranche);
        if self.tranche_device.is_none() || self.tranche_device == self.main {
            self.pending.extend(pairs);
        }
        self.tranche_device = None;
    }

    /// `done`: the feedback is complete.
    pub fn done(&mut self) {
        self.device = self.main;
        self.formats = std::mem::take(&mut self.pending);
    }

    /// Whether the compositor listed `format` with `modifier`.
    pub fn accepts_format(&self, format: u32, modifier: u64) -> bool {
        self.formats
            .iter()
            .any(|&(f, m)| f == format && m == modifier)
    }
}

/// Whether device numbers `a` and `b` (any of a GPU's nodes: card or
/// render) belong to the same GPU, by the device both point to in sysfs.
/// Importing another GPU's memory can reset the GPU, so anything unknown
/// is "no".
pub fn same_gpu(a: u64, b: Option<u64>) -> bool {
    let Some(b) = b else {
        return false;
    };
    if a == 0 || b == 0 {
        return false;
    }
    if a == b {
        return true;
    }
    let device = |dev: u64| {
        let (major, minor) = (libc::major(dev), libc::minor(dev));
        std::fs::canonicalize(format!("/sys/dev/char/{major}:{minor}/device")).ok()
    };
    matches!((device(a), device(b)), (Some(x), Some(y)) if x == y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feedback(main: u64, pairs: &[(u32, u64)], tranche: &[u16]) -> Feedback {
        let mut f = Feedback {
            table: pairs.to_vec(),
            ..Feedback::default()
        };
        f.main_device(&main.to_ne_bytes());
        f.tranche_target_device(&main.to_ne_bytes());
        let idx: Vec<u8> = tranche.iter().flat_map(|i| i.to_ne_bytes()).collect();
        f.tranche_formats(&idx);
        f.tranche_done();
        f.done();
        f
    }

    #[test]
    fn accepts_only_listed_pairs() {
        let nv = 0x0300_0000_0060_6015;
        let f = feedback(
            0xe282,
            &[
                (fourcc::XBGR8888, nv),
                (fourcc::ABGR8888, nv),
                (fourcc::XRGB8888, 0),
            ],
            &[0, 2],
        );
        assert!(f.accepts_format(fourcc::XBGR8888, nv));
        assert!(
            !f.accepts_format(fourcc::ABGR8888, nv),
            "in the table but in no tranche"
        );
        assert!(!f.accepts_format(fourcc::XBGR8888, 0), "another modifier");
        assert!(f.accepts_format(fourcc::XRGB8888, 0));
        assert_eq!(f.device, Some(0xe282));
        assert_eq!(opaque(fourcc::ABGR8888), fourcc::XBGR8888);
        assert_eq!(opaque(fourcc::XRGB8888), fourcc::XRGB8888);
    }

    #[test]
    fn same_gpu_refuses_the_unknown() {
        assert!(!same_gpu(0, Some(0)));
        assert!(!same_gpu(0xe282, None));
        assert!(same_gpu(0xe282, Some(0xe282)));
        // Two nodes that resolve to no sysfs device are not the same GPU.
        let bogus = libc::makedev(4095, 1);
        assert!(!same_gpu(bogus, Some(libc::makedev(4095, 2))));
    }

    #[test]
    fn a_tranche_for_another_device_is_ignored() {
        let mut f = Feedback {
            table: vec![(fourcc::XRGB8888, 0)],
            ..Feedback::default()
        };
        f.main_device(&1u64.to_ne_bytes());
        f.tranche_target_device(&2u64.to_ne_bytes());
        f.tranche_formats(&0u16.to_ne_bytes());
        f.tranche_done();
        f.done();
        assert!(!f.accepts_format(fourcc::XRGB8888, 0));
        assert_eq!(f.device, Some(1));
    }
}

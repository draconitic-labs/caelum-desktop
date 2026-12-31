//! Output gamma tables (proofs in
//! `proofs/Gamma.lean`).
//!
//! [`GammaState`] is the per-output bookkeeping every backend shares: the
//! table clients want, what the display is known to hold, and whether a
//! commit is due. A client's table only marks the output dirty; the commit
//! happens at the output's next frame start, where no page flip of ours is
//! pending, and only when the table differs from the display's (G1, G2).
//!
//! [`Kms`] is the DRM side: the CRTC's `GAMMA_LUT` property. Smithay 0.7
//! never touches it, so a value set here stays across Smithay's commits,
//! resets and modesets.

use std::io;
use std::os::fd::AsFd;
use std::rc::Rc;

use smithay::reexports::drm::control::atomic::AtomicModeReq;
use smithay::reexports::drm::control::{
    AtomicCommitFlags, Device as ControlDevice, crtc, property,
};

/// A gamma table as the protocol carries it: the red, green and blue ramps
/// one after the other, `size` 16-bit entries each.
pub type Table = Rc<[u16]>;

/// One output's gamma: G1's `St` without the kernel (which the backend
/// owns). `desired`/`known` `None` means the display's own response
/// (`GAMMA_LUT` = 0, bypass).
#[derive(Debug)]
pub struct GammaState {
    desired: Option<Table>,
    /// What the display holds: `None` unknown, `Some(None)` bypass.
    known: Option<Option<Table>>,
    dirty: bool,
}

impl GammaState {
    /// The display's table is unknown (an output just lit may carry another
    /// compositor's LUT): the first frame resets it.
    pub fn unknown() -> GammaState {
        GammaState {
            desired: None,
            known: None,
            dirty: true,
        }
    }

    /// The display is known to bypass its LUT: nothing to do until a client
    /// sets a table.
    pub fn bypassed() -> GammaState {
        GammaState {
            desired: None,
            known: Some(None),
            dirty: false,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// A client's table (`None`: the display's own). Returns whether it
    /// changed; an unchanged table (gammastep resends every 5 s) costs
    /// nothing more.
    pub fn set(&mut self, table: Option<Table>) -> bool {
        if self.desired == table {
            return false;
        }
        self.desired = table;
        self.dirty = true;
        true
    }

    /// The display's table is no longer known (the session resumed after
    /// another DRM master had the display).
    pub fn forget(&mut self) {
        self.known = None;
        self.dirty = true;
    }

    /// At a frame start: the table to commit (`Some(None)`: bypass), or
    /// `None` when the display already shows the desired table. Follow a
    /// commit with [`committed`](Self::committed) or
    /// [`failed`](Self::failed); after a transient refusal call neither, so
    /// the next frame tries again.
    pub fn due(&mut self) -> Option<Option<Table>> {
        if !self.dirty {
            return None;
        }
        if self.known.as_ref() == Some(&self.desired) {
            self.dirty = false;
            return None;
        }
        Some(self.desired.clone())
    }

    /// The table [`due`](Self::due) returned is on its way to the display.
    pub fn committed(&mut self) {
        self.known = Some(self.desired.clone());
        self.dirty = false;
    }

    /// The commit failed. Falls back to the display's own table once (a
    /// client's table was dropped: returns `true`, tell the client); if the
    /// fallback itself failed, gives up.
    pub fn failed(&mut self) -> bool {
        if self.desired.is_some() {
            self.desired = None;
            self.dirty = true;
            true
        } else {
            self.dirty = false;
            false
        }
    }
}

/// The table as the kernel's `drm_color_lut` array: per entry red, green,
/// blue and a reserved zero, 16 bits each in host byte order.
pub fn color_lut_bytes(table: &[u16]) -> Vec<u8> {
    let n = table.len() / 3;
    let (red, rest) = table.split_at(n);
    let (green, blue) = rest.split_at(n);
    let mut out = Vec::with_capacity(n * 8);
    for ((&r, &g), &b) in red.iter().zip(green).zip(blue) {
        for v in [r, g, b, 0] {
            out.extend_from_slice(&v.to_ne_bytes());
        }
    }
    out
}

/// A CRTC's gamma LUT.
#[derive(Debug, Clone)]
pub struct Kms {
    crtc: crtc::Handle,
    gamma_lut: property::Handle,
    active: Option<property::Handle>,
    /// Entries per ramp (`GAMMA_LUT_SIZE`).
    pub size: u32,
}

/// A DRM output's gamma: its CRTC's LUT and the bookkeeping.
#[derive(Debug)]
pub struct KmsGamma {
    pub kms: Kms,
    pub state: GammaState,
}

impl KmsGamma {
    /// The CRTC's LUT, if it has one. A LUT another compositor left set is
    /// reset by the output's first frame; one already bypassed costs
    /// nothing (G1, `lit_output_reset`).
    pub fn discover(dev: &impl ControlDevice, crtc: crtc::Handle) -> Option<KmsGamma> {
        let (kms, bypassed) = Kms::discover(dev, crtc)?;
        let state = if bypassed {
            GammaState::bypassed()
        } else {
            GammaState::unknown()
        };
        Some(KmsGamma { kms, state })
    }
}

/// How a gamma commit went out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    /// Nonblocking with a page-flip event: the CRTC is busy until the
    /// event, like a frame.
    Flip,
    /// The CRTC is off: committed at once, no event.
    Done,
}

impl Kms {
    /// The CRTC's `GAMMA_LUT` (atomic drivers only), and whether the kernel
    /// bypasses it now (`GAMMA_LUT` = 0).
    pub fn discover(dev: &impl ControlDevice, crtc: crtc::Handle) -> Option<(Kms, bool)> {
        let props = dev.get_properties(crtc).ok()?;
        let (mut lut, mut size, mut active) = (None, None, None);
        for (&handle, &value) in &props {
            let Ok(info) = dev.get_property(handle) else {
                continue;
            };
            match info.name().to_bytes() {
                b"GAMMA_LUT" if matches!(info.value_type(), property::ValueType::Blob) => {
                    lut = Some((handle, value))
                }
                b"GAMMA_LUT_SIZE" => size = u32::try_from(value).ok(),
                b"ACTIVE" => active = Some(handle),
                _ => {}
            }
        }
        let (gamma_lut, current) = lut?;
        let size = size.filter(|&s| s > 0)?;
        Some((
            Kms {
                crtc,
                gamma_lut,
                active,
                size,
            },
            current == 0,
        ))
    }

    fn crtc_on(&self, dev: &impl ControlDevice) -> io::Result<bool> {
        let Some(active) = self.active else {
            return Ok(true);
        };
        let props = dev.get_properties(self.crtc)?;
        Ok(props
            .iter()
            .find(|(h, _)| **h == active)
            .is_none_or(|(_, &v)| v != 0))
    }

    /// Sets `GAMMA_LUT` to `table` (`None`: bypass). An active CRTC gets a
    /// nonblocking commit with a page-flip event (call only with no flip
    /// of ours pending); an off one, which refuses events, a blocking
    /// commit that has no flip to wait for.
    pub fn commit<D: ControlDevice + AsFd>(
        &self,
        dev: &D,
        table: Option<&[u16]>,
    ) -> io::Result<Sent> {
        let on = self.crtc_on(dev)?;
        let blob = match table {
            Some(t) => {
                if t.len() != self.size as usize * 3 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "gamma table of the wrong size",
                    ));
                }
                let mut bytes = color_lut_bytes(t);
                drm_ffi::mode::create_property_blob(dev.as_fd(), &mut bytes)?.blob_id
            }
            None => 0,
        };
        let mut req = AtomicModeReq::new();
        req.add_property(
            self.crtc,
            self.gamma_lut,
            property::Value::Blob(u64::from(blob)),
        );
        let flags = if on {
            AtomicCommitFlags::NONBLOCK | AtomicCommitFlags::PAGE_FLIP_EVENT
        } else {
            AtomicCommitFlags::empty()
        };
        let res = dev.atomic_commit(flags, req);
        if blob != 0 {
            // The CRTC state holds its own reference to the blob.
            let _ = drm_ffi::mode::destroy_property_blob(dev.as_fd(), blob);
        }
        res.map(|()| if on { Sent::Flip } else { Sent::Done })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(n: usize, f: impl Fn(usize) -> u16) -> Table {
        (0..3 * n).map(f).collect::<Vec<_>>().into()
    }

    #[test]
    fn lut_bytes_interleave_the_ramps() {
        let t = table(2, |i| [1, 2, 10, 20, 100, 200][i]);
        let words: Vec<u16> = color_lut_bytes(&t)
            .chunks_exact(2)
            .map(|c| u16::from_ne_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(words, [1, 10, 100, 0, 2, 20, 200, 0]);
    }

    #[test]
    fn lit_output_resets_once() {
        let mut g = GammaState::unknown();
        assert_eq!(g.due(), Some(None));
        g.committed();
        assert_eq!(g.due(), None);
        assert!(!g.is_dirty());
    }

    #[test]
    fn bypassed_output_does_nothing() {
        let mut g = GammaState::bypassed();
        assert!(!g.is_dirty());
        assert_eq!(g.due(), None);
        assert!(!g.set(None));
    }

    #[test]
    fn resent_table_costs_nothing() {
        let mut g = GammaState::bypassed();
        let t = table(4, |i| i as u16);
        assert!(g.set(Some(t.clone())));
        assert_eq!(g.due(), Some(Some(t.clone())));
        g.committed();
        // gammastep's 5 s resend: a new allocation with the same entries.
        assert!(!g.set(Some(table(4, |i| i as u16))));
        assert!(!g.is_dirty());
    }

    #[test]
    fn tables_within_a_frame_coalesce() {
        let mut g = GammaState::bypassed();
        let a = table(4, |_| 1);
        let b = table(4, |_| 2);
        assert!(g.set(Some(a)));
        assert!(g.set(Some(b.clone())));
        assert_eq!(g.due(), Some(Some(b)));
        g.committed();
        // A→B→A within one frame: the display already shows A.
        let a = table(4, |_| 1);
        g.set(Some(a.clone()));
        g.committed();
        assert!(g.set(Some(table(4, |_| 3))));
        assert!(g.set(Some(a)));
        assert_eq!(g.due(), None);
        assert!(!g.is_dirty());
    }

    #[test]
    fn release_restores_bypass() {
        let mut g = GammaState::bypassed();
        g.set(Some(table(4, |_| 7)));
        g.due();
        g.committed();
        assert!(g.set(None));
        assert_eq!(g.due(), Some(None));
    }

    #[test]
    fn resume_recommits() {
        let mut g = GammaState::bypassed();
        let t = table(4, |_| 9);
        g.set(Some(t.clone()));
        g.due();
        g.committed();
        g.forget();
        assert_eq!(g.due(), Some(Some(t)));
    }

    #[test]
    fn busy_keeps_the_commit_due() {
        let mut g = GammaState::bypassed();
        let t = table(4, |_| 5);
        g.set(Some(t.clone()));
        assert!(g.due().is_some());
        // EBUSY: neither committed nor failed.
        assert_eq!(g.due(), Some(Some(t)));
    }

    #[test]
    fn failure_falls_back_once() {
        let mut g = GammaState::bypassed();
        g.set(Some(table(4, |_| 4)));
        g.due();
        g.committed();
        g.set(Some(table(4, |_| 5)));
        g.due();
        assert!(g.failed(), "the client's table was dropped");
        assert_eq!(g.due(), Some(None));
        assert!(!g.failed(), "bypass failed too: give up");
        assert!(!g.is_dirty());
    }
}

//! wlr-gamma-control-unstable-v1 (gammastep, wlsunset and other night-light
//! tools), with wlroots' semantics: one control per output and the first
//! one wins, `gamma_size` at once, the table read with one nonblocking
//! `pread`, `invalid_gamma` for a short table, and the display's own table
//! back when the control goes (destroyed, or its client exits). An unplugged
//! output or a commit the display refused sends `failed`.
//!
//! A table only reaches the backend's per-output `GammaState`
//! (`backend/gamma.rs`); the backend commits it at the output's next frame
//! start, and only if it differs from what the display holds. Proofs:
//! `proofs/Gamma.lean`.

use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;

use smithay::output::Output;
use smithay::reexports::rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use smithay::reexports::wayland_protocols_wlr::gamma_control::v1::server::zwlr_gamma_control_manager_v1::{
    self, ZwlrGammaControlManagerV1,
};
use smithay::reexports::wayland_protocols_wlr::gamma_control::v1::server::zwlr_gamma_control_v1::{
    self, ZwlrGammaControlV1,
};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};

use crate::backend::gamma::Table;
use crate::state::State;

/// The controls that hold an output.
#[derive(Debug, Default)]
pub struct GammaControls {
    controls: Vec<(Output, ZwlrGammaControlV1)>,
}

impl GammaControls {
    pub fn new(dh: &DisplayHandle) -> GammaControls {
        dh.create_global::<State, ZwlrGammaControlManagerV1, _>(1, ());
        GammaControls::default()
    }

    fn holds(&self, control: &ZwlrGammaControlV1) -> Option<Output> {
        self.controls
            .iter()
            .find(|(_, c)| c == control)
            .map(|(o, _)| o.clone())
    }

    fn release(&mut self, control: &ZwlrGammaControlV1) {
        self.controls.retain(|(_, c)| c != control);
    }
}

/// Reads a client's table: `size` entries for each of red, green and blue.
/// `Ok(None)` when the file is too short (the protocol error).
fn read_table(fd: OwnedFd, size: u32) -> std::io::Result<Option<Table>> {
    // Never block the compositor on a client's file.
    let flags = fcntl_getfl(fd.as_fd())?;
    fcntl_setfl(fd.as_fd(), flags | OFlags::NONBLOCK)?;
    let file = File::from(fd);
    let mut bytes = vec![0u8; size as usize * 3 * 2];
    match file.read_exact_at(&mut bytes, 0) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    Ok(Some(
        bytes
            .chunks_exact(2)
            .map(|c| u16::from_ne_bytes([c[0], c[1]]))
            .collect::<Vec<_>>()
            .into(),
    ))
}

/// The table a client last set on an output (`None`: none), kept to
/// compose with its ICC curves and RGB range.
#[derive(Default)]
struct ClientTable(std::cell::RefCell<Option<Table>>);

/// A full-range code (of 65535) in limited range, 16 to 235 of 255: the LUT applies after
/// blending, to the values sent, so it is exact.
pub fn limited(v: u16) -> u16 {
    (16 * 257 + u32::from(v) * (219 * 257) / 65535) as u16
}

/// One ramp of a table at code `v` (of 65535), interpolated.
fn ramp_at(ramp: &[u16], v: u16) -> u16 {
    match ramp.len() {
        0 => v,
        1 => ramp[0],
        n => {
            let p = u64::from(v) * (n as u64 - 1);
            let (i, f) = ((p / 65535) as usize, p % 65535);
            if i + 1 >= n {
                return ramp[n - 1];
            }
            let (a, b) = (u64::from(ramp[i]), u64::from(ramp[i + 1]));
            ((a * (65535 - f) + b * f + 32767) / 65535) as u16
        }
    }
}

/// The table an output gets, `size` entries per ramp: the ICC profile's
/// curves, then the client's table, then a limited range. `None` (the
/// display's own) when there is none of them; the client's table alone
/// is sent as it is.
pub fn compose(size: usize, icc: Option<&[u16]>, client: Option<&Table>, limited_range: bool) -> Option<Table> {
    if icc.is_none() && !limited_range {
        return client.cloned();
    }
    let size = size.max(2);
    let mut t: Vec<u16> = match icc {
        Some(t) => t.to_vec(),
        None => (0..3)
            .flat_map(|_| (0..size).map(move |i| (i * 65535 / (size - 1)) as u16))
            .collect(),
    };
    if let Some(c) = client {
        let n = c.len() / 3;
        let per = t.len() / 3;
        for (i, v) in t.iter_mut().enumerate() {
            let ch = (i / per.max(1)).min(2);
            *v = ramp_at(&c[ch * n..(ch + 1) * n], *v);
        }
    }
    if limited_range {
        for v in &mut t {
            *v = limited(*v);
        }
    }
    Some(t.into())
}

impl State {
    /// Sets the client's gamma table for `output` (`None`: none).
    pub fn gamma_set(&mut self, output: &Output, table: Option<Table>) {
        output.user_data().insert_if_missing(ClientTable::default);
        if let Some(c) = output.user_data().get::<ClientTable>() {
            *c.0.borrow_mut() = table;
        }
        self.gamma_reapply(output);
    }

    /// Hook: `output` was lit, or its ICC profile, RGB range or client
    /// table changed: its table again ([`compose`]), and a frame when it
    /// changed (the backend commits at the frame start).
    pub fn gamma_reapply(&mut self, output: &Output) {
        let client = output
            .user_data()
            .get::<ClientTable>()
            .and_then(|c| c.0.borrow().clone());
        let limited_range = self
            .config
            .output(&output.name())
            .is_some_and(|c| c.rgb_range == caelum_config::RgbRange::Limited);
        let size = self.backend.gamma_size(output) as usize;
        let icc = if size > 1 { crate::icc::lut(output, size) } else { None };
        let table = if size > 1 || client.is_some() {
            compose(size, icc.as_deref(), client.as_ref(), limited_range)
        } else {
            None
        };
        if self.backend.set_gamma(output, table) {
            self.queue_redraw(output);
        }
    }

    /// Hook: `output`'s control ends with `failed`, because the display
    /// refused its table (backends; the backend has already fallen back to
    /// the display's own table) or the output is gone
    /// (`State::remove_output`).
    pub fn gamma_fail(&mut self, output: &Output) {
        let gamma = &mut self.protocols.gamma;
        if let Some(i) = gamma.controls.iter().position(|(o, _)| o == output) {
            let (_, control) = gamma.controls.remove(i);
            control.failed();
        }
    }
}

impl GlobalDispatch<ZwlrGammaControlManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrGammaControlManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::simple::unsandboxed(&client)
    }
}

impl Dispatch<ZwlrGammaControlManagerV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        _: &ZwlrGammaControlManagerV1,
        request: zwlr_gamma_control_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        let zwlr_gamma_control_manager_v1::Request::GetGammaControl { id, output } = request else {
            return;
        };
        let control = data_init.init(id, ());
        let Some(output) = Output::from_resource(&output) else {
            control.failed();
            return;
        };
        let size = state.backend.gamma_size(&output);
        let gamma = &mut state.protocols.gamma;
        if size == 0 || gamma.controls.iter().any(|(o, _)| o == &output) {
            control.failed();
            return;
        }
        tracing::info!(output = output.name(), size, "gamma control taken");
        gamma.controls.push((output, control.clone()));
        control.gamma_size(size);
    }
}

impl Dispatch<ZwlrGammaControlV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        control: &ZwlrGammaControlV1,
        request: zwlr_gamma_control_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        let zwlr_gamma_control_v1::Request::SetGamma { fd } = request else {
            return;
        };
        // A control that failed is inert; its fd just closes.
        let Some(output) = state.protocols.gamma.holds(control) else {
            return;
        };
        let size = state.backend.gamma_size(&output);
        match read_table(fd, size) {
            Ok(Some(table)) => state.gamma_set(&output, Some(table)),
            Ok(None) => control.post_error(
                zwlr_gamma_control_v1::Error::InvalidGamma,
                "The gamma ramps don't have the correct size",
            ),
            Err(e) => {
                tracing::warn!(output = output.name(), "reading a gamma table: {e}");
                control.failed();
                state.protocols.gamma.release(control);
                state.gamma_set(&output, None);
            }
        }
    }

    fn destroyed(state: &mut State, _: ClientId, control: &ZwlrGammaControlV1, _: &()) {
        if let Some(output) = state.protocols.gamma.holds(control) {
            tracing::info!(output = output.name(), "gamma control released");
            state.protocols.gamma.release(control);
            state.gamma_set(&output, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;

    #[test]
    fn limited_range_ends() {
        // Black to 16, white to 235 (of 255), as 16-bit LUT entries.
        assert_eq!((limited(0), limited(65535)), (16 * 257, 235 * 257));
        assert_eq!(limited(32768) / 257, 125);
        let t = compose(4, None, None, true).unwrap();
        assert_eq!(t.len(), 12);
        assert_eq!(&t[..4], &[4112, limited(21845), limited(43690), 60395]);
        assert_eq!(&t[..4], &t[8..]);
        // A client's table is compressed after it.
        let client: Table = vec![65535, 0, 65535, 0, 65535, 0].into();
        let t = compose(2, None, Some(&client), true).unwrap();
        assert_eq!(&*t, &[60395, 4112, 60395, 4112, 60395, 4112]);
        // Nothing to compose: the display's own, or the client's as is.
        assert_eq!(compose(4, None, None, false), None);
        assert!(Rc::ptr_eq(&compose(2, None, Some(&client), false).unwrap(), &client));
    }

    #[test]
    fn client_table_after_the_profile() {
        // The profile halves every code; the client's table inverts.
        let icc = [0, 16384, 32768, 0, 16384, 32768, 0, 16384, 32768];
        let client: Table = vec![65535, 0, 65535, 0, 65535, 0].into();
        let t = compose(3, Some(&icc), Some(&client), false).unwrap();
        assert_eq!(&t[..3], &[65535, 49151, 32767]);
        assert_eq!(ramp_at(&[0, 1000], 65535), 1000);
        assert_eq!(ramp_at(&[0, 1000, 3000], 49151), 2000);
    }
}

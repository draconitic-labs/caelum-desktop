//! `gamma-probe`: a wlr-gamma-control client for the gamma tests. Not shipped; run it against a
//! headless test compositor. It works through STEPS in order on the first
//! output and prints `<ms since start> <event>` lines:
//!
//! ```text
//! ctl            create a gamma control; prints `gamma_size N` or `failed`
//! set:R,G,B      set a linear ramp scaled by R, G, B (0.0–1.0) on the newest control
//! short          set a table one entry short (a protocol error)
//! destroy        destroy the newest control
//! sleep:MS       wait, dispatching events
//! idle:MS        wait without talking to the compositor
//! ```
//!
//! The process exits after the last step; its controls go with it.

use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_wlr::gamma_control::v1::client::{
    zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1,
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
};

struct Probe {
    start: Instant,
    /// Ramp size per control, in creation order (0 until `gamma_size`).
    sizes: Vec<(ZwlrGammaControlV1, u32)>,
}

impl Probe {
    fn say(&self, what: &str) {
        println!("{} {what}", self.start.elapsed().as_millis());
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Probe {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Probe: ignore wl_output::WlOutput);
delegate_noop!(Probe: ZwlrGammaControlManagerV1);

impl Dispatch<ZwlrGammaControlV1, ()> for Probe {
    fn event(
        state: &mut Self,
        control: &ZwlrGammaControlV1,
        event: zwlr_gamma_control_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_gamma_control_v1::Event::GammaSize { size } => {
                if let Some(e) = state.sizes.iter_mut().find(|(c, _)| c == control) {
                    e.1 = size;
                }
                state.say(&format!("gamma_size {size}"));
            }
            zwlr_gamma_control_v1::Event::Failed => state.say("failed"),
            _ => {}
        }
    }
}

/// A memfd holding `entries` u16 values: three linear ramps of `size`
/// scaled by `scale`, cut to `entries` values.
fn table_fd(size: u32, scale: [f64; 3], entries: usize) -> OwnedFd {
    // SAFETY: plain memfd_create with a static name.
    let raw = unsafe { libc::memfd_create(c"gamma".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(raw >= 0, "memfd_create");
    // SAFETY: `raw` is a fresh fd nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let n = size as usize;
    let mut bytes = Vec::with_capacity(entries * 2);
    for s in scale {
        for i in 0..n {
            let v = (i as f64 / (n - 1).max(1) as f64 * 65535.0 * s).round() as u16;
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
    }
    bytes.truncate(entries * 2);
    let mut file = std::fs::File::from(fd);
    file.write_all(&bytes).expect("writing the table");
    OwnedFd::from(file)
}

fn main() {
    let steps: Vec<String> = std::env::args().skip(1).collect();
    let conn = Connection::connect_to_env().expect("WAYLAND_DISPLAY");
    let (globals, mut queue) = registry_queue_init::<Probe>(&conn).expect("registry");
    let qh = queue.handle();
    let output: wl_output::WlOutput = globals.bind(&qh, 1..=4, ()).expect("no wl_output");
    let manager: ZwlrGammaControlManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .expect("no zwlr_gamma_control_manager_v1");
    let mut probe = Probe {
        start: Instant::now(),
        sizes: Vec::new(),
    };
    queue.roundtrip(&mut probe).expect("roundtrip");
    for step in &steps {
        let (verb, arg) = step.split_once(':').unwrap_or((step, ""));
        match verb {
            "ctl" => {
                let c = manager.get_gamma_control(&output, &qh, ());
                probe.sizes.push((c, 0));
                queue.roundtrip(&mut probe).expect("roundtrip");
            }
            "set" | "short" => {
                let (c, size) = probe.sizes.last().cloned().expect("no control");
                let scale: Vec<f64> = if verb == "set" {
                    arg.split(',').map(|v| v.parse().expect("R,G,B")).collect()
                } else {
                    vec![1.0; 3]
                };
                let entries = 3 * size as usize - usize::from(verb == "short");
                let fd = table_fd(size, [scale[0], scale[1], scale[2]], entries);
                c.set_gamma(fd.as_fd());
                probe.say(&format!("sent {step}"));
                let _ = conn.flush();
            }
            "destroy" => {
                let (c, _) = probe.sizes.pop().expect("no control");
                c.destroy();
                probe.say("destroyed");
                let _ = conn.flush();
            }
            "idle" => std::thread::sleep(Duration::from_millis(arg.parse().expect("MS"))),
            "sleep" => {
                let until = Instant::now() + Duration::from_millis(arg.parse().expect("MS"));
                while Instant::now() < until {
                    if queue.roundtrip(&mut probe).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            _ => panic!("unknown step {step}"),
        }
        if let Err(e) = queue.roundtrip(&mut probe) {
            probe.say(&format!("error {e}"));
            if let Some(err) = conn.protocol_error() {
                probe.say(&format!("protocol_error {} {}", err.code, err.message));
            }
            return;
        }
    }
    probe.say("done");
}

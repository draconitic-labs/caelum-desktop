//! `brightness-provider`: a stand-in for a process that sets monitor
//! brightness (the shell's DDC/CI, powerdevil), registering one device
//! through `kde_external_brightness_v1`. Not shipped; it writes to no
//! monitor. For the Display page tests against a headless compositor.
//!
//! ```text
//! brightness-provider internal MAX OBSERVED [ddc]   an internal panel's device
//! brightness-provider EDID_B64 MAX OBSERVED [ddc]   an external monitor's
//! ```
//!
//! Prints `<ms> requested V` for each value the compositor asks for. Reads
//! `observe V` lines on stdin (the monitor changed by itself: observed
//! value, commit) and ends on `quit` or end of input.

use std::io::BufRead;
use std::time::Instant;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};

#[allow(
    dead_code,
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    unused_imports,
    unused_variables,
    clippy::all,
    clippy::pedantic
)]
mod proto {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/kde-external-brightness-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/kde-external-brightness-v1.xml");
}

use proto::kde_external_brightness_device_v1::{self as device_v1, KdeExternalBrightnessDeviceV1};
use proto::kde_external_brightness_v1::KdeExternalBrightnessV1;

struct App {
    start: Instant,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        _: &mut App,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<KdeExternalBrightnessV1, ()> for App {
    fn event(
        _: &mut App,
        _: &KdeExternalBrightnessV1,
        _: <KdeExternalBrightnessV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<KdeExternalBrightnessDeviceV1, ()> for App {
    fn event(
        app: &mut App,
        _: &KdeExternalBrightnessDeviceV1,
        event: device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let device_v1::Event::RequestedBrightness { value } = event;
        println!("{} requested {value}", app.start.elapsed().as_millis());
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [id, max, observed, rest @ ..] = &args[..] else {
        eprintln!("usage: brightness-provider internal|EDID_B64 MAX OBSERVED [ddc]");
        std::process::exit(2);
    };
    let (Ok(max), Ok(observed)) = (max.parse::<u32>(), observed.parse::<u32>()) else {
        eprintln!("MAX and OBSERVED are numbers");
        std::process::exit(2);
    };
    let conn = Connection::connect_to_env().expect("wayland");
    let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry");
    let qh = queue.handle();
    let manager: KdeExternalBrightnessV1 = globals.bind(&qh, 3..=3, ()).expect("kde_external_brightness_v1 v3");
    let device = manager.create_brightness_control(&qh, ());
    if id == "internal" {
        device.set_internal(1);
    } else {
        device.set_internal(0);
        device.set_edid(id.clone());
    }
    device.set_max_brightness(max);
    device.set_observed_brightness(observed);
    device.set_uses_ddc_ci(u32::from(rest.first().is_some_and(|r| r == "ddc")));
    device.commit();
    conn.flush().expect("flush");
    println!("0 registered");
    let (dev, c) = (device.clone(), conn.clone());
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            match line.split_whitespace().collect::<Vec<_>>()[..] {
                ["observe", v] => {
                    if let Ok(v) = v.parse() {
                        dev.set_observed_brightness(v);
                        dev.commit();
                        let _ = c.flush();
                    }
                }
                ["quit"] => break,
                _ => {}
            }
        }
        dev.destroy();
        let _ = c.flush();
        std::process::exit(0);
    });
    let mut app = App { start: Instant::now() };
    loop {
        if queue.blocking_dispatch(&mut app).is_err() {
            break;
        }
    }
}

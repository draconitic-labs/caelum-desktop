//! `kde-cast`: a `zkde_screencast_unstable_v1` test client, the requests
//! Spectacle's recorder makes. Not shipped; run it against a headless test
//! compositor with a private PipeWire.
//!
//! ```text
//! kde-cast output NAME POINTER SECS    stream_output (NAME `-`: the first output)
//! kde-cast window UUID POINTER SECS    stream_window
//! kde-cast region X Y W H POINTER SECS stream_region (scale 0: automatic)
//! kde-cast virtual SECS                stream_virtual_output (expected to fail)
//! ```
//!
//! POINTER is `hidden`, `embedded` or `metadata`. Prints `<ms> created
//! NODE`, `<ms> serial S`, `<ms> failed MSG`, `<ms> closed`, then closes
//! the stream after SECS seconds (or at once when it ended).

use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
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
        wayland_scanner::generate_interfaces!("protocols/zkde-screencast-unstable-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/zkde-screencast-unstable-v1.xml");
}

use proto::zkde_screencast_stream_unstable_v1::{
    self as stream_v1, ZkdeScreencastStreamUnstableV1,
};
use proto::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;

struct App {
    start: Instant,
    outputs: Vec<(wl_output::WlOutput, String)>,
    ended: bool,
}

impl App {
    fn say(&self, s: &str) {
        println!("{} {s}", self.start.elapsed().as_millis());
    }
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

impl Dispatch<wl_output::WlOutput, ()> for App {
    fn event(
        app: &mut App,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wl_output::Event::Name { name } = event {
            app.outputs.push((output.clone(), name));
        }
    }
}

impl Dispatch<ZkdeScreencastUnstableV1, ()> for App {
    fn event(
        _: &mut App,
        _: &ZkdeScreencastUnstableV1,
        _: <ZkdeScreencastUnstableV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for App {
    fn event(
        app: &mut App,
        _: &ZkdeScreencastStreamUnstableV1,
        event: stream_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            stream_v1::Event::Created { node } => app.say(&format!("created {node}")),
            stream_v1::Event::Serial {
                object_serial_hi,
                object_serial_low,
            } => {
                let s = (u64::from(object_serial_hi) << 32) | u64::from(object_serial_low);
                app.say(&format!("serial {s}"));
            }
            stream_v1::Event::Failed { error } => {
                app.say(&format!("failed {error}"));
                app.ended = true;
            }
            stream_v1::Event::Closed => {
                app.say("closed");
                app.ended = true;
            }
        }
    }
}

fn pointer(s: &str) -> u32 {
    match s {
        "embedded" => 2,
        "metadata" => 4,
        _ => 1,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = || -> ! {
        eprintln!(
            "usage: kde-cast output NAME|- POINTER SECS | window UUID POINTER SECS | region X Y W H POINTER SECS | virtual SECS"
        );
        std::process::exit(2)
    };
    if args.is_empty() {
        usage();
    }
    let conn = Connection::connect_to_env().expect("wayland connection");
    let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry");
    let qh = queue.handle();
    let mut app = App {
        start: Instant::now(),
        outputs: Vec::new(),
        ended: false,
    };
    let manager: ZkdeScreencastUnstableV1 = globals
        .bind(&qh, 1..=6, ())
        .expect("zkde_screencast_unstable_v1 is not offered");
    app.say(&format!(
        "bound v{}",
        wayland_client::Proxy::version(&manager)
    ));
    for g in globals.contents().clone_list() {
        if g.interface == "wl_output" {
            let _: wl_output::WlOutput = globals.registry().bind(g.name, g.version.min(4), &qh, ());
        }
    }
    queue.roundtrip(&mut app).expect("roundtrip");
    let num = |i: usize| -> i32 {
        args.get(i)
            .and_then(|a| a.parse().ok())
            .unwrap_or_else(|| usage())
    };
    let (stream, secs) = match args[0].as_str() {
        "output" if args.len() == 4 => {
            let output = app
                .outputs
                .iter()
                .find(|(_, n)| args[1] == "-" || *n == args[1])
                .map(|(o, _)| o.clone())
                .unwrap_or_else(|| {
                    eprintln!("no output {}", args[1]);
                    std::process::exit(1)
                });
            (
                manager.stream_output(&output, pointer(&args[2]), &qh, ()),
                num(3),
            )
        }
        "window" if args.len() == 4 => (
            manager.stream_window(args[1].clone(), pointer(&args[2]), &qh, ()),
            num(3),
        ),
        "region" if args.len() == 7 => (
            manager.stream_region(
                num(1),
                num(2),
                num(3) as u32,
                num(4) as u32,
                0.0,
                pointer(&args[5]),
                &qh,
                (),
            ),
            num(6),
        ),
        "virtual" if args.len() == 2 => (
            manager.stream_virtual_output("probe".into(), 800, 600, 1.0, 1, &qh, ()),
            num(1),
        ),
        _ => usage(),
    };
    let deadline = app.start + Duration::from_secs(secs.max(0) as u64);
    while Instant::now() < deadline && !app.ended {
        queue.flush().expect("flush");
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd();
            let mut pfd = libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&fd),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(&mut pfd, 1, 100) };
            if pfd.revents & libc::POLLIN != 0 {
                let _ = guard.read();
            }
        }
        queue.dispatch_pending(&mut app).expect("dispatch");
    }
    if !app.ended {
        stream.close();
        app.say("close sent");
    }
    let _ = queue.roundtrip(&mut app);
}

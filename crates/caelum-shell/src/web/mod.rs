//! What the shell asks of a web page instead of a Linux system: windows and
//! requests go to the page as the compositor's own messages, applications
//! are opened by the page, and there are no threads, no bus and no sockets.

use crate::widget::Msg;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

#[link(wasm_import_module = "caelum")]
unsafe extern "C" {
    /// One `caelum_ipc::Request` as JSON.
    fn request(json: *const u8, len: usize);
    /// Open an application: its desktop id, then the files or addresses for
    /// it, one a line.
    fn launch(what: *const u8, len: usize);
    /// Open an address.
    fn open(uri: *const u8, len: usize);
}

thread_local! {
    static PROXY: RefCell<Option<wisp::Proxy<Msg>>> = const { RefCell::new(None) };
    static LINE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

pub fn send_request(r: &caelum_ipc::Request) {
    let json = serde_json::to_string(r).unwrap_or_default();
    // SAFETY: the page reads the text during the call.
    unsafe { request(json.as_ptr(), json.len()) }
}

pub fn launch_app(id: &str, uris: &[String]) {
    let what = format!("{id}\n{}", uris.join("\n"));
    // SAFETY: as above.
    unsafe { launch(what.as_ptr(), what.len()) }
}

pub fn open_address(uri: &str) {
    // SAFETY: as above.
    unsafe { open(uri.as_ptr(), uri.len()) }
}

/// The shell is up: messages from the page go to it from now on.
pub fn connect(proxy: wisp::Proxy<Msg>) {
    PROXY.with(|p| *p.borrow_mut() = Some(proxy));
}

fn send(m: Msg) {
    PROXY.with(|p| {
        if let Some(p) = p.borrow().as_ref() {
            p.send(m)
        }
    });
}

/// Room for the JSON the page passes to [`caelum_events`].
#[unsafe(no_mangle)]
pub extern "C" fn caelum_text(len: usize) -> *mut u8 {
    LINE.with(|l| {
        let mut l = l.borrow_mut();
        *l = vec![0; len];
        l.as_mut_ptr()
    })
}

/// Compositor events, one `caelum_ipc::Event` as JSON a line.
#[unsafe(no_mangle)]
pub extern "C" fn caelum_events() {
    let text = LINE.with(|l| std::mem::take(&mut *l.borrow_mut()));
    let mut events = Vec::new();
    for line in text.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice(line) {
            Ok(e) => events.push(e),
            Err(e) => eprintln!("caelum-shell: {e} in {}", String::from_utf8_lossy(line)),
        }
    }
    send(Msg::Ipc(events));
}

static FINGER: AtomicBool = AtomicBool::new(false);

/// Whether the pointer is a finger, told before each press.
#[unsafe(no_mangle)]
pub extern "C" fn caelum_finger(on: u32) {
    FINGER.store(on != 0, Relaxed);
}

pub fn by_finger() -> bool {
    FINGER.load(Relaxed)
}

/// Something in the desktop folder changed.
#[unsafe(no_mangle)]
pub extern "C" fn caelum_desktop_changed() {
    send(Msg::Icons(crate::desktop_icons::IconsMsg::Changed));
}

/// Runs the shell on the config at `~/.config/caelum/caelum.toml`.
#[unsafe(no_mangle)]
pub extern "C" fn start() {
    let file = caelum_config::paths::config_file();
    let config = caelum_config::Config::load_from(&file).unwrap_or_else(|e| {
        eprintln!("caelum-shell: {e}");
        caelum_config::Config::default()
    });
    let shell = crate::Shell::new(config, None).with_desktop();
    if let Err(e) = wisp::run_until_quit(shell) {
        eprintln!("caelum-shell: {e}");
    }
}

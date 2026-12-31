//! System Settings under Caelum, the main loop's side. Plasma's pages save Plasma's files
//! and call KWin; here:
//!
//! - Plasma's files are watched. A save is imported and diffed against the
//!   last import, and only the settings that changed are merged into
//!   `caelum.toml` (`sync.rs`), which is then reloaded. Programs save
//!   `kdeglobals` for the state of a file dialog and the like, so a thread
//!   reads the files (some 600 times a file is opened or looked up), and
//!   the main loop hears of it only when a setting did change.
//! - The Virtual Desktops, Mouse and Touchpad pages' D-Bus calls
//!   (`settings_dbus.rs`) arrive as [`SettingsCall`]s and are written into
//!   `caelum.toml` the same way.
//! - The D-Bus thread mirrors what those pages read ([`Snapshot`]); the
//!   hooks below send it whenever it changes.
//!
//! All of this runs only where KWin's names are served (`shot.rs`
//! `kwin_start`): in a Caelum session, never nested.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::time::Duration;

use caelum_config::plasma::{Sources, import};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, Mode, PostAction, RegistrationToken};

use super::devices::InputDevice;
use super::sync::{self, Change};
use crate::state::State;
use crate::wm::desktops::DesktopEdit;

/// Quiet time after the last save to a Plasma file before importing: one
/// Apply writes several files.
const SETTLE: Duration = Duration::from_millis(300);

/// What the D-Bus thread mirrors.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// Counts the snapshots in the order the main loop made them. The
    /// D-Bus thread gets an edit's state twice (the answer, the update
    /// channel) on two paths, and never lets an older one replace a newer.
    pub seq: u64,
    pub names: Vec<String>,
    pub rows: u32,
    pub current: u32,
    pub input: caelum_config::Input,
    pub devices: Vec<InputDevice>,
}

impl Snapshot {
    /// The same state, whatever the numbers.
    fn same_state(&self, o: &Snapshot) -> bool {
        (
            &self.names,
            self.rows,
            self.current,
            &self.input,
            &self.devices,
        ) == (&o.names, o.rows, o.current, &o.input, &o.devices)
    }
}

/// A request from the settings pages.
pub enum SettingsCall {
    /// Write `changes` into `caelum.toml` (moving windows for `edit`
    /// first), reload, and answer with the new state.
    Write {
        changes: Vec<Change>,
        edit: Option<DesktopEdit>,
        reply: async_channel::Sender<Result<Snapshot, String>>,
    },
    /// Switch to desktop `index`.
    Switch(u32),
    /// `org.kde.KWin.reconfigure`: Plasma's files are read again now.
    Reconfigure(async_channel::Sender<()>),
}

/// The main loop's settings state.
#[derive(Default)]
pub struct Settings {
    /// To the D-Bus thread; `None` until [`State::kwin_settings_start`].
    updates: Option<async_channel::Sender<Snapshot>>,
    last: Option<Snapshot>,
    settle: Option<RegistrationToken>,
    /// A thread reads Plasma's files, and one of them was saved since.
    importing: bool,
    again: bool,
    /// Callers of `reconfigure` whose saves the next import will see.
    waiting: Vec<async_channel::Sender<()>>,
    /// The last [`Snapshot::seq`].
    seq: u64,
}

/// The inotify watch on Plasma's config directories.
fn watch(src: &Sources) -> Option<OwnedFd> {
    // SAFETY: plain syscall; a non-negative result is a new descriptor.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` was just returned by inotify_init1 and nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // KConfig creates a missing file by linking an unnamed one in
    // (`O_TMPFILE`): only IN_CREATE names it.
    let mask = libc::IN_CREATE | libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_DELETE;
    for dir in [src.config_home.clone(), src.config_home.join("kdedefaults")] {
        let Ok(c) = CString::new(dir.as_os_str().as_encoded_bytes()) else {
            continue;
        };
        // SAFETY: a valid descriptor and a NUL-terminated path.
        unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), mask) };
    }
    Some(fd)
}

/// Whether the queued inotify events name a file the importer reads.
fn drain(fd: &OwnedFd) -> bool {
    let mut hit = false;
    let mut buf = [0u8; 4096];
    let header = std::mem::size_of::<libc::inotify_event>();
    loop {
        // SAFETY: reads into a buffer we own; the descriptor is non-blocking.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            return hit;
        }
        let n = n as usize;
        let mut off = 0;
        while off + header <= n {
            // SAFETY: the kernel writes whole events; read_unaligned copes
            // with the byte buffer's alignment.
            let ev: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(buf[off..].as_ptr().cast()) };
            let len = ev.len as usize;
            let raw = &buf[(off + header).min(n)..(off + header + len).min(n)];
            let name = raw.split(|b| *b == 0).next().unwrap_or(&[]);
            if sync::WATCHED.iter().any(|w| w.as_bytes() == name) {
                hit = true;
            }
            off += header + len;
        }
    }
}

fn snapshot_file() -> PathBuf {
    caelum_config::paths::state_dir().join("plasma-import.toml")
}

/// An import of Plasma's files, and the settings in it to merge.
struct Found {
    now: toml::Value,
    changes: Vec<Change>,
}

/// Imports Plasma's files; `None` if nothing changed that is merged since
/// the last import.
fn plasma_changes() -> Option<Found> {
    let now = sync::to_value(&import(&Sources::from_env()).config);
    let before = sync::load_snapshot(&snapshot_file());
    let changes = before
        .as_ref()
        .map_or_else(Vec::new, |b| sync::changes(b, &now));
    if !changes.is_empty() {
        return Some(Found { now, changes });
    }
    if before.as_ref() != Some(&now) {
        save_snapshot(&now);
    }
    None
}

fn save_snapshot(now: &toml::Value) {
    if let Err(e) = sync::save_snapshot(&snapshot_file(), now) {
        tracing::warn!("Plasma settings snapshot: {e}");
    }
}

impl State {
    /// The file System Settings' changes go to.
    pub(crate) fn kwin_config_file(&self) -> PathBuf {
        self.config_path
            .clone()
            .or_else(|| std::env::var_os("CAELUM_CONFIG").map(PathBuf::from))
            .unwrap_or_else(caelum_config::paths::config_file)
    }

    /// Starts the settings service: merges what changed in Plasma's files
    /// since the last run, watches them, and returns the D-Bus thread's
    /// end of the snapshot channel.
    pub fn kwin_settings_start(&mut self) -> async_channel::Receiver<Snapshot> {
        let (tx, rx) = async_channel::unbounded();
        self.protocols.kwin.settings.updates = Some(tx);
        if plasma_changes().is_some_and(|f| self.kwin_merge(f)) {
            self.kwin_reload();
        }
        if let Some(fd) = watch(&Sources::from_env()) {
            let source = Generic::new(fd, Interest::READ, Mode::Level);
            let inserted = self.loop_handle.insert_source(source, |_, fd, state| {
                if drain(fd) {
                    state.kwin_settle();
                }
                Ok(PostAction::Continue)
            });
            if let Err(e) = inserted {
                tracing::warn!("Plasma settings watch: {e}");
            }
        }
        self.kwin_settings_changed();
        rx
    }

    /// (Re)starts the quiet period before importing Plasma's files.
    fn kwin_settle(&mut self) {
        if let Some(t) = self.protocols.kwin.settings.settle.take() {
            self.loop_handle.remove(t);
        }
        let token = self
            .loop_handle
            .insert_source(Timer::from_duration(SETTLE), |_, _, state| {
                state.protocols.kwin.settings.settle = None;
                state.kwin_import();
                TimeoutAction::Drop
            });
        self.protocols.kwin.settings.settle = token.ok();
    }

    /// Has a thread read Plasma's files, then merges what changed. One
    /// thread at a time: each compares with what the last one left.
    fn kwin_import(&mut self) {
        let settings = &mut self.protocols.kwin.settings;
        if settings.importing {
            settings.again = true;
            return;
        }
        settings.importing = true;
        let callers = std::mem::take(&mut settings.waiting);
        self.ask(plasma_changes, move |state, found| {
            let wrote = found.flatten().is_some_and(|f| state.kwin_merge(f));
            if wrote || !callers.is_empty() {
                state.kwin_reload();
            }
            for reply in callers {
                let _ = reply.try_send(());
            }
            let settings = &mut state.protocols.kwin.settings;
            settings.importing = false;
            if std::mem::take(&mut settings.again) {
                state.kwin_import();
            }
        });
    }

    /// Merges `changes`, found by [`plasma_changes`], into `caelum.toml`; whether the file changed.
    fn kwin_merge(&mut self, Found { now, changes }: Found) -> bool {
        let file = self.kwin_config_file();
        match sync::apply_file(&file, &changes) {
            Ok(wrote) => {
                if wrote {
                    let keys: Vec<String> = changes.iter().map(|c| c.path.join(".")).collect();
                    tracing::info!("from Plasma's settings: {}", keys.join(", "));
                }
                save_snapshot(&now);
                wrote
            }
            // The snapshot stays: the next save tries the same change again.
            Err(e) => {
                tracing::warn!("Plasma settings: {e}");
                false
            }
        }
    }

    fn kwin_reload(&mut self) {
        if let Err(e) = self.reload_config() {
            tracing::warn!("reload after a settings change: {e}");
        }
    }

    pub fn kwin_settings_call(&mut self, call: SettingsCall) {
        match call {
            SettingsCall::Write {
                changes,
                edit,
                reply,
            } => {
                let file = self.kwin_config_file();
                let r = sync::apply_file(&file, &changes).and_then(|_| match edit {
                    Some(e) => self.wm_desktops_edit(e),
                    None => self.reload_config(),
                });
                let _ = reply.try_send(r.map(|()| self.kwin_snapshot()));
            }
            SettingsCall::Switch(index) => {
                if index < self.wm_desktop_count() {
                    self.wm_switch_desktop(index);
                }
            }
            SettingsCall::Reconfigure(reply) => {
                self.protocols.kwin.settings.waiting.push(reply);
                self.kwin_import();
            }
        }
    }

    fn kwin_snapshot(&mut self) -> Snapshot {
        self.protocols.kwin.settings.seq += 1;
        Snapshot {
            seq: self.protocols.kwin.settings.seq,
            names: self.wm_desktop_infos().into_iter().map(|d| d.name).collect(),
            rows: self.config.windows.desktop_rows,
            current: self.wm.desktop,
            input: self.config.input.clone(),
            devices: self.backend.input_devices(),
        }
    }

    /// Hook (desktops, the config or the input devices changed): the D-Bus
    /// thread gets the new state.
    pub fn kwin_settings_changed(&mut self) {
        if self.protocols.kwin.settings.updates.is_none() {
            return;
        }
        let snap = self.kwin_snapshot();
        let last = self.protocols.kwin.settings.last.as_ref();
        if last.is_some_and(|l| l.same_state(&snap)) {
            return;
        }
        if let Some(tx) = &self.protocols.kwin.settings.updates {
            let _ = tx.try_send(snap.clone());
        }
        self.protocols.kwin.settings.last = Some(snap);
    }
}

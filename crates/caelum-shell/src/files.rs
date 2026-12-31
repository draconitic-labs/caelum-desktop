//! Where the shell keeps its own files, and writing them safely.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}

/// `$XDG_CACHE_HOME/caelum` (`~/.cache/caelum`).
pub fn cache_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("caelum")
}

/// `$XDG_STATE_HOME/caelum` (`~/.local/state/caelum`).
pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("caelum")
}

/// Writes `bytes` to `path` through a temporary file in the same directory
/// and a rename, so a reader never sees half a file. The file is private
/// to the user (0600).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = dir.join(name);
    let result = (|| {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        o.mode(0o600);
        let mut f = o.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Writes `bytes` to `path` ([`write_atomic`]), or removes it (`None`), on
/// a thread: creating a file waits while the file system commits, which
/// takes a busy disk 0.1 s and more. Files change in the order asked.
pub fn save(path: PathBuf, bytes: Option<Vec<u8>>) {
    #[cfg(target_os = "wasi")]
    {
        let _ = match bytes {
            Some(b) => write_atomic(&path, &b),
            None => std::fs::remove_file(&path),
        };
    }
    #[cfg(not(target_os = "wasi"))]
    save_beside(path, bytes)
}

#[cfg(not(target_os = "wasi"))]
fn save_beside(path: PathBuf, bytes: Option<Vec<u8>>) {
    let mut q = lock(&SAVES.0);
    q.0.push_back((path, bytes));
    if q.1 {
        return;
    }
    let started = crate::thread::Builder::new()
        .name("caelum-save".into())
        .spawn(|| {
            loop {
                let next = {
                    let mut q = lock(&SAVES.0);
                    let next = q.0.pop_front();
                    q.1 = next.is_some();
                    next
                };
                let Some((path, bytes)) = next else { break };
                let done = match bytes {
                    Some(b) => write_atomic(&path, &b),
                    None => std::fs::remove_file(&path),
                };
                match done {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        eprintln!("caelum-shell: {}: {e}", path.display());
                    }
                    _ => {}
                }
            }
            SAVES.1.notify_all();
        });
    q.1 = started.is_ok();
}

#[cfg(not(target_os = "wasi"))]
type Saves = (VecDeque<(PathBuf, Option<Vec<u8>>)>, bool);

/// What [`save`] has still to write, and whether its thread runs.
#[cfg(not(target_os = "wasi"))]
static SAVES: (Mutex<Saves>, Condvar) = (Mutex::new((VecDeque::new(), false)), Condvar::new());

/// Waits until everything given to [`save`] is written.
pub fn saved() {
    #[cfg(not(target_os = "wasi"))]
    {
    let q = lock(&SAVES.0);
    drop(
        SAVES
            .1
            .wait_while(q, |q| q.1)
            .unwrap_or_else(|e| e.into_inner()),
    );
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long a view waits for a file before it draws without it. Files are
/// read in a fraction of this; the rest is a drive that sleeps or hangs.
pub const PATIENCE: Duration = Duration::from_millis(if cfg!(test) { 10_000 } else { 8 });

/// What views show from files that may be slow to answer (an AppImage's
/// mount, a removable or network drive), each read once on a thread.
pub struct Soon<K, V> {
    slots: Mutex<Option<HashMap<K, Slot<V>>>>,
    ready: Condvar,
}

enum Slot<V> {
    /// Being read; `late` once a view has drawn without it.
    Reading {
        late: bool,
    },
    Ready(V),
}

impl<K: Eq + Hash + Clone + Send + 'static, V: Clone + Send + 'static> Soon<K, V> {
    /// How many results are kept. Some applications write a new file for
    /// every icon they show.
    const MAX: usize = 256;

    #[allow(clippy::new_without_default)]
    pub const fn new() -> Soon<K, V> {
        Soon {
            slots: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    /// `make(key)`, kept from the first time. `None` when it takes longer
    /// than [`PATIENCE`]: the shell redraws once it is there.
    pub fn get(&'static self, key: K, make: impl FnOnce(&K) -> V + Send + 'static) -> Option<V> {
        self.get_within(PATIENCE, key, make)
    }

    fn get_within(
        &'static self,
        patience: Duration,
        key: K,
        make: impl FnOnce(&K) -> V + Send + 'static,
    ) -> Option<V> {
        #[cfg(target_os = "wasi")]
        {
            let _ = patience;
            if let Some(Slot::Ready(v)) = lock(&self.slots).get_or_insert_default().get(&key) {
                return Some(v.clone());
            }
            let v = make(&key);
            lock(&self.slots).get_or_insert_default().insert(key, Slot::Ready(v.clone()));
            return Some(v);
        }
        #[cfg(not(target_os = "wasi"))]
        {
        let mut slots = lock(&self.slots);
        let map = slots.get_or_insert_default();
        match map.get(&key) {
            Some(Slot::Ready(v)) => return Some(v.clone()),
            Some(Slot::Reading { .. }) => return None,
            None => {}
        }
        if map.len() >= Self::MAX {
            map.retain(|_, s| matches!(s, Slot::Reading { .. }));
        }
        // While one file is late, the view does not wait for others too.
        let late = map
            .values()
            .any(|s| matches!(s, Slot::Reading { late: true }));
        map.insert(key.clone(), Slot::Reading { late });
        let k = key.clone();
        let read = crate::thread::Builder::new()
            .name("caelum-file".into())
            .spawn(move || {
                let v = make(&k);
                let was = lock(&self.slots)
                    .get_or_insert_default()
                    .insert(k, Slot::Ready(v));
                self.ready.notify_all();
                if let Some(Slot::Reading { late: true }) = was {
                    crate::icons::notify();
                }
            });
        if read.is_err() || late {
            return None;
        }
        let mut slots = self
            .ready
            .wait_timeout_while(slots, patience, |s| {
                matches!(
                    s.as_ref().and_then(|m| m.get(&key)),
                    Some(Slot::Reading { .. })
                )
            })
            .unwrap_or_else(|e| e.into_inner())
            .0;
        match slots.as_mut()?.get_mut(&key)? {
            Slot::Ready(v) => Some(v.clone()),
            Slot::Reading { late } => {
                *late = true;
                None
            }
        }
        }
    }
}

/// A file's contents: mapped, or read into memory ([`read_system`]).
pub enum Bytes {
    Read(Vec<u8>),
    #[cfg(not(target_os = "wasi"))]
    Mapped(*mut libc::c_void, usize),
}

// SAFETY: the mapping is private, read-only and owned.
unsafe impl Send for Bytes {}
// SAFETY: as above; nothing writes through it.
unsafe impl Sync for Bytes {}

impl std::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Bytes::Read(v) => v,
            // SAFETY: a live mapping of this length until drop.
            #[cfg(not(target_os = "wasi"))]
            Bytes::Mapped(p, len) => unsafe { std::slice::from_raw_parts(p.cast(), *len) },
        }
    }
}

#[cfg(not(target_os = "wasi"))]
impl Drop for Bytes {
    fn drop(&mut self) {
        if let Bytes::Mapped(p, len) = *self {
            // SAFETY: exactly the region `mmap` returned.
            unsafe { libc::munmap(p, len) };
        }
    }
}

/// Reads a data file that is kept for long. One that only root can write is
/// mapped, so its pages are shared and the kernel can drop them; anyone
/// else's could be truncated under a mapping, and is copied.
pub fn read_system(path: &Path) -> std::io::Result<Bytes> {
    #[cfg(not(target_os = "wasi"))]
    {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::File::open(path)?;
    let m = file.metadata()?;
    if m.uid() == 0 && m.mode() & 0o022 == 0 && m.is_file() && m.len() > 0 {
        let len = m.len() as usize;
        // SAFETY: a new read-only mapping of an open file.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if p != libc::MAP_FAILED {
            return Ok(Bytes::Mapped(p, len));
        }
    }
    }
    std::fs::read(path).map(Bytes::Read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    #[test]
    fn a_file_that_does_not_answer_holds_no_view_up() {
        static FILES: Soon<&str, u32> = Soon::new();
        let within = Duration::from_millis(50);
        assert_eq!(FILES.get("ready", |_| 1), Some(1));
        assert_eq!(FILES.get("ready", |_| 2), Some(1), "read once");

        let (answer, asked) = mpsc::channel::<()>();
        let t = Instant::now();
        let slow = FILES.get_within(within, "slow", move |_| {
            let _ = asked.recv();
            3
        });
        assert_eq!(slow, None);
        // Neither the same file nor another is waited for meanwhile.
        for k in ["slow", "b", "c", "d", "e", "f"] {
            FILES.get_within(Duration::from_secs(10), k, |_| {
                crate::thread::sleep(Duration::from_millis(300));
                4
            });
        }
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        answer.send(()).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while FILES.get("slow", |_| 5).is_none() && Instant::now() < until {
            crate::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(FILES.get("slow", |_| 5), Some(3));
    }

    #[test]
    fn saves_land_in_the_order_asked() {
        let f = crate::sensors::scratch_dir("files-save").join("state");
        for n in 0..50 {
            save(f.clone(), Some(format!("{n}").into_bytes()));
        }
        saved();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "49");
        save(f.clone(), None);
        save(f.clone(), None);
        saved();
        assert!(!f.exists());
    }
}

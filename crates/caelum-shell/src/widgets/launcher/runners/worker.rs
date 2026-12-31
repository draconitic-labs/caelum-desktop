//! What the runners that answer off the UI thread share: a thread that
//! takes the newest query, and the C libraries they use when installed.

use super::Match;
use std::ffi::{CString, c_void};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Where a runner's matches go, once.
pub type Reply = Box<dyn FnOnce(Vec<Match>) + Send>;

type Slot = (Mutex<Option<(String, Reply)>>, Condvar);

/// How long a runner keeps what it loaded after its last query.
pub const KEEP: Duration = Duration::from_secs(60);

/// A runner on its own thread. A query asked while another runs waits,
/// and replaces (answering with nothing) one already waiting: typing
/// fast never queues up stale work.
pub struct Worker(Arc<Slot>);

impl Worker {
    /// Starts the thread; `run` gets the runner's state (dictionaries, a
    /// catalog), which starts empty again once no query came for [`KEEP`].
    pub fn new<S: Default>(
        name: &str,
        run: impl Fn(&mut S, &str) -> Vec<Match> + Send + 'static,
    ) -> Worker {
        let slot: Arc<Slot> = Arc::default();
        let s = slot.clone();
        let started = crate::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut state = S::default();
                loop {
                    let next = s.0.lock().unwrap_or_else(|e| e.into_inner());
                    let (mut next, idle) =
                        s.1.wait_timeout_while(next, KEEP, |n| n.is_none())
                            .unwrap_or_else(|e| e.into_inner());
                    if idle.timed_out() {
                        drop(next);
                        state = S::default();
                        caelum_sysui::memory::trim();
                        next = s.0.lock().unwrap_or_else(|e| e.into_inner());
                        next =
                            s.1.wait_while(next, |n| n.is_none())
                                .unwrap_or_else(|e| e.into_inner());
                    }
                    let job = next.take();
                    drop(next);
                    if let Some((q, reply)) = job {
                        reply(run(&mut state, &q));
                    }
                }
            });
        if let Err(e) = started {
            eprintln!("caelum-shell: launcher: {name}: {e}");
        }
        Worker(slot)
    }

    pub fn ask(&self, q: &str, reply: Reply) {
        let stale = self
            .0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace((q.to_owned(), reply));
        self.0.1.notify_one();
        if let Some((_, r)) = stale {
            r(Vec::new());
        }
    }
}

/// A shared library opened with `dlopen`, never closed.
pub struct Lib(*mut c_void);

// SAFETY: a dlopen handle may be used from any thread.
unsafe impl Send for Lib {}
// SAFETY: as above; dlsym is thread-safe.
unsafe impl Sync for Lib {}

impl Lib {
    pub fn open(name: &str) -> Option<Lib> {
        let name = CString::new(name).ok()?;
        // SAFETY: a valid NUL-terminated name.
        let h = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        (!h.is_null()).then_some(Lib(h))
    }

    /// The symbol `name` (searched in the library and its dependencies).
    ///
    /// # Safety
    ///
    /// `T` must be a function pointer type matching the symbol's C
    /// signature.
    pub unsafe fn get<T: Copy>(&self, name: &str) -> Option<T> {
        const { assert!(size_of::<T>() == size_of::<*mut c_void>()) };
        let name = CString::new(name).ok()?;
        // SAFETY: a live handle and a valid name.
        let p = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        // SAFETY: the caller vouches for `T`; `p` is non-null.
        (!p.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
    }
}

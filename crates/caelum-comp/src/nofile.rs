//! The open-file limit.
//!
//! Clients hand the compositor a descriptor for every buffer pool, fence
//! and clipboard transfer, so a busy session holds many, and with the
//! usual soft limit of 1024 used up nothing works: `accept` fails, and
//! descriptors in client messages are lost. The soft limit is 1024 only
//! for programs that use `select()`, which cannot watch higher numbers;
//! the compositor does not, so it takes the hard limit. Programs it starts
//! get the old limit back.

use std::sync::OnceLock;

static INHERITED: OnceLock<libc::rlimit> = OnceLock::new();

/// Raises the soft limit to the hard one.
pub fn raise() {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: reads this process's limit into a valid struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return;
    }
    let _ = INHERITED.set(lim);
    lim.rlim_cur = lim.rlim_max;
    // SAFETY: sets this process's limit from a valid struct.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } != 0 {
        let e = std::io::Error::last_os_error();
        tracing::warn!("open files: cannot raise the limit: {e}");
    }
}

/// The limit from before [`raise`], for a child to set between fork and
/// exec.
pub fn inherited() -> Option<libc::rlimit> {
    INHERITED.get().copied()
}

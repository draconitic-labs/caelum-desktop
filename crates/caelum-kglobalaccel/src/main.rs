//! `caelum-kglobalaccel`: serves `org.kde.kglobalaccel` in a Caelum session,
//! so global shortcuts that applications register at runtime (KDE
//! applications, and portal clients through KDE's GlobalShortcuts backend)
//! work as in Plasma, where KWin serves it. Started by
//! `caelum-kglobalaccel.service`.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use caelum_config::plasma::Sources;
use caelum_kglobalaccel::daemon::{Daemon, Paths, tracing_warn};

/// SIGTERM and SIGINT as a descriptor, so a stop writes pending changes.
fn signals() -> Option<OwnedFd> {
    // SAFETY: a zeroed sigset is valid input to sigemptyset; the calls only
    // touch the set and this thread's mask.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
    }
}

fn main() {
    let sig = signals();
    let bus = caelum_sysui::bus::session_address();
    let mut d = match Daemon::start(Paths::from_env(), Sources::from_env(), &bus) {
        Ok(d) => d,
        Err(e) => {
            tracing_warn(&e);
            std::process::exit(1);
        }
    };
    loop {
        match d.step(
            Duration::from_secs(60),
            sig.as_ref().map(AsRawFd::as_raw_fd),
        ) {
            Ok(_) => {}
            Err(e) => {
                tracing_warn(&format!("session bus: {e}"));
                d.finish();
                std::process::exit(1);
            }
        }
        if let Some(fd) = &sig {
            let mut info = [0u8; 128];
            // SAFETY: reads into a buffer we own; non-blocking descriptor.
            let n = unsafe { libc::read(fd.as_raw_fd(), info.as_mut_ptr().cast(), info.len()) };
            if n > 0 {
                d.finish();
                return;
            }
        }
    }
}

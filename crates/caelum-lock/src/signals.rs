//! SIGUSR1 from the session means "unlock" (logind's Unlock signal, which
//! only the session's owner or root can send); SIGUSR2 "the password is
//! needed now" (the end of an idle lock's grace period).

use crate::ui::Msg;
use wisp::Proxy;

fn usr1() -> libc::sigset_t {
    // SAFETY: sigemptyset/sigaddset on our own zeroed set.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGUSR1);
        libc::sigaddset(&mut set, libc::SIGUSR2);
        set
    }
}

/// Blocks SIGUSR1 and SIGUSR2 in this thread and every thread started
/// after it; call first in `main`. Until [`forward_unlock`] runs, they stay
/// pending.
pub fn block_unlock() {
    let set = usr1();
    // SAFETY: a valid set; changes only this thread's mask.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
}

/// Turns each SIGUSR1 into [`Msg::Unlock`] and each SIGUSR2 into
/// [`Msg::EndGrace`].
pub fn forward_unlock(proxy: Proxy<Msg>) {
    std::thread::spawn(move || {
        let set = usr1();
        loop {
            let mut sig = 0;
            // SAFETY: waits on a set this thread has blocked.
            if unsafe { libc::sigwait(&set, &mut sig) } == 0 {
                match sig {
                    libc::SIGUSR1 => proxy.send(Msg::Unlock),
                    libc::SIGUSR2 => proxy.send(Msg::EndGrace),
                    _ => {}
                }
            }
        }
    });
}

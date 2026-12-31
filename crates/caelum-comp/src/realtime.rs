//! Real-time priority for the compositor's thread, as KWin takes it
//! (`gainRealTime`: `SCHED_RR | SCHED_RESET_ON_FORK` at the lowest
//! priority, on its main, DRM commit and libinput threads). Caelum reads
//! libinput, renders, commits and serves clients on its one event-loop
//! thread, so that thread is the one to raise: input and frames then go
//! ahead of every ordinary process when the machine is busy. Children
//! (Xwayland, apps it starts) start with normal priority.
//!
//! KWin's binary has `CAP_SYS_NICE`. caelum-comp tries that way first (it
//! works with the capability or an `RLIMIT_RTPRIO`), then asks rtkit on the
//! system bus, as PipeWire does. rtkit grants it only to a process whose
//! `RLIMIT_RTTIME` is at most its `RTTimeUSecMax` (200 ms on Fedora): a
//! real-time thread that runs that long without sleeping gets SIGKILL. A
//! compositor stuck that long freezes the desktop either way, but it must
//! not die of it, so the soft limit is three quarters of the hard one: the
//! kernel sends the thread SIGXCPU there, and [`on_sigxcpu`] puts it back
//! to normal scheduling, which the hard limit does not watch. After
//! [`RETRY`] it asks rtkit again, with the soft limit put back (the kernel
//! raises it by a second at each SIGXCPU, past the hard one).

use crate::BackendKind;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

/// Normal priority this long after a demotion, then ask again.
pub const RETRY: Duration = Duration::from_secs(30);

/// KWin's priority: the lowest real-time one, above every ordinary thread
/// and below PipeWire's audio threads.
const PRIORITY: i32 = 1;

/// The write end of the pipe [`on_sigxcpu`] wakes the rtkit thread with.
static WAKE: AtomicI32 = AtomicI32::new(-1);

#[zbus::proxy(
    interface = "org.freedesktop.RealtimeKit1",
    default_service = "org.freedesktop.RealtimeKit1",
    default_path = "/org/freedesktop/RealtimeKit1"
)]
trait RtKit {
    fn make_thread_realtime(&self, thread: u64, priority: u32) -> zbus::Result<()>;
    #[zbus(property, name = "RTTimeUSecMax")]
    fn rttime_usec_max(&self) -> zbus::Result<i64>;
}

/// Whether to ask: in the real session by default (a nested or headless
/// compositor is a guest), but not in a virtual machine; `CAELUM_REALTIME=1` or `0` decides for any.
pub fn wanted(backend: BackendKind) -> bool {
    match std::env::var("CAELUM_REALTIME").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => backend == BackendKind::Udev && !virtual_machine(),
    }
}

/// In a virtual machine the host may hold the whole machine up for longer
/// than rtkit's limit. The thread is then past the hard limit as it is past
/// the soft one, and the kernel kills the compositor.
fn virtual_machine() -> bool {
    std::fs::read_to_string("/proc/cpuinfo").is_ok_and(|t| {
        let mut flags = t.lines().find(|l| l.starts_with("flags")).unwrap_or("").split_whitespace();
        flags.any(|f| f == "hypervisor")
    })
}

/// Raises the calling thread (the event loop's). rtkit is asked from a
/// thread of its own, so the round trip never holds up a frame.
pub fn start() {
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { libc::gettid() };
    if set_rr(tid) {
        tracing::info!("real-time priority (SCHED_RR {PRIORITY})");
        return;
    }
    unblock_sigxcpu();
    let spawned = std::thread::Builder::new()
        .name("realtime".into())
        .spawn(move || async_io::block_on(through_rtkit(tid)));
    if let Err(e) = spawned {
        tracing::warn!("real-time priority: cannot start a thread: {e}");
    }
}

/// SIGXCPU must reach the calling thread, not wait blocked while it runs
/// into the hard limit.
fn unblock_sigxcpu() {
    // SAFETY: unblocks one signal on the calling thread.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGXCPU);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

/// `SCHED_RR` straight from the kernel: needs `CAP_SYS_NICE` or an
/// `RLIMIT_RTPRIO` of at least [`PRIORITY`].
fn set_rr(tid: libc::pid_t) -> bool {
    let param = libc::sched_param {
        sched_priority: PRIORITY,
    };
    // SAFETY: sets the scheduling policy of a thread of this process.
    unsafe {
        libc::sched_setscheduler(tid, libc::SCHED_RR | libc::SCHED_RESET_ON_FORK, &param) == 0
    }
}

/// The `RLIMIT_RTTIME` for rtkit's maximum (µs): (soft, hard).
pub fn limits(rttime_usec_max: i64) -> (u64, u64) {
    let hard = rttime_usec_max.clamp(1_000, 200_000) as u64;
    (hard / 4 * 3, hard)
}

/// SIGXCPU: the thread reached the soft `RLIMIT_RTTIME`. Back to normal
/// scheduling before the hard limit kills the compositor, and wake the
/// rtkit thread to say so.
extern "C" fn on_sigxcpu(_: libc::c_int) {
    // SAFETY: sched_setscheduler and write are async-signal-safe system
    // calls; errno is put back for the code the signal interrupted. Pid 0
    // is the calling thread, the one the kernel sent the signal to. The
    // flag stays: without CAP_SYS_NICE clearing rtkit's
    // `SCHED_RESET_ON_FORK` is refused (EPERM), and the thread would run
    // on into the hard limit.
    unsafe {
        let errno = *libc::__errno_location();
        let param = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(0, libc::SCHED_OTHER | libc::SCHED_RESET_ON_FORK, &param);
        let fd = WAKE.load(Ordering::Relaxed);
        if fd >= 0 {
            libc::write(fd, b"x".as_ptr().cast(), 1);
        }
        *libc::__errno_location() = errno;
    }
}

/// Installs [`on_sigxcpu`] and returns the pipe's read end.
fn watch_sigxcpu() -> std::io::Result<OwnedFd> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills both descriptors, which are owned from here on.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: as above.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    WAKE.store(write.as_raw_fd(), Ordering::Relaxed);
    // The handler writes to it for the life of the process.
    std::mem::forget(write);
    // SAFETY: installs a handler that makes only async-signal-safe calls.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sigxcpu as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(libc::SIGXCPU, &sa, std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(read)
}

fn set_rttime(soft: u64, hard: u64) -> std::io::Result<()> {
    let lim = libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    };
    // SAFETY: sets a limit of this process from a valid struct.
    if unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &lim) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Blocks until [`on_sigxcpu`] writes.
fn wait_demoted(read: &OwnedFd) {
    let mut b = 0u8;
    // SAFETY: reads one byte into `b` from a pipe this thread owns.
    while unsafe { libc::read(read.as_raw_fd(), (&raw mut b).cast(), 1) } != 1 {
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

async fn through_rtkit(tid: libc::pid_t) {
    let rtkit = async {
        let conn = zbus::Connection::system().await?;
        // rtkit answers Get only, not GetAll.
        RtKitProxy::builder(&conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
    };
    let rtkit = match rtkit.await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("real-time priority: no rtkit: {e}");
            return;
        }
    };
    let max = rtkit.rttime_usec_max().await.unwrap_or(200_000);
    let (soft, hard) = limits(max);
    let demoted = match watch_sigxcpu() {
        Ok(fd) => fd,
        Err(e) => {
            tracing::warn!("real-time priority: no SIGXCPU handler, not asking: {e}");
            return;
        }
    };
    loop {
        if let Err(e) = set_rttime(soft, hard) {
            tracing::warn!("real-time priority: cannot limit RLIMIT_RTTIME: {e}");
            return;
        }
        if let Err(e) = rtkit
            .make_thread_realtime(tid as u64, PRIORITY as u32)
            .await
        {
            tracing::warn!("real-time priority: rtkit refused: {e}");
            return;
        }
        tracing::info!(
            "real-time priority (SCHED_RR {PRIORITY}) through rtkit; back to normal after {} ms without sleeping",
            soft / 1000
        );
        wait_demoted(&demoted);
        tracing::warn!(
            "the compositor ran {} ms without sleeping: normal priority for {}s",
            soft / 1000,
            RETRY.as_secs()
        );
        async_io::Timer::after(RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_stay_under_rtkits() {
        assert_eq!(limits(200_000), (150_000, 200_000));
        // A larger allowance is not taken: a stuck frame is not worth more.
        assert_eq!(limits(5_000_000), (150_000, 200_000));
        assert_eq!(limits(100_000), (75_000, 100_000));
        assert_eq!(limits(-1), (750, 1_000));
    }

    #[test]
    fn only_the_real_session_asks_by_default() {
        if std::env::var_os("CAELUM_REALTIME").is_none() {
            assert!(wanted(BackendKind::Udev));
            assert!(!wanted(BackendKind::Headless));
            assert!(!wanted(BackendKind::Winit));
        }
    }

    /// The safety net under rtkit's watchdog, for real: this thread gets
    /// real-time priority from rtkit, spins past the soft limit, and is
    /// demoted by the handler instead of killed at the hard one, twice.
    /// Needs rtkit and an active session: `cargo test -p caelum-comp
    /// realtime -- --ignored`.
    #[test]
    #[ignore]
    fn sigxcpu_demotes_instead_of_killing() {
        async_io::block_on(async {
            let conn = zbus::Connection::system().await.unwrap();
            let rtkit = RtKitProxy::builder(&conn)
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap();
            let (soft, hard) = limits(rtkit.rttime_usec_max().await.unwrap());
            let demoted = watch_sigxcpu().unwrap();
            unblock_sigxcpu();
            // SAFETY: gettid has no preconditions.
            let tid = unsafe { libc::gettid() };
            for round in 0..2 {
                set_rttime(soft, hard).unwrap();
                rtkit.make_thread_realtime(tid as u64, 1).await.unwrap();
                // SAFETY: reads this thread's policy.
                let policy = unsafe { libc::sched_getscheduler(0) };
                assert_eq!(
                    policy & !libc::SCHED_RESET_ON_FORK,
                    libc::SCHED_RR,
                    "round {round}"
                );
                // Spin well past the hard limit without sleeping.
                let t = std::time::Instant::now();
                while t.elapsed() < Duration::from_micros(hard * 2) {
                    std::hint::spin_loop();
                }
                wait_demoted(&demoted);
                // SAFETY: as above.
                let policy = unsafe { libc::sched_getscheduler(0) };
                assert_eq!(policy & !libc::SCHED_RESET_ON_FORK, libc::SCHED_OTHER);
                eprintln!(
                    "round {round}: demoted after a {} ms spin, alive",
                    hard * 2 / 1000
                );
            }
        });
    }
}

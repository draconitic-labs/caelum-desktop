//! A private `dbus-daemon` for tests.
//!
//! Its configuration lists no service directories, so nothing can be
//! activated on it: a test can never start the desktop's real portals,
//! notification daemons or polkit agents. It listens on an abstract socket,
//! so the length and characters of the scratch path (target directories with
//! spaces, deep test directories) never matter. The daemon is killed (by the
//! PID this process started) and its config directory removed on drop, and
//! it ends with the thread that started it even when the test is killed
//! outright ([`spawn_tied`]).
//!
//! [`left_after_killing`] proves that for a harness: it kills a test that
//! runs one and lists what survived.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct PrivateBus {
    child: Child,
    dir: PathBuf,
    /// The address to connect to (`unix:path=…`).
    pub address: String,
}

impl PrivateBus {
    /// Starts a daemon with its config in a fresh directory under `parent`.
    pub fn start(parent: &Path) -> std::io::Result<PrivateBus> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = parent.join(format!("bus-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:abstract=caelum-test-bus-{}-{n}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                std::process::id()
            ),
        )?;
        let mut child = spawn_tied(
            Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .arg("--nofork")
                .arg("--print-address=1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .env_remove("DBUS_SESSION_BUS_ADDRESS"),
        )?;
        let mut line = String::new();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("no stdout"))?;
        BufReader::new(stdout).read_line(&mut line)?;
        let address = line.trim().to_owned();
        if address.is_empty() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::other("dbus-daemon printed no address"));
        }
        Ok(PrivateBus {
            child,
            dir,
            address,
        })
    }
}

impl PrivateBus {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Its config directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// Spawns `cmd` so that its process ends with the calling thread, even
/// when this process is killed outright: SIGTERM as its parent-death
/// signal, kept through exec by asking for this process's own SELinux
/// domain. Exec would otherwise move `dbus-daemon` from `unconfined_t` into
/// `unconfined_dbusd_t`, and that transition clears the signal. Warns if
/// the child runs in another domain all the same.
pub fn spawn_tied(cmd: &mut Command) -> std::io::Result<Child> {
    let parent = std::process::id() as libc::pid_t;
    let ours = Path::new("/sys/fs/selinux/enforce")
        .exists()
        .then(|| label("/proc/thread-self/attr/current"))
        .flatten();
    let ctx = ours.clone();
    // SAFETY: only prctl, getppid, open, write and close run between fork
    // and exec, all async-signal-safe; `ctx` was allocated before the fork.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent died before the signal was set.
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            if let Some(ctx) = &ctx {
                let fd = libc::open(
                    c"/proc/thread-self/attr/exec".as_ptr(),
                    libc::O_WRONLY | libc::O_CLOEXEC,
                );
                if fd >= 0 {
                    libc::write(fd, ctx.as_ptr().cast(), ctx.len());
                    libc::close(fd);
                }
            }
            Ok(())
        });
    }
    // `spawn` returns after the exec, so the child is in its final domain.
    let child = cmd.spawn()?;
    if let Some(ours) = ours
        && label(&format!("/proc/{}/attr/current", child.id())).is_some_and(|l| l != ours)
    {
        eprintln!(
            "testbus: {:?} runs in another SELinux domain; it lost its parent-death signal",
            cmd.get_program()
        );
    }
    Ok(child)
}

fn label(path: &str) -> Option<Vec<u8>> {
    let mut l = std::fs::read(path).ok()?;
    while l.last().is_some_and(|&b| b == 0 || b == b'\n') {
        l.pop();
    }
    (!l.is_empty()).then_some(l)
}

/// For kill tests, the victim's side: `Some(how)` when this run is the
/// victim of [`left_after_killing`]. The victim starts what it tests, then
/// calls [`victim_ready`].
pub fn victim() -> Option<String> {
    std::env::var("CAELUM_BUS_VICTIM").ok()
}

/// Reports that everything runs, then panics (`how` = `panic`) or waits to
/// be killed. `scratch`: the bus directories a kill leaves, which
/// [`left_after_killing`] clears (`bus`, `bus.conf` and the then empty
/// directory).
pub fn victim_ready(how: &str, scratch: &[&Path]) -> ! {
    for d in scratch {
        println!("VICTIM SCRATCH {}", d.display());
    }
    println!("VICTIM READY");
    let _ = std::io::stdout().flush();
    if how == "panic" {
        std::thread::sleep(Duration::from_millis(200));
        panic!("the victim panics with its bus running");
    }
    std::thread::sleep(Duration::from_secs(60));
    panic!("the victim was never killed");
}

/// Runs this test binary's test `victim` (its `module_path!()` and name) as
/// a child, waits for it to report that it runs, then lets it panic
/// (`how` = `panic`) or SIGKILLs it. Returns the processes that were under
/// it and still run 10 s later; they are killed now. Panics unless a
/// `dbus-daemon` was under it.
pub fn left_after_killing(victim: &str, how: &str) -> Vec<String> {
    // libtest names tests without the crate.
    let name = victim.split_once("::").map_or(victim, |(_, n)| n);
    let exe = std::env::current_exe().expect("test binary");
    let mut child = spawn_tied(
        Command::new(exe)
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env("CAELUM_BUS_VICTIM", how)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .expect("victim");
    let out = child.stdout.take().expect("stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for l in BufReader::new(out).lines().map_while(Result::ok) {
            // libtest's `test NAME ... ` can precede the first line.
            if let Some((_, d)) = l.split_once("VICTIM SCRATCH ") {
                let _ = tx.send(Some(PathBuf::from(d)));
            } else if l.contains("VICTIM READY") {
                let _ = tx.send(None);
            }
        }
    });
    let mut scratch = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Some(d)) => scratch.push(d),
            Ok(None) => break,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("victim {name} never reported that it runs");
            }
        }
    }
    let under = descendants(child.id() as i32);
    if how != "panic" {
        let _ = child.kill();
    }
    let _ = child.wait();
    assert!(
        under.iter().any(|(_, _, comm)| comm == "dbus-daemon"),
        "no dbus-daemon under {name}: {under:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let left = loop {
        let left: Vec<_> = under.iter().filter(|(p, t, _)| running(*p, *t)).collect();
        if left.is_empty() {
            break Vec::new();
        }
        if Instant::now() > deadline {
            for (p, _, _) in &left {
                // SAFETY: a process this victim started, checked by start time.
                unsafe { libc::kill(*p, libc::SIGKILL) };
            }
            break left.iter().map(|(p, _, c)| format!("{c} ({p})")).collect();
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    for d in scratch {
        for f in ["bus", "bus.conf"] {
            let _ = std::fs::remove_file(d.join(f));
        }
        let _ = std::fs::remove_dir(d);
    }
    left
}

/// `/proc/PID/stat`: the parent and the start time (fields 4 and 22), and
/// the state.
fn stat(pid: i32) -> Option<(i32, u64, char)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut rest = s.rsplit_once(") ")?.1.split(' ');
    let state = rest.next()?.chars().next()?;
    let ppid = rest.next()?.parse().ok()?;
    let start = rest.nth(17)?.parse().ok()?;
    Some((ppid, start, state))
}

fn running(pid: i32, start: u64) -> bool {
    stat(pid).is_some_and(|(_, t, state)| t == start && state != 'Z')
}

/// Every process under `root`: PID, start time and name.
fn descendants(root: i32) -> Vec<(i32, u64, String)> {
    let all: Vec<(i32, i32, u64)> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter_map(|p: i32| stat(p).map(|(pp, t, _)| (p, pp, t)))
        .collect();
    let mut found = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for &(p, pp, t) in &all {
            if pp == parent {
                parents.push(p);
                let comm = std::fs::read_to_string(format!("/proc/{p}/comm")).unwrap_or_default();
                found.push((p, t, comm.trim().to_owned()));
            }
        }
    }
    found
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

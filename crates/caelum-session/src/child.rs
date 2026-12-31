//! Child processes that report readiness on a pipe (the compositor and the
//! locker), and the listening Wayland socket the session hands to the
//! compositor.
//!
//! Readiness protocol (both children): the variable `CAELUM_READY_FD` names
//! an inherited pipe. The child writes lines `KEY=VALUE` or a bare word
//! (`READY`, `LOCKED`) and closes it; the session reads them as they come.

use crate::env;
use async_io::Async;
use futures_lite::io::{AsyncBufReadExt, BufReader};
use rustix::fs::{FlockOperation, Mode, OFlags};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

/// One line from a child's readiness pipe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    Var(String, String),
    Word(String),
}

impl Line {
    pub fn parse(s: &str) -> Option<Line> {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        Some(match s.split_once('=') {
            Some((k, v)) => Line::Var(k.to_owned(), v.to_owned()),
            None => Line::Word(s.to_owned()),
        })
    }
}

/// The Wayland socket, bound by the session so that clients can connect
/// before the compositor serves them (`handoff_saving`). Its `.lock` file is
/// held for the session's lifetime, as libwayland does, so no other server
/// takes the name. Both files are removed when dropped.
#[derive(Debug)]
pub struct WaylandSocket {
    pub name: String,
    pub listener: UnixListener,
    _lock: OwnedFd,
    path: PathBuf,
    lock_path: PathBuf,
}

impl WaylandSocket {
    /// Binds the first free `<prefix>N` (N from 0 to 32) in `runtime_dir`;
    /// the session uses the prefix `wayland-`, as libwayland does.
    pub fn bind(runtime_dir: &Path, prefix: &str) -> io::Result<WaylandSocket> {
        for n in 0..33 {
            let name = format!("{prefix}{n}");
            let path = runtime_dir.join(&name);
            let lock_path = runtime_dir.join(format!("{name}.lock"));
            let lock = rustix::fs::open(
                &lock_path,
                OFlags::CREATE | OFlags::RDWR | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP,
            )?;
            if rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
                continue; // A live server holds this name.
            }
            // We hold the lock, so a socket file left here is stale.
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let listener = UnixListener::bind(&path)?;
            return Ok(WaylandSocket {
                name,
                listener,
                _lock: lock,
                path,
                lock_path,
            });
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("no free {prefix}N socket name"),
        ))
    }

    /// Makes the socket refuse new clients, for good and through every copy
    /// of it (the compositor's too): `connect` fails with ECONNREFUSED at
    /// once, so an app that reconnects as the session ends gives up instead
    /// of waiting in a backlog nobody accepts (Qt apps crashed in it).
    /// Clients already queued can still be accepted.
    pub fn stop_accepting(&self) -> io::Result<()> {
        // SAFETY: shutdown(2) on the descriptor this socket owns.
        if unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RD) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for WaylandSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

/// A running child with its readiness pipe and a pidfd for its exit.
pub struct Spawned {
    pub child: Child,
    pub pidfd: Async<OwnedFd>,
    pub ready: Option<Async<File>>,
    /// Standard output, when captured.
    pub stdout: Option<Async<File>>,
}

/// Starts `argv` with exactly `env`, the readiness pipe as `CAELUM_READY_FD`
/// and `inherit` (name, fd) pairs passed under their own variables. Output
/// goes to `log`, except standard output with `capture_stdout`: that comes
/// back in [`Spawned::stdout`] (see [`relay_stdout`]).
pub fn spawn(
    argv: &[String],
    env: &BTreeMap<String, String>,
    inherit: &[(&str, RawFd)],
    log: Option<&File>,
    capture_stdout: bool,
) -> io::Result<Spawned> {
    let (prog, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
    let (rd, wr) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let mut cmd = Command::new(prog);
    cmd.args(args).env_clear().envs(env).stdin(Stdio::null());
    cmd.env("CAELUM_READY_FD", wr.as_raw_fd().to_string());
    for (var, fd) in inherit {
        cmd.env(var, fd.to_string());
    }
    if let Some(f) = log {
        cmd.stdout(f.try_clone()?).stderr(f.try_clone()?);
    }
    let mut stdout = None;
    if capture_stdout {
        let (out_rd, out_wr) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
        cmd.stdout(File::from(out_wr));
        stdout = Some(Async::new(File::from(out_rd))?);
    }
    let mut keep: Vec<RawFd> = inherit.iter().map(|(_, fd)| *fd).collect();
    keep.push(wr.as_raw_fd());
    harden(&mut cmd, keep);
    let child = cmd.spawn()?;
    // Our copy of the write end must go, or the pipe never reaches EOF.
    drop(wr);
    let pid = rustix::process::Pid::from_child(&child);
    let pidfd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())?;
    // `cmd` holds the parent's copy of the stdout write end; drop it too.
    drop(cmd);
    Ok(Spawned {
        child,
        pidfd: Async::new(pidfd)?,
        ready: Some(Async::new(File::from(rd))?),
        stdout,
    })
}

impl Spawned {
    /// Waits until the child exits and reaps it.
    pub async fn exited(pidfd: &Async<OwnedFd>, child: &mut Child) -> io::Result<ExitStatus> {
        pidfd.readable().await?;
        child.wait()
    }
}

/// Reads readiness lines until EOF, passing each to `f`.
pub async fn read_lines(pipe: Async<File>, mut f: impl FnMut(Option<Line>)) {
    let mut r = BufReader::new(pipe);
    let mut buf = String::new();
    loop {
        buf.clear();
        match r.read_line(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Some(l) = Line::parse(&buf) {
                    f(Some(l));
                }
            }
        }
        if buf.len() > 64 * 1024 {
            break;
        }
    }
    f(None);
}

/// Makes `cmd`'s child safe to start from the session: SIGTERM when the
/// session dies (no compositor keeps the screens after its session is
/// gone), no inherited descriptors but `keep` and 0-2 (the login manager's,
/// or a build lock in tests, would otherwise live as long as the child),
/// and an empty signal mask (the session blocks the signals it reads
/// through a signalfd, and exec would pass that on).
pub fn harden(cmd: &mut Command, keep: Vec<RawFd>) {
    let parent = rustix::process::getpid().as_raw_nonzero().get();
    // SAFETY: only prctl, getppid, close_range, fcntl, sigemptyset and
    // sigprocmask run between fork and exec, all async-signal-safe; `keep`
    // holds descriptors the parent keeps open until after the spawn.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::other(
                    "the session exited while starting a child",
                ));
            }
            libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            );
            for &fd in &keep {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            if libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut()) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Copies a child's standard output to `log` line by line and passes on
/// the lines that are exactly an announcement (`WAYLAND_DISPLAY=name`,
/// `DISPLAY=:n` or `READY`): for a compositor that prints its socket name
/// instead of using `CAELUM_READY_FD`. Anything else is only logged, so
/// stray output cannot be taken for an announcement.
pub async fn relay_stdout(pipe: Async<File>, mut log: Option<File>, mut f: impl FnMut(Line)) {
    use std::io::Write;
    let mut r = BufReader::new(pipe);
    let mut buf = String::new();
    loop {
        buf.clear();
        match r.read_line(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if let Some(l) = log.as_mut() {
            let _ = l.write_all(buf.as_bytes());
        }
        match Line::parse(&buf) {
            Some(Line::Var(k, v))
                if (k == "WAYLAND_DISPLAY" || k == "DISPLAY")
                    && env::valid_value(&v)
                    && !v.contains(char::is_whitespace) =>
            {
                f(Line::Var(k, v))
            }
            Some(Line::Word(w)) if w == "READY" => f(Line::Word(w)),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        assert_eq!(
            Line::parse("WAYLAND_DISPLAY=wayland-1\n"),
            Some(Line::Var("WAYLAND_DISPLAY".into(), "wayland-1".into()))
        );
        assert_eq!(Line::parse("READY\n"), Some(Line::Word("READY".into())));
        assert_eq!(Line::parse("\n"), None);
    }

    #[test]
    fn socket_names_and_cleanup() {
        let dir = caelum_config::paths::cache_home()
            .join(format!("caelum-test/sock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = WaylandSocket::bind(&dir, "wayland-").unwrap();
        let b = WaylandSocket::bind(&dir, "wayland-").unwrap();
        assert_eq!(
            (a.name.as_str(), b.name.as_str()),
            ("wayland-0", "wayland-1")
        );
        drop(a);
        // The name is free again once its holder is gone.
        let c = WaylandSocket::bind(&dir, "wayland-").unwrap();
        assert_eq!(c.name, "wayland-0");
        drop((b, c));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir(&dir).unwrap();
    }

    /// After `stop_accepting` a new client is refused, also through the
    /// copy the compositor holds, while one that queued before is still
    /// accepted.
    #[test]
    fn a_socket_that_stopped_accepting_refuses() {
        use std::os::unix::net::UnixStream;
        let dir = caelum_config::paths::cache_home()
            .join(format!("caelum-test/stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = WaylandSocket::bind(&dir, "wayland-").unwrap();
        let path = dir.join(&s.name);
        let copy = s.listener.try_clone().unwrap();
        let queued = UnixStream::connect(&path).unwrap();
        s.stop_accepting().unwrap();
        let e = UnixStream::connect(&path).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
        copy.set_nonblocking(true).unwrap();
        assert!(copy.accept().is_ok(), "the client queued before");
        let e = copy.accept().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        drop((queued, copy, s));
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn child_reports_and_exits() {
        let env: BTreeMap<String, String> =
            [("PATH".to_owned(), "/usr/bin:/bin".to_owned())].into();
        let argv = ["/bin/sh", "-c", r#"echo "WAYLAND_DISPLAY=w-$X" >&$CAELUM_READY_FD; echo READY >&$CAELUM_READY_FD; exit 3"#]
            .map(String::from)
            .to_vec();
        let mut env2 = env.clone();
        env2.insert("X".into(), "9".into());
        let mut s = spawn(&argv, &env2, &[], None, false).unwrap();
        let lines = async_io::block_on(async {
            let mut got = Vec::new();
            read_lines(s.ready.take().unwrap(), |l| got.push(l)).await;
            got
        });
        assert_eq!(
            lines,
            [
                Some(Line::Var("WAYLAND_DISPLAY".into(), "w-9".into())),
                Some(Line::Word("READY".into())),
                None
            ]
        );
        let st = async_io::block_on(Spawned::exited(&s.pidfd, &mut s.child)).unwrap();
        assert_eq!(st.code(), Some(3));
    }
}

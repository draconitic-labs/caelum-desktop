//! The `caelum-qalc` helper (crates/caelum-qalc): KDE's `QalculateEngine`
//! over the installed libqalculate, in its own process so that a crash or
//! a runaway evaluation never reaches the shell. Started on the first
//! calculation, as KRunner creates its engine on the first one, and ended
//! (it holds 20 MB) once none came for [`KEEP`].
//!
//! Only the newest request matters: sending one answers the one before
//! with nothing (the helper aborts it, as `QalculateLock` does).

use super::super::worker::KEEP;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// What a calculation gives: the printed result (empty for none) and
/// whether it is approximate.
pub type Reply = Option<(String, bool)>;
type Callback = Box<dyn FnOnce(Reply) + Send>;

/// A helper that died this many times without ever answering is taken to
/// be unusable, as is one that exits with status 1 (no libqalculate).
const STRIKES: u32 = 3;

#[derive(Default)]
struct State {
    stdin: Option<ChildStdin>,
    /// Which spawn `stdin` belongs to, so a dead helper's reader does not
    /// clear its successor.
    spawn: u64,
    pending: Option<(u64, Callback)>,
    next_id: u64,
    answered: bool,
    strikes: u32,
    failed: bool,
}

fn state() -> MutexGuard<'static, State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// `CAELUM_QALC`, else `caelum-qalc` beside the running binary (or one
/// directory up, for test binaries in `target/*/deps`).
fn path() -> Option<&'static PathBuf> {
    static P: OnceLock<Option<PathBuf>> = OnceLock::new();
    P.get_or_init(|| {
        if let Some(p) = std::env::var_os("CAELUM_QALC") {
            return Some(PathBuf::from(p));
        }
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        [dir, dir.parent()?]
            .iter()
            .map(|d| d.join("caelum-qalc"))
            .find(|p| p.is_file())
    })
    .as_ref()
}

/// Whether calculations go to the helper (else the built-in evaluator).
pub fn available() -> bool {
    path().is_some() && !state().failed
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

/// Waits up to [`KEEP`] for output (or its end).
fn readable_within_keep(out: &impl AsRawFd) -> bool {
    let mut p = libc::pollfd {
        fd: out.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, KEEP.as_millis() as i32) != 0 }
}

fn spawn(s: &mut State) -> bool {
    let Some(path) = path() else {
        s.failed = true;
        return false;
    };
    let child = Command::new(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            eprintln!("caelum-shell: calculator: {}: {e}", path.display());
            s.failed = true;
            return false;
        }
    };
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return false;
    };
    let spawn = s.spawn + 1;
    let reader = crate::thread::Builder::new()
        .name("caelum-qalc".into())
        .spawn(move || {
            let mut out = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                if out.buffer().is_empty() && !readable_within_keep(out.get_ref()) {
                    let mut s = state();
                    if s.spawn == spawn && s.pending.is_none() {
                        // It exits, and the next calculation starts another.
                        s.stdin = None;
                    }
                }
                line.clear();
                if !matches!(out.read_line(&mut line), Ok(n) if n > 0) {
                    break;
                }
                let mut f = line.trim_end_matches('\n').splitn(3, '\t');
                let (Some(id), Some(approx), Some(result)) = (f.next(), f.next(), f.next())
                else {
                    continue;
                };
                let id: u64 = id.parse().unwrap_or(u64::MAX);
                let callback = {
                    let mut s = state();
                    s.answered = true;
                    s.strikes = 0;
                    match s.pending.take() {
                        Some((want, cb)) if want == id => Some(cb),
                        other => {
                            s.pending = other;
                            None
                        }
                    }
                };
                if let Some(cb) = callback {
                    cb(Some((unescape(result), approx == "1")));
                }
            }
            let status = child.wait().ok();
            let callback = {
                let mut s = state();
                if s.spawn != spawn {
                    return;
                }
                s.stdin = None;
                if !s.answered {
                    s.strikes += 1;
                    if status.and_then(|st| st.code()) == Some(1) || s.strikes >= STRIKES {
                        eprintln!("caelum-shell: calculator: caelum-qalc unusable, using the built-in evaluator");
                        s.failed = true;
                    }
                }
                s.pending.take()
            };
            if let Some((_, cb)) = callback {
                cb(None);
            }
        });
    if reader.is_err() {
        return false;
    }
    s.spawn = spawn;
    s.stdin = Some(stdin);
    true
}

/// Evaluates `expression` as `QalculateEngine::evaluate` does, after
/// checking `function` with `isKnownFunction`, printing in the base the
/// (lower-cased) `prefix` names. `reply` runs on another thread, with
/// nothing if a later request or the helper's end came first.
pub fn ask(function: Option<&str>, prefix: Option<&str>, expression: &str, reply: Callback) {
    let (stale, failed) = {
        let mut s = state();
        let stale = s.pending.take().map(|(_, cb)| cb);
        if s.failed || (s.stdin.is_none() && !spawn(&mut s)) {
            (stale, Some(reply))
        } else {
            s.next_id += 1;
            let id = s.next_id;
            let line = format!(
                "{id}\t{}\t{}\t{}\t{}\n",
                escape(function.unwrap_or("")),
                u8::from(prefix.is_some()),
                escape(prefix.unwrap_or("")),
                escape(expression)
            );
            let sent = s.stdin.as_mut().is_some_and(|w| {
                w.write_all(line.as_bytes())
                    .and_then(|()| w.flush())
                    .is_ok()
            });
            if sent {
                s.pending = Some((id, reply));
                (stale, None)
            } else {
                // The reader sees the end and counts the strike.
                s.stdin = None;
                (stale, Some(reply))
            }
        }
    };
    if let Some(cb) = stale {
        cb(None);
    }
    if let Some(cb) = failed {
        cb(None);
    }
}

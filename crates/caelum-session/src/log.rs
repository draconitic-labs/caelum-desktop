//! Log lines with the time since start, so the start-up schedule can be
//! read off the log (`[  412.7 ms] compositor ready`).

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

pub fn start() {
    START.get_or_init(Instant::now);
}

pub fn elapsed_ms() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1e3
}

/// A line on stderr (the session's log file in a real session). A line
/// that cannot be written is lost, never a panic: `eprintln!` panics when
/// the log's reader is gone or the disk is full, which would end the
/// session, or in a bus handler (the nested stand-ins) leave a call
/// unanswered and the session waiting on it for good.
///
/// The line goes out in one write(2): stderr is unbuffered, so `writeln!`
/// writes each piece of the format on its own, and the children that share
/// this stderr (all of them in a nested run) cut into the line between
/// pieces.
#[macro_export]
macro_rules! log {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let line = format!(
            "[{:9.1} ms] {}\n",
            $crate::log::elapsed_ms(),
            format_args!($($t)*)
        );
        let _ = std::io::stderr().write_all(line.as_bytes());
    }};
}

/// Opens `dir/name`, keeping the previous run's file as `name.old`, and
/// what the compositor moved out of a full one (`name.1`) as `name.1.old`.
pub fn open_rotated(dir: &Path, name: &str) -> io::Result<File> {
    std::fs::create_dir_all(dir)?;
    for name in [name.to_owned(), format!("{name}.1")] {
        let path = dir.join(&name);
        let old = dir.join(format!("{name}.old"));
        if path.exists() {
            let _ = std::fs::rename(&path, old);
        } else {
            // From the run before the previous one.
            let _ = std::fs::remove_file(old);
        }
    }
    File::create(dir.join(name))
}

/// Opens `dir/name` to write on at its end: a compositor started again in
/// the same session, whose first run must not push the last session's log
/// out.
pub fn open_again(dir: &Path, name: &str) -> io::Result<File> {
    File::options()
        .append(true)
        .create(true)
        .open(dir.join(name))
}

/// Sends this process's stdout and stderr to `file`.
pub fn redirect_to(file: &File) -> io::Result<()> {
    for fd in [1, 2] {
        // SAFETY: dup2 onto the standard descriptors; `file` stays open for
        // the call and the duplicates are owned by the process from then on.
        if unsafe { libc::dup2(file.as_raw_fd(), fd) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn the_last_sessions_log_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("caelum-session-log-{}", std::process::id()));
        let read = |n: &str| std::fs::read_to_string(dir.join(n)).ok();
        open_rotated(&dir, "comp.log")
            .unwrap()
            .write_all(b"frozen")
            .unwrap();
        std::fs::write(dir.join("comp.log.1"), "frozen, before").unwrap();
        let mut f = open_rotated(&dir, "comp.log").unwrap();
        f.write_all(b"crash ").unwrap();
        // The compositor crashed and starts again.
        open_again(&dir, "comp.log")
            .unwrap()
            .write_all(b"again")
            .unwrap();
        assert_eq!(read("comp.log").as_deref(), Some("crash again"));
        assert_eq!(read("comp.log.old").as_deref(), Some("frozen"));
        assert_eq!(read("comp.log.1.old").as_deref(), Some("frozen, before"));
        assert_eq!(read("comp.log.1"), None);
        // The next session keeps this one's.
        open_rotated(&dir, "comp.log").unwrap();
        assert_eq!(read("comp.log.old").as_deref(), Some("crash again"));
        assert_eq!(read("comp.log.1.old"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

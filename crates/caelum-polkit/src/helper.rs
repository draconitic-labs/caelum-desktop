//! polkit's authentication helper and its line protocol.
//!
//! The helper runs the PAM conversation as root and, on success, tells
//! polkitd itself; the agent only relays prompts and answers. Read from
//! polkit 127 (`src/polkitagent/polkitagenthelper-pam.c`,
//! `polkitagentsession.c`):
//!
//! * Started as `polkit-agent-helper-1 <user>` (setuid root) with the cookie
//!   as the first line on stdin. Or, when `/run/polkit/agent-helper.socket`
//!   exists (socket activation), by connecting to it and sending the user
//!   name and the cookie as two lines.
//! * It then writes `PAM_PROMPT_ECHO_OFF <text>`, `PAM_PROMPT_ECHO_ON
//!   <text>`, `PAM_ERROR_MSG <text>` or `PAM_TEXT_INFO <text>`, the text
//!   escaped with `g_strescape`, and finally `SUCCESS` or `FAILURE`. Each
//!   prompt is answered with one line.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Where distributions install the setuid helper, most common first.
pub const HELPER_PATHS: &[&str] = &[
    "/usr/lib/polkit-1/polkit-agent-helper-1",
    "/usr/libexec/polkit-agent-helper-1",
    "/usr/lib/policykit-1/polkit-agent-helper-1",
    "/usr/libexec/polkit-1/polkit-agent-helper-1",
];

/// The socket of the socket-activated helper (polkit ≥ 126 with systemd).
pub const HELPER_SOCKET: &str = "/run/polkit/agent-helper.socket";

/// PAM reads each answer with `fgets` into a 512-byte buffer: 510 bytes of
/// text, the newline and the terminating zero.
pub const MAX_ANSWER: usize = 510;

/// How to reach the helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    /// Connect to the socket-activated helper.
    Socket(PathBuf),
    /// Spawn this setuid helper binary.
    Spawn(PathBuf),
}

impl Launch {
    /// `$CAELUM_POLKIT_HELPER` when set (tests, unusual installs); else the
    /// socket when systemd provides it; else the first helper binary that
    /// exists.
    pub fn detect() -> Option<Launch> {
        if let Some(p) = std::env::var_os("CAELUM_POLKIT_HELPER") {
            return Some(Launch::Spawn(p.into()));
        }
        if Path::new(HELPER_SOCKET).exists() {
            return Some(Launch::Socket(HELPER_SOCKET.into()));
        }
        HELPER_PATHS
            .iter()
            .map(Path::new)
            .find(|p| p.exists())
            .map(|p| Launch::Spawn(p.to_owned()))
    }
}

/// One line from the helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    /// Ask the user; `echo` says whether the answer may be shown (a user
    /// name) or must be hidden (a password).
    Prompt {
        echo: bool,
        text: String,
    },
    Error(String),
    Info(String),
    Success,
    Failure,
}

/// Undoes `g_strescape`, as `g_strcompress` does: `\b \f \n \r \t \v`, octal
/// escapes of up to three digits, and `\x` for any other `x`. A trailing
/// lone backslash is dropped.
pub fn unescape(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let b = s[i];
        i += 1;
        if b != b'\\' {
            out.push(b);
            continue;
        }
        let Some(&e) = s.get(i) else { break };
        i += 1;
        match e {
            b'0'..=b'7' => {
                let mut v = u32::from(e - b'0');
                for _ in 0..2 {
                    match s.get(i) {
                        Some(&d @ b'0'..=b'7') => {
                            v = v * 8 + u32::from(d - b'0');
                            i += 1;
                        }
                        _ => break,
                    }
                }
                out.push(v as u8);
            }
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(11),
            other => out.push(other),
        }
    }
    out
}

/// Parses one line (without its newline). Unknown lines yield `None`, as
/// polkit's own agent library ignores them.
pub fn parse_line(raw: &[u8]) -> Option<Line> {
    let s = String::from_utf8_lossy(&unescape(raw)).into_owned();
    let text = |p: &str| s.strip_prefix(p).map(str::to_owned);
    if let Some(t) = text("PAM_PROMPT_ECHO_OFF ") {
        Some(Line::Prompt {
            echo: false,
            text: t,
        })
    } else if let Some(t) = text("PAM_PROMPT_ECHO_ON ") {
        Some(Line::Prompt {
            echo: true,
            text: t,
        })
    } else if let Some(t) = text("PAM_ERROR_MSG ") {
        Some(Line::Error(t))
    } else if let Some(t) = text("PAM_TEXT_INFO ") {
        Some(Line::Info(t))
    } else if s.starts_with("SUCCESS") {
        Some(Line::Success)
    } else if s.starts_with("FAILURE") {
        Some(Line::Failure)
    } else {
        None
    }
}

/// Why an answer cannot be sent.
#[derive(Debug, PartialEq, Eq)]
pub enum AnswerError {
    /// The helper reads one line per answer.
    LineBreak,
    /// Longer than PAM's buffer ([`MAX_ANSWER`]).
    TooLong,
}

/// Checks an answer before it goes to the helper.
pub fn check_answer(text: &str) -> Result<(), AnswerError> {
    if text.contains(['\n', '\r']) {
        Err(AnswerError::LineBreak)
    } else if text.len() > MAX_ANSWER {
        Err(AnswerError::TooLong)
    } else {
        Ok(())
    }
}

/// Reads must never block the event loop: a descriptor number reported
/// readable may by then belong to a newer helper with nothing to say.
fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on a descriptor this process owns; no memory is passed.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

enum Io {
    Pipes {
        child: Child,
        stdin: Option<ChildStdin>,
        stdout: ChildStdout,
    },
    Socket(UnixStream),
}

/// A running conversation with the helper for one authentication attempt.
pub struct Helper {
    io: Io,
    buf: Vec<u8>,
    finished: bool,
}

impl Helper {
    /// Starts the helper for `user` and hands it `cookie`.
    pub fn start(launch: &Launch, user: &str, cookie: &str) -> io::Result<Helper> {
        if user.contains(['\n', '\0']) || cookie.contains(['\n', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "user name or cookie contains a line break",
            ));
        }
        let io = match launch {
            Launch::Socket(path) => {
                let mut s = UnixStream::connect(path)?;
                s.write_all(format!("{user}\n{cookie}\n").as_bytes())?;
                s.set_nonblocking(true)?;
                Io::Socket(s)
            }
            Launch::Spawn(path) => {
                let mut child = Command::new(path)
                    .arg(user)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit())
                    .spawn()?;
                let mut stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("helper has no stdin"))?;
                let stdout = child
                    .stdout
                    .take()
                    .ok_or_else(|| io::Error::other("helper has no stdout"))?;
                // The cookie goes on stdin so other users cannot read it from
                // /proc (CVE-2015-4625).
                stdin.write_all(format!("{cookie}\n").as_bytes())?;
                set_nonblocking(stdout.as_raw_fd())?;
                Io::Pipes {
                    child,
                    stdin: Some(stdin),
                    stdout,
                }
            }
        };
        Ok(Helper {
            io,
            buf: Vec::new(),
            finished: false,
        })
    }

    /// The descriptor to poll for the helper's output.
    pub fn fd(&self) -> RawFd {
        match &self.io {
            Io::Pipes { stdout, .. } => stdout.as_raw_fd(),
            Io::Socket(s) => s.as_raw_fd(),
        }
    }

    /// True once `SUCCESS` or `FAILURE` arrived or the helper went away.
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// Reads what the helper wrote (one non-blocking `read`; call it when
    /// [`Helper::fd`] is readable) and returns the complete lines. If the helper ends
    /// without a verdict, that counts as [`Line::Failure`].
    pub fn read_lines(&mut self) -> io::Result<Vec<Line>> {
        let mut chunk = [0u8; 4096];
        let n = match &mut self.io {
            Io::Pipes { stdout, .. } => stdout.read(&mut chunk),
            Io::Socket(s) => s.read(&mut chunk),
        };
        let n = match n {
            Ok(n) => n,
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::WouldBlock =>
            {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e),
        };
        self.buf.extend_from_slice(&chunk[..n]);
        let mut out = Vec::new();
        while let Some(end) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=end).collect();
            if self.finished {
                continue;
            }
            if let Some(l) = parse_line(&line[..line.len() - 1]) {
                self.finished = matches!(l, Line::Success | Line::Failure);
                out.push(l);
            }
        }
        if n == 0 && !self.finished {
            self.finished = true;
            out.push(Line::Failure);
        }
        Ok(out)
    }

    /// Answers the current prompt. The caller wipes its own copy afterwards.
    pub fn answer(&mut self, text: &str) -> io::Result<()> {
        check_answer(text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("{e:?}")))?;
        let mut line = Vec::with_capacity(text.len() + 1);
        line.extend_from_slice(text.as_bytes());
        line.push(b'\n');
        let r = match &mut self.io {
            Io::Pipes {
                stdin: Some(stdin), ..
            } => stdin.write_all(&line),
            Io::Pipes { stdin: None, .. } => Err(io::ErrorKind::BrokenPipe.into()),
            Io::Socket(s) => s.write_all(&line),
        };
        line.fill(0);
        r
    }
}

impl Drop for Helper {
    /// Ends the conversation: closing the helper's input makes its PAM
    /// conversation fail; a helper still running is then killed and reaped.
    /// It runs setuid root, but its real user is ours, so the signal is
    /// allowed.
    fn drop(&mut self) {
        match &mut self.io {
            Io::Pipes { child, stdin, .. } => {
                drop(stdin.take());
                if !matches!(child.try_wait(), Ok(Some(_))) {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            Io::Socket(s) => {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_like_g_strcompress() {
        assert_eq!(unescape(br"Password: "), b"Password: ");
        assert_eq!(unescape(br#"a\nb\tc\\d\"e"#), b"a\nb\tc\\d\"e");
        // g_strescape writes bytes >= 0x7f as octal: "Пароль" in UTF-8.
        let ru = "Пароль: ";
        let escaped: String = ru
            .bytes()
            .map(|b| {
                if b >= 0x7f {
                    format!("\\{b:03o}")
                } else {
                    (b as char).to_string()
                }
            })
            .collect();
        assert_eq!(String::from_utf8(unescape(escaped.as_bytes())).unwrap(), ru);
        assert_eq!(unescape(br"\1x"), [1, b'x']);
        assert_eq!(unescape(br"\0123"), [0o12, b'3']);
        assert_eq!(unescape(br"end\"), b"end");
        assert_eq!(unescape(br"\q"), b"q");
    }

    #[test]
    fn parses_helper_lines() {
        assert_eq!(
            parse_line(b"PAM_PROMPT_ECHO_OFF Password: "),
            Some(Line::Prompt {
                echo: false,
                text: "Password: ".into()
            })
        );
        assert_eq!(
            parse_line(b"PAM_PROMPT_ECHO_ON login:"),
            Some(Line::Prompt {
                echo: true,
                text: "login:".into()
            })
        );
        assert_eq!(
            parse_line(br"PAM_ERROR_MSG Wrong\npassword"),
            Some(Line::Error("Wrong\npassword".into()))
        );
        assert_eq!(
            parse_line(b"PAM_TEXT_INFO Swipe your finger"),
            Some(Line::Info("Swipe your finger".into()))
        );
        assert_eq!(parse_line(b"SUCCESS"), Some(Line::Success));
        assert_eq!(parse_line(b"FAILURE"), Some(Line::Failure));
        assert_eq!(parse_line(b"what"), None);
    }

    #[test]
    fn answers_are_one_line_within_pam_buffer() {
        assert_eq!(check_answer("hunter2"), Ok(()));
        assert_eq!(check_answer("a\nb"), Err(AnswerError::LineBreak));
        assert_eq!(check_answer(&"x".repeat(MAX_ANSWER)), Ok(()));
        assert_eq!(
            check_answer(&"x".repeat(MAX_ANSWER + 1)),
            Err(AnswerError::TooLong)
        );
    }

    #[test]
    fn detects_the_installed_helper() {
        // On this Fedora system the setuid binary is in /usr/lib/polkit-1.
        if Path::new(HELPER_SOCKET).exists() {
            assert_eq!(Launch::detect(), Some(Launch::Socket(HELPER_SOCKET.into())));
        } else if Path::new(HELPER_PATHS[0]).exists() {
            assert_eq!(
                Launch::detect(),
                Some(Launch::Spawn(HELPER_PATHS[0].into()))
            );
        }
    }
}

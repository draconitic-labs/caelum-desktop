//! The `nordvpn` command line: finding it, running it, and reading what it
//! prints; plus the NetworkManager signals that tell the item when to look.
//!
//! The CLI prints `Key: Value` lines (`Status: Connected`, `Country:
//! Germany`, ...), names with `_` for spaces (`United_States`) in columns,
//! and, while it waits, a spinner of `\r`-separated `-\|/` frames before
//! the answer; a notice (a new version) can precede it.

use crate::bus::{self, Bus, Task};
use futures_lite::StreamExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What `nordvpn status` printed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// `Connected`, `Connecting`, `Reconnecting`, `Paused`, `Disconnected`.
    pub state: String,
    /// Every `Key: Value` line, in order.
    pub fields: Vec<(String, String)>,
    /// A notice printed before the answer.
    pub message: String,
}

impl Status {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn connected(&self) -> bool {
        self.state == "Connected"
    }

    pub fn busy(&self) -> bool {
        matches!(self.state.as_str(), "Connecting" | "Reconnecting")
    }

    /// The server's country code, from its host name (`de1234.nordvpn.com`).
    pub fn country_code(&self) -> Option<String> {
        let host = self
            .get("Hostname")
            .or_else(|| self.get("Current server"))?;
        let code: String = host.chars().take_while(char::is_ascii_alphabetic).collect();
        (code.len() == 2).then(|| code.to_ascii_uppercase())
    }

    /// `Country, City`, or the state.
    pub fn place(&self) -> String {
        match (self.get("Country"), self.get("City")) {
            (Some(c), Some(t)) => format!("{c}, {t}"),
            (Some(c), None) => c.to_owned(),
            _ => self.state.clone(),
        }
    }
}

/// Drops ANSI colour sequences.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI: ESC [ params final-byte.
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Splits raw output into (answer, notice): segments between spinner
/// frames, the last non-empty one being the answer.
pub fn split_output(raw: &str) -> (String, String) {
    let raw = strip_ansi(raw).replace("\r\n", "\n");
    let mut parts: Vec<String> = raw
        .split('\r')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().all(|c| matches!(c, '-' | '\\' | '|' | '/')))
        .map(str::to_owned)
        .collect();
    let answer = parts.pop().unwrap_or_default();
    let notice = parts.pop().unwrap_or_default();
    (answer, notice)
}

pub fn parse_status(raw: &str) -> Status {
    let (answer, message) = split_output(raw);
    let mut s = Status {
        message,
        ..Status::default()
    };
    for line in answer.lines() {
        if let Some((k, v)) = line.split_once(": ") {
            let (k, v) = (k.trim(), v.trim());
            if k == "Status" {
                s.state = v.to_owned();
            }
            s.fields.push((k.to_owned(), v.to_owned()));
        } else if s.message.is_empty() && !line.trim().is_empty() {
            s.message = line.trim().to_owned();
        }
    }
    s
}

/// A list (`countries`, `cities`, `groups`): names in columns, or one per
/// line, or comma-separated in older versions; pretty-printed.
pub fn parse_list(raw: &str) -> Vec<String> {
    let (answer, _) = split_output(raw);
    answer
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(pretty)
        .collect()
}

/// `Bosnia_And_Herzegovina` → `Bosnia and Herzegovina`.
pub fn pretty(name: &str) -> String {
    name.split('_')
        .map(|w| match w {
            "And" | "Of" => w.to_lowercase(),
            _ => w.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A name as the CLI takes it.
pub fn arg(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join("_")
}

/// Where to connect.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct Target {
    pub country: String,
    pub city: String,
    pub group: String,
}

impl Target {
    pub fn args(&self) -> Vec<String> {
        let mut a = vec!["connect".to_owned()];
        if !self.group.is_empty() {
            a.push("--group".into());
            a.push(arg(&self.group));
        }
        for x in [&self.country, &self.city] {
            if !x.is_empty() {
                a.push(arg(x));
            }
        }
        a
    }

    pub fn label(&self) -> String {
        let parts: Vec<&str> = [&self.group, &self.country, &self.city]
            .into_iter()
            .filter(|s| !s.is_empty())
            .map(String::as_str)
            .collect();
        if parts.is_empty() {
            "Quick connect".into()
        } else {
            parts.join(" › ")
        }
    }
}

/// `nordvpn` on `PATH`.
pub fn find_binary() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join("nordvpn"))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Runs `bin args` (killed after 30 s: a connect can take a while), and
/// gives its output, or the CLI's message when it fails.
pub fn run(bin: &Path, args: &[String]) -> Result<String, String> {
    let out = Command::new("timeout")
        .arg("30")
        .arg(bin)
        .args(args)
        .stdin(Stdio::null())
        .env("NO_COLOR", "1")
        .output()
        .map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let (msg, _) = split_output(if stdout.trim().is_empty() {
            &stderr
        } else {
            &stdout
        });
        Err(if msg.is_empty() {
            format!("nordvpn exited with {}", out.status)
        } else {
            msg
        })
    }
}

/// Calls `deliver` when NetworkManager adds or removes a device (the
/// tunnel, `nordlynx` or `nordtun`, comes and goes with the connection) or
/// its overall state changes. Nothing else wakes the item while its popup
/// is closed.
pub fn watch_network(deliver: impl Fn() + Send + 'static) -> Task<()> {
    bus::spawn(async move {
        if let Err(e) = follow_network(deliver).await {
            eprintln!("caelum-shell: NordVPN network watch: {e}");
        }
    })
}

async fn follow_network(deliver: impl Fn() + Send) -> zbus::Result<()> {
    let conn = bus::connection(Bus::System).await?;
    let stream = |member: &'static str| {
        let conn = conn.clone();
        async move {
            let rule = super::super::volume::services::rule(&format!(
                "type='signal',sender='org.freedesktop.NetworkManager',\
                 path='/org/freedesktop/NetworkManager',\
                 interface='org.freedesktop.NetworkManager',member='{member}'"
            ));
            zbus::MessageStream::for_match_rule(rule, &conn, Some(8)).await
        }
    };
    let mut all = stream("DeviceAdded")
        .await?
        .or(stream("DeviceRemoved").await?)
        .or(stream("StateChanged").await?);
    while all.next().await.is_some() {
        while let Some(Some(_)) = futures_lite::future::poll_once(all.next()).await {}
        deliver();
    }
    Ok(())
}

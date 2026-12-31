//! `caelum-msg`: send requests to the Caelum compositor, print what it says.
//!
//! Each request is one argument: a shortcut (`subscribe`, `quit`, …) or a
//! raw JSON request (`'{"request":"close_window","id":3}'`). Requests go out
//! in order; every line the compositor sends is printed as it arrives (JSON,
//! one per line, unknown events included; `frames` answers with text). After
//! the last reply it exits, or keeps printing events with `--watch` (implied
//! by `subscribe`/`watch`).
//! Exit status: 0 if every reply was ok, 1 if one was not, 2 on usage or
//! connection errors.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

use caelum_ipc::{Event, PROTOCOL_VERSION, Request, ScreenshotRegion};

const USAGE: &str = "usage: caelum-msg [--socket PATH | --display NAME] [--watch] REQUEST...

REQUEST is raw JSON or one of:
  subscribe                     snapshot, then events (implies --watch)
  watch                         same as subscribe
  screenshot [screen|window] PATH
  activate ID | close ID
  action JSON                   run a config action, e.g. '{\"action\":\"spawn\",\"command\":[\"foot\"]}'
  frames                        late frames, frame times and slow moments so far
  reload                        reload the config
  quit                          stop the compositor

The socket is --socket, else $CAELUM_SOCKET, else the one for --display or
$WAYLAND_DISPLAY ($XDG_RUNTIME_DIR/caelum-<display>.sock).";

struct Args {
    socket: PathBuf,
    watch: bool,
    requests: Vec<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut socket = None;
    let mut display = None;
    let mut watch = false;
    let mut words = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--socket" => socket = Some(PathBuf::from(it.next().ok_or("--socket needs a path")?)),
            "--display" => display = Some(it.next().ok_or("--display needs a name")?),
            "--watch" | "-w" => watch = true,
            "-h" | "--help" => return Err(USAGE.into()),
            _ => words.push(a),
        }
    }
    let socket = socket.unwrap_or_else(|| match display {
        Some(d) => caelum_config::paths::ipc_socket_for(&d),
        None => caelum_config::paths::ipc_socket(),
    });
    let mut requests = Vec::new();
    let mut words = words.into_iter();
    while let Some(w) = words.next() {
        let mut arg = |what: &str| {
            words
                .next()
                .ok_or_else(|| format!("{w} needs {what}\n\n{USAGE}"))
        };
        let req = match w.as_str() {
            "subscribe" | "watch" => {
                watch = true;
                Request::Subscribe {
                    client: "caelum-msg".into(),
                    version: PROTOCOL_VERSION,
                }
            }
            "quit" => Request::Quit,
            "frames" => Request::Frames,
            "reload" => Request::ReloadConfig,
            "activate" => Request::ActivateWindow {
                id: id(&arg("an id")?)?,
            },
            "close" => Request::CloseWindow {
                id: id(&arg("an id")?)?,
            },
            "action" => {
                let json = arg("an action")?;
                Request::RunAction {
                    action: serde_json::from_str(&json)
                        .map_err(|e| format!("action {json}: {e}"))?,
                }
            }
            "screenshot" => {
                let first = arg("a path")?;
                let (region, path) = match first.as_str() {
                    "screen" => (ScreenshotRegion::Screen, arg("a path")?),
                    "window" => (ScreenshotRegion::Window, arg("a path")?),
                    _ => (ScreenshotRegion::Screen, first),
                };
                Request::Screenshot {
                    region,
                    path: absolute(&path),
                }
            }
            raw if raw.trim_start().starts_with('{') => {
                // Checked here so a typo fails before anything is sent.
                serde_json::from_str::<Request>(raw).map_err(|e| format!("request {raw}: {e}"))?;
                requests.push(raw.trim().to_owned());
                continue;
            }
            other => return Err(format!("unknown request {other:?}\n\n{USAGE}")),
        };
        requests.push(serde_json::to_string(&req).map_err(|e| e.to_string())?);
    }
    if requests.is_empty() {
        return Err(USAGE.into());
    }
    Ok(Args {
        socket,
        watch,
        requests,
    })
}

fn id(s: &str) -> Result<u64, String> {
    s.parse().map_err(|_| format!("not a window id: {s}"))
}

/// The compositor writes the file, so a relative path is made absolute here.
fn absolute(path: &str) -> String {
    std::path::absolute(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_owned())
}

fn run(args: Args) -> Result<bool, String> {
    let stream =
        UnixStream::connect(&args.socket).map_err(|e| format!("{}: {e}", args.socket.display()))?;
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    for req in &args.requests {
        writer
            .write_all(req.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .map_err(|e| format!("send: {e}"))?;
    }
    let mut replies = 0;
    let mut all_ok = true;
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in BufReader::new(stream).lines() {
        let line = line.map_err(|e| format!("read: {e}"))?;
        let event = serde_json::from_str::<Event>(&line);
        let _ = match &event {
            // Text of several lines (`frames`) is for people.
            Ok(Event::Reply {
                ok: true,
                message: Some(text),
            }) if text.contains('\n') => write!(out, "{text}"),
            _ => writeln!(out, "{line}"),
        };
        let _ = out.flush();
        if let Ok(Event::Reply { ok, .. }) = event {
            all_ok &= ok;
            replies += 1;
            if replies == args.requests.len() && !args.watch {
                return Ok(all_ok);
            }
        }
    }
    if replies < args.requests.len() {
        return Err("the compositor closed the connection".into());
    }
    Ok(all_ok)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("caelum-msg: {e}");
            ExitCode::from(2)
        }
    }
}

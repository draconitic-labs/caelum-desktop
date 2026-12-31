//! A minimal X11 clipboard client for the Xwayland selection tests.
//!
//! ```text
//! DISPLAY=:N xclip set TEXT [SECONDS] [OPTIONS]   own CLIPBOARD and serve TEXT
//! DISPLAY=:N xclip get [TARGET]                   print CLIPBOARD as UTF-8
//!                                                  (or as TARGET; TARGETS
//!                                                  prints the type names)
//! ```
//!
//! Options of `set`: `--size N` (TEXT repeated to N bytes), `--secret`
//! (also offer `x-kde-passwordManagerHint` = `secret`, as KeePassXC does),
//! `--string` (offer only `STRING`, Latin-1), `--incr N` (serve the text
//! with the INCR protocol in chunks of N bytes), `--log` (print each
//! requested target's name on stderr), `--target NAME` (also serve TEXT
//! under the target NAME, e.g. `image/png`; repeatable), `--only` (offer
//! only the `--target` names), `--delay MS` (wait MS before answering each
//! request, as a busy app does).

use std::process::ExitCode;
use std::time::{Duration, Instant};

use x11rb::CURRENT_TIME;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask, PropMode,
    Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

fn atom(c: &RustConnection, name: &str) -> Result<Atom, String> {
    Ok(c.intern_atom(false, name.as_bytes())
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .atom)
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (c, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
    let root = c.setup().roots[screen].root;
    let win = c.generate_id().map_err(|e| e.to_string())?;
    c.create_window(
        0,
        win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .map_err(|e| e.to_string())?;
    let clipboard = atom(&c, "CLIPBOARD")?;
    let utf8 = atom(&c, "UTF8_STRING")?;
    let targets = atom(&c, "TARGETS")?;
    let prop = atom(&c, "CAELUM_XCLIP")?;
    let e = |e: x11rb::errors::ConnectionError| e.to_string();
    match args.first().map(String::as_str) {
        Some("set") => {
            let opts = SetOptions::parse(&args[1..])?;
            let hint = atom(&c, "x-kde-passwordManagerHint")?;
            let incr = atom(&c, "INCR")?;
            let string: Atom = AtomEnum::STRING.into();
            let (offered, data): (Atom, Vec<u8>) = if opts.string {
                // Latin-1: characters past U+00FF become '?'.
                let latin1 = opts
                    .text
                    .chars()
                    .map(|ch| u8::try_from(u32::from(ch)).unwrap_or(b'?'))
                    .collect();
                (string, latin1)
            } else {
                (utf8, opts.text.clone().into_bytes())
            };
            let extra = opts
                .targets
                .iter()
                .map(|name| atom(&c, name))
                .collect::<Result<Vec<Atom>, String>>()?;
            c.set_selection_owner(win, clipboard, CURRENT_TIME)
                .map_err(e)?;
            c.flush().map_err(e)?;
            // The INCR transfer in progress: requestor, property, bytes sent.
            let mut sending: Option<(Window, Atom, usize)> = None;
            let end = Instant::now() + Duration::from_secs(opts.secs);
            while Instant::now() < end {
                let Some(ev) = c.poll_for_event().map_err(e)? else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                match ev {
                    Event::SelectionRequest(r) => {
                        std::thread::sleep(opts.delay);
                        if opts.log {
                            let name = c.get_atom_name(r.target).map_err(e)?.reply();
                            let name = name.map(|n| String::from_utf8_lossy(&n.name).into_owned());
                            eprintln!("request {}", name.unwrap_or_default());
                        }
                        let property = if r.target == targets {
                            let mut list = vec![targets];
                            if !opts.only {
                                list.push(offered);
                            }
                            list.extend(&extra);
                            if opts.secret {
                                list.push(hint);
                            }
                            c.change_property32(
                                PropMode::REPLACE,
                                r.requestor,
                                r.property,
                                AtomEnum::ATOM,
                                &list,
                            )
                            .map_err(e)?;
                            r.property
                        } else if r.target == hint && opts.secret {
                            c.change_property8(
                                PropMode::REPLACE,
                                r.requestor,
                                r.property,
                                AtomEnum::STRING,
                                b"secret",
                            )
                            .map_err(e)?;
                            r.property
                        } else if extra.contains(&r.target) {
                            c.change_property8(
                                PropMode::REPLACE,
                                r.requestor,
                                r.property,
                                r.target,
                                &data,
                            )
                            .map_err(e)?;
                            r.property
                        } else if r.target == offered && !opts.only {
                            match opts.incr {
                                Some(chunk) if data.len() > chunk => {
                                    // Watch the requestor's deletes, then
                                    // announce the size.
                                    c.change_window_attributes(
                                        r.requestor,
                                        &ChangeWindowAttributesAux::new()
                                            .event_mask(EventMask::PROPERTY_CHANGE),
                                    )
                                    .map_err(e)?;
                                    c.change_property32(
                                        PropMode::REPLACE,
                                        r.requestor,
                                        r.property,
                                        incr,
                                        &[data.len() as u32],
                                    )
                                    .map_err(e)?;
                                    sending = Some((r.requestor, r.property, 0));
                                }
                                _ => {
                                    c.change_property8(
                                        PropMode::REPLACE,
                                        r.requestor,
                                        r.property,
                                        offered,
                                        &data,
                                    )
                                    .map_err(e)?;
                                }
                            }
                            r.property
                        } else {
                            x11rb::NONE
                        };
                        let notify = SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: r.time,
                            requestor: r.requestor,
                            selection: r.selection,
                            target: r.target,
                            property,
                        };
                        c.send_event(false, r.requestor, EventMask::NO_EVENT, notify)
                            .map_err(e)?;
                        c.flush().map_err(e)?;
                    }
                    // The requestor took a chunk (or the INCR header): the
                    // next one, then an empty chunk to end.
                    Event::PropertyNotify(p) if p.state == Property::DELETE => {
                        let Some((w, prop, sent)) = sending else {
                            continue;
                        };
                        if p.window != w || p.atom != prop {
                            continue;
                        }
                        let chunk = opts.incr.unwrap_or(data.len());
                        let next = (sent + chunk).min(data.len());
                        c.change_property8(PropMode::REPLACE, w, prop, offered, &data[sent..next])
                            .map_err(e)?;
                        c.flush().map_err(e)?;
                        sending = (sent < data.len()).then_some((w, prop, next));
                    }
                    // The requestor went away mid-transfer.
                    Event::Error(_) => sending = None,
                    Event::SelectionClear(_) => return Ok(()),
                    _ => {}
                }
            }
            Ok(())
        }
        Some("get") => {
            let want = match args.get(1) {
                Some(name) => atom(&c, name)?,
                None => utf8,
            };
            c.convert_selection(win, clipboard, want, prop, CURRENT_TIME)
                .map_err(e)?;
            c.flush().map_err(e)?;
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end {
                let Some(ev) = c.poll_for_event().map_err(e)? else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                if let Event::SelectionNotify(n) = ev {
                    if n.property == x11rb::NONE {
                        return Err("selection refused".into());
                    }
                    let reply = c
                        .get_property(true, win, prop, AtomEnum::ANY, 0, u32::MAX / 4)
                        .map_err(e)?
                        .reply()
                        .map_err(|e| e.to_string())?;
                    if want == targets {
                        let names: Vec<String> = reply
                            .value32()
                            .into_iter()
                            .flatten()
                            .map(|a| {
                                c.get_atom_name(a)
                                    .ok()
                                    .and_then(|r| r.reply().ok())
                                    .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                                    .unwrap_or_default()
                            })
                            .collect();
                        println!("{}", names.join(" "));
                    } else {
                        println!("{}", String::from_utf8_lossy(&reply.value));
                    }
                    return Ok(());
                }
            }
            Err("no answer".into())
        }
        _ => Err(
            "usage: xclip set TEXT [SECONDS] [--size N] [--secret] [--string] \
             [--incr N] [--log] [--target NAME]... [--only] [--delay MS] | xclip get [TARGET]"
                .into(),
        ),
    }
}

/// The arguments of `set`.
struct SetOptions {
    text: String,
    secs: u64,
    secret: bool,
    log: bool,
    string: bool,
    incr: Option<usize>,
    targets: Vec<String>,
    only: bool,
    delay: Duration,
}

impl SetOptions {
    fn parse(args: &[String]) -> Result<SetOptions, String> {
        let mut text = args.first().ok_or("set needs TEXT")?.clone();
        let mut o = SetOptions {
            text: String::new(),
            secs: 10,
            secret: false,
            log: false,
            string: false,
            incr: None,
            targets: Vec::new(),
            only: false,
            delay: Duration::ZERO,
        };
        let num = |v: Option<&String>, what: &str| -> Result<usize, String> {
            v.and_then(|s| s.parse().ok())
                .ok_or_else(|| format!("{what} needs a number"))
        };
        let mut it = args[1..].iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--secret" => o.secret = true,
                "--log" => o.log = true,
                "--string" => o.string = true,
                "--only" => o.only = true,
                "--delay" => o.delay = Duration::from_millis(num(it.next(), "--delay")? as u64),
                "--target" => o
                    .targets
                    .push(it.next().ok_or("--target needs a NAME")?.clone()),
                "--incr" => o.incr = Some(num(it.next(), "--incr")?.max(1)),
                "--size" => {
                    let n = num(it.next(), "--size")?;
                    if text.is_empty() {
                        return Err("--size needs a non-empty TEXT".into());
                    }
                    text = text.repeat(n / text.len() + 1);
                    let mut cut = n;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                }
                s => o.secs = s.parse().map_err(|_| format!("unknown argument {s}"))?,
            }
        }
        o.text = text;
        Ok(o)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xclip: {e}");
            ExitCode::FAILURE
        }
    }
}

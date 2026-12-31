//! The headless toolchain: `info`, `check`, `render`, `bench`, `new`,
//! `list`, `select`, and the live engine's `reload`, `status` and
//! `param`. Everything but `select`, `reload`, `status` and `param` runs
//! without a display.

use crate::gpu::{self, Gpu, Priority};
use crate::inputs::{self, DesktopState, Frame, Location, Pointer, Weather};
use crate::pkg::{self, Diagnostic, Filter, Package};
use crate::render::{Offscreen, Renderer};
use serde_json::json;
use smithay::backend::egl::fence::EGLFence;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const USAGE: &str = "\
caelum-wallpaper: Caelum's wallpaper engine and its toolchain.

Packages are directories with a wallpaper.toml; a bare NAME is looked up in
~/.local/share/caelum/wallpapers/ (then $XDG_DATA_DIRS). AUTHORING.md is the
guide.

  info   [--device D] [--json]
  check  PKG [--size WxH] [--strict] [--device D] [--json] [--param k=v]...
  render PKG --out DIR [--time T,T,...] [--size WxH] [--native] [--fps F]
             [--param k=v]... [--pointer X,Y[,down]] [--desktop I,N]
             [--location LAT,LON] [--unix SECONDS] [--weather JSON]
             [--device D] [--json]
  bench  PKG [--size WxH] [--frames N] [--compare-readback] [--device D] [--json]
  new    NAME [--template basic|feedback|particles] [--dir DIR]
  list   [--json]
  select PKG [--force] [--fps F] [--scale S] [--fallback IMAGE] [--config PATH]
  reload | status [--json] | param NAME=VALUE | capture FILE.png
         (the running engine on this WAYLAND_DISPLAY)
  run    (the live engine; caelum-shell starts it)

Devices: nvidia, amd, intel or /dev/dri/renderD*; default: the card with a
monitor (the compositor's). Errors print as FILE:LINE: error: MESSAGE.
Exit codes: 0 ok, 1 package errors, 2 usage or system error, 3 GPU hang.
";

/// Seconds a frame may take before the CLI calls it a hang.
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// The command line: `argv` without the program's name; the exit code.
pub fn run(argv: &[String]) -> i32 {
    let Some(cmd) = argv.first() else {
        eprint!("{USAGE}");
        return 2;
    };
    let a = Args::parse(&argv[1..]);
    if a.has("help") || matches!(cmd.as_str(), "help" | "--help" | "-h") {
        print!("{USAGE}");
        return 0;
    }
    match cmd.as_str() {
        "info" => info(&a),
        "check" => check(&a),
        "render" => render(&a),
        "bench" => bench(&a),
        "new" => new(&a),
        "list" => list(&a),
        "select" => select(&a),
        "reload" => reload(&a),
        "status" => status(&a),
        "param" => param(&a),
        "capture" => capture(&a),
        "run" => crate::live::run(&a),
        other => {
            eprintln!("caelum-wallpaper: unknown command `{other}`\n");
            eprint!("{USAGE}");
            2
        }
    }
}

pub struct Args {
    pub pos: Vec<String>,
    pub opts: BTreeMap<String, Vec<String>>,
}

impl Args {
    pub fn parse(v: &[String]) -> Args {
        let mut pos = Vec::new();
        let mut opts: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let flags = [
            "--json",
            "--strict",
            "--native",
            "--force",
            "--compare-readback",
            "--help",
        ];
        let mut i = 0;
        while i < v.len() {
            let a = &v[i];
            if let Some(name) = a.strip_prefix("--") {
                if let Some((k, val)) = name.split_once('=') {
                    opts.entry(k.to_owned()).or_default().push(val.to_owned());
                } else if flags.contains(&a.as_str()) || i + 1 >= v.len() {
                    opts.entry(name.to_owned()).or_default().push(String::new());
                } else {
                    opts.entry(name.to_owned())
                        .or_default()
                        .push(v[i + 1].clone());
                    i += 1;
                }
            } else {
                pos.push(a.clone());
            }
            i += 1;
        }
        Args { pos, opts }
    }

    pub fn get(&self, k: &str) -> Option<&str> {
        self.opts.get(k).and_then(|v| v.last()).map(String::as_str)
    }

    pub fn has(&self, k: &str) -> bool {
        self.opts.contains_key(k)
    }

    fn all(&self, k: &str) -> &[String] {
        self.opts.get(k).map_or(&[], Vec::as_slice)
    }
}

fn size(s: Option<&str>) -> Result<(u32, u32), String> {
    let s = s.unwrap_or("1920x1080");
    let (w, h) = s
        .split_once('x')
        .ok_or_else(|| format!("--size {s}: expected WxH"))?;
    let w: u32 = w.parse().map_err(|_| format!("--size {s}"))?;
    let h: u32 = h.parse().map_err(|_| format!("--size {s}"))?;
    if w == 0 || h == 0 || w > pkg::MAX_SIDE || h > pkg::MAX_SIDE {
        return Err(format!("--size {s}: 1..{} a side", pkg::MAX_SIDE));
    }
    Ok((w, h))
}

/// `k=v` pairs, the value as TOML (`speed=0.5`, `tint="#ff0000"`,
/// `dir=[1,0]`).
pub fn params(list: &[String]) -> Result<BTreeMap<String, toml::Value>, String> {
    let mut m = BTreeMap::new();
    for kv in list {
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| format!("--param {kv}: expected NAME=VALUE"))?;
        m.insert(k.trim().to_owned(), parse_value(v.trim())?);
    }
    Ok(m)
}

pub fn parse_value(v: &str) -> Result<toml::Value, String> {
    let t: toml::Table = toml::from_str(&format!("v = {v}"))
        .or_else(|_| toml::from_str(&format!("v = \"{v}\"")))
        .map_err(|e| format!("`{v}`: {e}"))?;
    t.get("v").cloned().ok_or_else(|| format!("`{v}`"))
}

fn print_diags(d: &[Diagnostic]) {
    for x in d {
        eprintln!("{x}");
    }
}

/// Loads `name` (path or installed name) with overrides.
pub fn load(
    name: &str,
    overrides: &BTreeMap<String, toml::Value>,
) -> Result<(Package, Vec<Diagnostic>), Vec<Diagnostic>> {
    let path = pkg::resolve(name).ok_or_else(|| {
        vec![Diagnostic::error(
            None,
            None,
            format!(
                "no package `{name}` (a directory with {} or an installed name)",
                pkg::MANIFEST
            ),
        )]
    })?;
    Package::load(&path, overrides)
}

/// Waits until the GPU has finished everything submitted, up to
/// `timeout`. `Err` names a hang or a lost context.
pub fn finish(gpu: &Gpu, timeout: Duration) -> Result<(), String> {
    let r = match EGLFence::create(&gpu.display) {
        Ok(f) => match f.client_wait(Some(timeout), true) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "the frame did not finish within {} s (a shader that does not end?)",
                timeout.as_secs()
            )),
            Err(e) => Err(format!("waiting for the GPU: {e}")),
        },
        Err(_) => {
            // SAFETY: GL is current.
            unsafe { gpu.gl.Finish() };
            Ok(())
        }
    };
    if let Some(s) = gpu.reset_status() {
        return Err(format!(
            "the GPU context was lost (reset status 0x{s:x}): the shader faulted"
        ));
    }
    r
}

fn open_gpu(a: &Args, prio: Priority) -> Result<Gpu, String> {
    let dev = gpu::pick(a.get("device"))?;
    Gpu::open(&dev, prio)
}

pub fn info(a: &Args) -> i32 {
    let gpu = match open_gpu(a, Priority::Medium) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("caelum-wallpaper: {e}");
            return 2;
        }
    };
    let devs = gpu::devices();
    if a.has("json") {
        println!("{}", json!({ "gpu": gpu.info, "devices": devs }));
    } else {
        for d in &devs {
            println!(
                "{} {} ({}){}",
                d.path.display(),
                d.vendor_name(),
                d.driver,
                if d.connected {
                    ", drives a monitor"
                } else {
                    ""
                }
            );
        }
        let i = &gpu.info;
        println!("\nusing {}: {} / {}", i.device, i.vendor, i.renderer);
        println!("{} | {}", i.version, i.glsl);
        println!(
            "robust context: {}, priority: {}, timer queries: {}, native fences: {}, float linear: {}, #line base {}",
            i.robust, i.priority, i.timer_queries, i.native_fences, i.float_linear, i.line_base
        );
    }
    0
}

/// One frame's inputs from the CLI's options.
fn frame_from(a: &Args, t: f64, wrap: f64, w: u32, h: u32, scale: f64) -> Result<Frame, String> {
    let mut f = Frame::at(t, wrap, w, h, scale);
    if let Some(unix) = a.get("unix") {
        let unix: f64 = unix.parse().map_err(|_| "--unix SECONDS")?;
        f.date = inputs::date(unix);
        let loc = parse_location(a.get("location"))?;
        f.sun = inputs::sun_uniform(unix, f64::from(f.date[3]), loc);
    } else if let Some(loc) = parse_location(a.get("location"))? {
        let unix = inputs::unix_now();
        f.sun = inputs::sun_uniform(unix, f64::from(f.date[3]), Some(loc));
    }
    if let Some(p) = a.get("pointer") {
        let v: Vec<&str> = p.split(',').collect();
        let x: f32 = v
            .first()
            .and_then(|s| s.parse().ok())
            .ok_or("--pointer X,Y[,down]")?;
        let y: f32 = v
            .get(1)
            .and_then(|s| s.parse().ok())
            .ok_or("--pointer X,Y[,down]")?;
        let down = v.get(2).is_some_and(|s| *s == "down" || *s == "1");
        let p = Pointer {
            x,
            y,
            over: true,
            pressed: down,
        };
        f.mouse.update(&p);
        f.pointer = [x, 1.0 - y, 1.0, if down { 1.0 } else { 0.0 }];
    }
    if let Some(d) = a.get("desktop") {
        let (i, n) = d.split_once(',').ok_or("--desktop INDEX,COUNT")?;
        let s = DesktopState {
            index: i.parse().map_err(|_| "--desktop INDEX,COUNT")?,
            count: n.parse().map_err(|_| "--desktop INDEX,COUNT")?,
            active: true,
        };
        let mut dk = inputs::Desktop::default();
        dk.set(s, -100.0);
        f.desktop = dk.uniform(0.0);
    }
    if let Some(w) = a.get("weather") {
        let w: Weather = serde_json::from_str(w).map_err(|e| format!("--weather: {e}"))?;
        f.set_weather(&w);
    }
    Ok(f)
}

fn parse_location(s: Option<&str>) -> Result<Option<Location>, String> {
    let Some(s) = s else { return Ok(None) };
    let (a, b) = s.split_once(',').ok_or("--location LAT,LON")?;
    Ok(Some(Location {
        latitude: a.trim().parse().map_err(|_| "--location LAT,LON")?,
        longitude: b.trim().parse().map_err(|_| "--location LAT,LON")?,
    }))
}

struct Loaded {
    gpu: Gpu,
    r: Renderer,
    warnings: Vec<Diagnostic>,
}

fn load_compile(a: &Args, prio: Priority) -> Result<Loaded, i32> {
    let Some(name) = a.pos.first() else {
        eprintln!("caelum-wallpaper: which package?");
        return Err(2);
    };
    let overrides = params(a.all("param")).map_err(|e| {
        eprintln!("caelum-wallpaper: {e}");
        2
    })?;
    let (p, mut warnings) = load(name, &overrides).map_err(|d| {
        if a.has("json") {
            println!("{}", json!({ "ok": false, "diagnostics": d }));
        } else {
            print_diags(&d);
        }
        1
    })?;
    let gpu = open_gpu(a, prio).map_err(|e| {
        eprintln!("caelum-wallpaper: {e}");
        2
    })?;
    let (r, w) = Renderer::new(&gpu, p).map_err(|d| {
        if a.has("json") {
            println!("{}", json!({ "ok": false, "diagnostics": d }));
        } else {
            print_diags(&d);
        }
        1
    })?;
    warnings.extend(w);
    Ok(Loaded { gpu, r, warnings })
}

/// Renders one frame at `t` into `off`; returns per-pass ns.
fn one_frame(
    l: &mut Loaded,
    a: &Args,
    tg: &mut crate::render::Targets,
    off: &Offscreen,
    t: f64,
    dt: f32,
) -> Result<Vec<u64>, String> {
    let m = &l.r.pkg.manifest;
    let mut f = frame_from(a, t, l.r.pkg.time_wrap(), tg.out[0], tg.out[1], m.scale)?;
    f.dt = dt;
    f.fps = if dt > 0.0 { 1.0 / dt } else { m.fps as f32 };
    l.r.render(&l.gpu, tg, &mut f, off.fbo, true);
    finish(&l.gpu, FRAME_TIMEOUT)?;
    Ok(l.r.timings(&l.gpu).unwrap_or_default())
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1.0e6
}

pub fn check(a: &Args) -> i32 {
    let mut l = match load_compile(a, Priority::Medium) {
        Ok(l) => l,
        Err(c) => return c,
    };
    let (w, h) = match size(a.get("size")) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("caelum-wallpaper: {e}");
            return 2;
        }
    };
    let mut diags = l.warnings.clone();
    // Strict: compile on every other GPU too (Mesa is stricter than
    // NVIDIA's compiler, so code that only NVIDIA accepts shows up).
    if a.has("strict") {
        let me = l.gpu.info.device.clone();
        for d in gpu::devices()
            .into_iter()
            .filter(|d| d.path.display().to_string() != me)
        {
            match Gpu::open(&d, Priority::Low) {
                Ok(g) => {
                    if let Err(ds) = Renderer::new(&g, l.r.pkg.clone()).map(|(r, _)| r.destroy(&g))
                    {
                        for x in ds {
                            let mut x = x;
                            x.message =
                                format!("[{} {}] {}", d.vendor_name(), g.info.renderer, x.message);
                            diags.push(x);
                        }
                    }
                }
                Err(e) => diags.push(Diagnostic::warning(
                    None,
                    None,
                    format!("{}: {e}", d.path.display()),
                )),
            }
        }
    }
    // A frame at the requested size, then timed frames at 1920×1080 (the
    // reference size for costs).
    let run = |l: &mut Loaded, w: u32, h: u32, frames: usize| -> Result<Vec<f64>, String> {
        let mut tg = l.r.targets(&l.gpu, w, h)?;
        let off = Offscreen::new(&l.gpu, tg.render[0], tg.render[1], Filter::Linear)?;
        let mut totals = Vec::new();
        let dt = 1.0 / l.r.pkg.manifest.fps.max(1.0);
        for k in 0..frames {
            let ns = one_frame(l, a, &mut tg, &off, k as f64 * dt, dt as f32)?;
            totals.push(ms(ns.iter().sum()));
        }
        off.destroy(&l.gpu);
        tg.destroy(&l.gpu);
        Ok(totals)
    };
    let first = run(&mut l, w, h, 1);
    let timed = first.and_then(|_| run(&mut l, 1920, 1080, 30));
    let mut ok = !diags.iter().any(Diagnostic::is_error);
    let mut median = None;
    match &timed {
        Ok(t) if !t.is_empty() && t.iter().any(|&x| x > 0.0) => {
            let mut v = t[5.min(t.len() - 1)..].to_vec();
            v.sort_by(|a, b| a.total_cmp(b));
            let m = v[v.len() / 2];
            median = Some(m);
            if let Some(budget) = l.r.pkg.manifest.budget_ms
                && m > budget
            {
                diags.push(Diagnostic::warning(
                    Some(pkg::MANIFEST.into()),
                    None,
                    format!("{m:.2} ms a frame at 1920×1080 is over its budget_ms = {budget}"),
                ));
            }
        }
        Ok(_) => {}
        Err(e) => {
            diags.push(Diagnostic::error(None, None, e.clone()));
            ok = false;
        }
    }
    let r = &l.r;
    let m = &r.pkg.manifest;
    if a.has("json") {
        println!(
            "{}",
            json!({
                "ok": ok,
                "name": m.name,
                "gpu": l.gpu.info.renderer,
                "passes": m.pass.iter().map(|p| &p.name).collect::<Vec<_>>(),
                "uses": r.uses,
                "animated": r.animated(),
                "feedback": r.feedback,
                "fps": m.fps,
                "scale": m.scale,
                "gpu_ms_1080p": median,
                "budget_ms": m.budget_ms,
                "diagnostics": diags,
            })
        );
    } else {
        print_diags(&diags);
        let uses: Vec<&str> = [
            ("time", r.uses.time),
            ("date", r.uses.date),
            ("pointer", r.uses.pointer),
            ("desktop", r.uses.desktop),
            ("sun", r.uses.sun),
            ("weather", r.uses.weather),
            ("audio", r.uses.audio),
        ]
        .iter()
        .filter(|(_, u)| *u)
        .map(|(n, _)| *n)
        .collect();
        println!(
            "{}: {} pass{}, {} at {} fps, scale {}; reads {}",
            m.name,
            m.pass.len(),
            if m.pass.len() == 1 { "" } else { "es" },
            if r.animated() {
                "animated"
            } else {
                "redrawn on input changes"
            },
            m.fps,
            m.scale,
            if uses.is_empty() {
                "nothing but its parameters".to_owned()
            } else {
                uses.join(", ")
            }
        );
        match median {
            Some(t) if r.animated() => println!(
                "GPU {t:.3} ms a frame at 1920×1080 on {}; {:.1} ms of GPU a second at {} fps",
                l.gpu.info.renderer,
                t * m.fps,
                m.fps
            ),
            Some(t) => println!(
                "GPU {t:.3} ms a frame at 1920×1080 on {}; drawn only when an input it reads changes",
                l.gpu.info.renderer
            ),
            None => println!(
                "GPU time: not measured (no timer queries on {})",
                l.gpu.info.renderer
            ),
        }
        println!("{}", if ok { "ok" } else { "FAILED" });
    }
    let hang = matches!(&timed, Err(e) if e.contains("did not finish") || e.contains("lost"));
    if hang {
        // The context may be wedged: leave without tearing it down.
        // SAFETY: exiting the process.
        unsafe { libc::_exit(3) };
    }
    l.r.destroy(&l.gpu);
    if ok { 0 } else { 1 }
}

pub fn render(a: &Args) -> i32 {
    let Some(out) = a.get("out") else {
        eprintln!("caelum-wallpaper: render needs --out DIR");
        return 2;
    };
    let out = PathBuf::from(out);
    if let Err(e) = std::fs::create_dir_all(&out) {
        eprintln!("caelum-wallpaper: {}: {e}", out.display());
        return 2;
    }
    let mut l = match load_compile(a, Priority::Medium) {
        Ok(l) => l,
        Err(c) => return c,
    };
    let code = match render_frames(&mut l, a, &out) {
        Ok(()) => 0,
        Err(e) => {
            if a.has("json") {
                println!("{}", json!({ "ok": false, "error": e }));
            } else {
                eprintln!("caelum-wallpaper: {e}");
            }
            if e.contains("did not finish") || e.contains("lost") {
                // SAFETY: exiting the process.
                unsafe { libc::_exit(3) };
            }
            2
        }
    };
    l.r.destroy(&l.gpu);
    code
}

fn render_frames(l: &mut Loaded, a: &Args, out: &Path) -> Result<(), String> {
    let (w, h) = size(a.get("size"))?;
    let mut times: Vec<f64> = match a.get("time") {
        Some(s) => s
            .split(',')
            .map(|t| t.trim().parse::<f64>().map_err(|_| format!("--time {s}")))
            .collect::<Result<_, _>>()?,
        None => vec![0.0],
    };
    times.sort_by(|a, b| a.total_cmp(b));
    let fps: f64 = match a.get("fps") {
        Some(f) => f.parse().map_err(|_| "--fps F")?,
        None => l.r.pkg.manifest.fps.max(1.0),
    };
    let mut tg = l.r.targets(&l.gpu, w, h)?;
    let off = Offscreen::new(&l.gpu, tg.render[0], tg.render[1], Filter::Linear)?;
    let scaled = (tg.render != [w, h] && !a.has("native"))
        .then(|| Offscreen::new(&l.gpu, w, h, Filter::Linear))
        .transpose()?;
    let mut report = Vec::new();
    let dt = 1.0 / fps;
    // A package with state is simulated from 0 at `fps`, frame k at
    // k·dt, and saved at the last frame at or before each time; one
    // without state renders each time on its own.
    let mut next = 0u64;
    let mut last_ns: Vec<u64> = Vec::new();
    for &t in &times {
        let ns = if l.r.feedback {
            let target = (t / dt + 1e-9).floor().max(0.0) as u64;
            while next <= target {
                last_ns = one_frame(l, a, &mut tg, &off, next as f64 * dt, dt as f32)?;
                next += 1;
            }
            last_ns.clone()
        } else {
            one_frame(l, a, &mut tg, &off, t, dt as f32)?
        };
        let (pixels, pw, ph) = match &scaled {
            Some(s) => {
                off.blit_to(&l.gpu, s);
                (s.read(&l.gpu), s.w, s.h)
            }
            None => (off.read(&l.gpu), off.w, off.h),
        };
        let file = out.join(format!("frame-{t:08.3}.png"));
        crate::image::save_png(&file, pw, ph, &pixels)?;
        let per: Vec<_> =
            l.r.pkg
                .manifest
                .pass
                .iter()
                .zip(ns.iter().chain(std::iter::repeat(&0)))
                .map(|(p, &n)| json!({ "pass": p.name, "gpu_ms": ms(n) }))
                .collect();
        let total = ms(ns.iter().sum());
        if !a.has("json") {
            println!(
                "{}  t={t:.3}s  {pw}x{ph}  GPU {total:.3} ms",
                file.display()
            );
        }
        report.push(json!({ "file": file, "time": t, "width": pw, "height": ph, "gpu_ms": total, "passes": per }));
    }
    if a.has("json") {
        println!(
            "{}",
            json!({ "ok": true, "frames": report, "simulated_frames": next, "warnings": l.warnings })
        );
    } else {
        print_diags(&l.warnings);
        if l.r.feedback {
            println!("(stateful package: simulated {next} frames at {fps} fps from t=0)");
        }
    }
    if let Some(s) = scaled {
        s.destroy(&l.gpu);
    }
    off.destroy(&l.gpu);
    tg.destroy(&l.gpu);
    Ok(())
}

fn stats(v: &mut [f64]) -> serde_json::Value {
    v.sort_by(|a, b| a.total_cmp(b));
    if v.is_empty() {
        return json!(null);
    }
    let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    json!({ "mean": mean, "p50": q(0.5), "p95": q(0.95), "max": q(1.0) })
}

pub fn bench(a: &Args) -> i32 {
    let mut l = match load_compile(a, Priority::Medium) {
        Ok(l) => l,
        Err(c) => return c,
    };
    let r = (|| -> Result<serde_json::Value, String> {
        let (w, h) = size(a.get("size"))?;
        let frames: usize = a
            .get("frames")
            .map_or(Ok(240), |s| s.parse().map_err(|_| "--frames N"))?;
        let mut tg = l.r.targets(&l.gpu, w, h)?;
        let off = Offscreen::new(&l.gpu, tg.render[0], tg.render[1], Filter::Linear)?;
        let n = l.r.pkg.manifest.pass.len();
        let mut per: Vec<Vec<f64>> = vec![Vec::new(); n];
        let mut total = Vec::new();
        let mut cpu = Vec::new();
        let fps = l.r.pkg.manifest.fps.max(1.0);
        let dt = 1.0 / fps;
        // The CPU-mediated path the engine replaces (Deskloop's): read the
        // frame back, copy it into shared memory, upload it again.
        let compare = a.has("compare-readback");
        let mut copy_ms = Vec::new();
        let (ow, oh) = (tg.render[0], tg.render[1]);
        let mut mailbox = vec![0u8; ow as usize * oh as usize * 4];
        let mut readback = vec![0u8; mailbox.len()];
        let upload = if compare {
            Some(Offscreen::new(&l.gpu, ow, oh, Filter::Linear)?)
        } else {
            None
        };
        for k in 0..frames {
            let t0 = Instant::now();
            let ns = one_frame(&mut l, a, &mut tg, &off, k as f64 * dt, dt as f32)?;
            cpu.push(t0.elapsed().as_secs_f64() * 1e3);
            if k >= 10 {
                for (i, x) in ns.iter().enumerate() {
                    per[i].push(ms(*x));
                }
                total.push(ms(ns.iter().sum()));
            }
            if let Some(up) = &upload {
                use smithay::backend::renderer::gles::ffi;
                let gl = &l.gpu.gl;
                let t1 = Instant::now();
                // SAFETY: GL is current; buffers are w×h RGBA8.
                unsafe {
                    gl.BindFramebuffer(ffi::FRAMEBUFFER, off.fbo);
                    gl.PixelStorei(ffi::PACK_ALIGNMENT, 1);
                    gl.ReadPixels(
                        0,
                        0,
                        ow as i32,
                        oh as i32,
                        ffi::RGBA,
                        ffi::UNSIGNED_BYTE,
                        readback.as_mut_ptr() as *mut _,
                    );
                }
                mailbox.copy_from_slice(&readback);
                // SAFETY: as above.
                unsafe {
                    gl.BindTexture(ffi::TEXTURE_2D, up.tex);
                    gl.PixelStorei(ffi::UNPACK_ALIGNMENT, 1);
                    gl.TexSubImage2D(
                        ffi::TEXTURE_2D,
                        0,
                        0,
                        0,
                        ow as i32,
                        oh as i32,
                        ffi::RGBA,
                        ffi::UNSIGNED_BYTE,
                        mailbox.as_ptr() as *const _,
                    );
                }
                finish(&l.gpu, FRAME_TIMEOUT)?;
                if k >= 10 {
                    copy_ms.push(t1.elapsed().as_secs_f64() * 1e3);
                }
            }
        }
        let m = &l.r.pkg.manifest;
        let mean_total = if total.is_empty() {
            0.0
        } else {
            total.iter().sum::<f64>() / total.len() as f64
        };
        let passes: Vec<_> = m
            .pass
            .iter()
            .zip(per.iter_mut())
            .map(|(p, v)| json!({ "pass": p.name, "gpu_ms": stats(v) }))
            .collect();
        let mut out = json!({
            "name": m.name,
            "gpu": l.gpu.info.renderer,
            "size": [w, h],
            "render_size": tg.render,
            "frames": frames,
            "passes": passes,
            "gpu_ms": stats(&mut total),
            "cpu_ms_per_frame_incl_wait": stats(&mut cpu),
            "fps": fps,
            "gpu_ms_per_second": mean_total * fps,
            "gpu_duty_percent": mean_total * fps / 10.0,
            "budget_ms": m.budget_ms,
        });
        if compare {
            let bytes = (ow as u64 * oh as u64 * 4) as f64;
            let mean_copy = if copy_ms.is_empty() {
                0.0
            } else {
                copy_ms.iter().sum::<f64>() / copy_ms.len() as f64
            };
            out["readback_path"] = json!({
                "ms_per_frame": stats(&mut copy_ms),
                "mb_moved_per_frame": 3.0 * bytes / 1.0e6,
                "cpu_ms_per_second": mean_copy * fps,
                "note": "glReadPixels + memcpy into a mailbox + glTexSubImage2D upload, per frame: what a CPU-mediated wallpaper adds; the engine's dmabuf path does none of it",
            });
        }
        if let Some(u) = upload {
            u.destroy(&l.gpu);
        }
        off.destroy(&l.gpu);
        tg.destroy(&l.gpu);
        Ok(out)
    })();
    match r {
        Ok(v) => {
            if a.has("json") {
                println!("{v}");
            } else {
                println!(
                    "{} on {} at {}x{} (render {}x{}), {} frames",
                    v["name"].as_str().unwrap_or(""),
                    v["gpu"].as_str().unwrap_or(""),
                    v["size"][0],
                    v["size"][1],
                    v["render_size"][0],
                    v["render_size"][1],
                    v["frames"]
                );
                for p in v["passes"].as_array().into_iter().flatten() {
                    println!(
                        "  {:<12} mean {:.3} ms  p95 {:.3} ms",
                        p["pass"].as_str().unwrap_or(""),
                        p["gpu_ms"]["mean"].as_f64().unwrap_or(0.0),
                        p["gpu_ms"]["p95"].as_f64().unwrap_or(0.0)
                    );
                }
                println!(
                    "  total        mean {:.3} ms  p95 {:.3} ms",
                    v["gpu_ms"]["mean"].as_f64().unwrap_or(0.0),
                    v["gpu_ms"]["p95"].as_f64().unwrap_or(0.0)
                );
                println!(
                    "  at {} fps: {:.1} ms of GPU a second ({:.2}% duty)",
                    v["fps"],
                    v["gpu_ms_per_second"].as_f64().unwrap_or(0.0),
                    v["gpu_duty_percent"].as_f64().unwrap_or(0.0)
                );
                if let Some(rb) = v.get("readback_path") {
                    println!(
                        "  readback path: {:.3} ms a frame of copies ({:.1} MB moved), {:.1} ms CPU a second at {} fps",
                        rb["ms_per_frame"]["mean"].as_f64().unwrap_or(0.0),
                        rb["mb_moved_per_frame"].as_f64().unwrap_or(0.0),
                        rb["cpu_ms_per_second"].as_f64().unwrap_or(0.0),
                        v["fps"]
                    );
                }
            }
            l.r.destroy(&l.gpu);
            0
        }
        Err(e) => {
            eprintln!("caelum-wallpaper: {e}");
            if e.contains("did not finish") || e.contains("lost") {
                // SAFETY: exiting the process.
                unsafe { libc::_exit(3) };
            }
            2
        }
    }
}

pub fn list(a: &Args) -> i32 {
    let mut found = Vec::new();
    for d in pkg::search_dirs() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        let mut names: Vec<_> = rd
            .flatten()
            .filter(|e| e.path().join(pkg::MANIFEST).is_file())
            .collect();
        names.sort_by_key(|e| e.file_name());
        for e in names {
            let name = e.file_name().to_string_lossy().into_owned();
            if found
                .iter()
                .any(|(n, _, _): &(String, PathBuf, String)| *n == name)
            {
                continue;
            }
            let title = std::fs::read_to_string(e.path().join(pkg::MANIFEST))
                .ok()
                .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
                .and_then(|t| t.get("name").and_then(|v| v.as_str()).map(str::to_owned))
                .unwrap_or_default();
            found.push((name, e.path(), title));
        }
    }
    if a.has("json") {
        let v: Vec<_> = found
            .iter()
            .map(|(n, p, t)| json!({ "name": n, "path": p, "title": t }))
            .collect();
        println!("{}", json!(v));
    } else {
        for (n, p, t) in &found {
            println!("{n:<20} {t:<28} {}", p.display());
        }
    }
    0
}

/// The config file `select` edits: `--config`, `$CAELUM_CONFIG`, else
/// `~/.config/caelum/caelum.toml`.
fn config_path(a: &Args) -> PathBuf {
    a.get("config")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("CAELUM_CONFIG").map(PathBuf::from))
        .unwrap_or_else(caelum_config::paths::config_file)
}

/// Makes the package the desktop's wallpaper: writes
/// `[desktop.wallpaper] kind = "shader"` (keeping comments and the rest of
/// the file; a previous image becomes the fallback) and asks the
/// compositor to reload, which the shell follows.
pub fn select(a: &Args) -> i32 {
    let Some(name) = a.pos.first() else {
        eprintln!("caelum-wallpaper: select which package?");
        return 2;
    };
    // Refuse what does not compile or never finishes a frame (unless --force).
    if !a.has("force") {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("caelum-wallpaper"));
        match std::process::Command::new(exe)
            .arg("check")
            .arg(name)
            .status()
        {
            Ok(s) if s.success() => {}
            Ok(_) => {
                eprintln!(
                    "caelum-wallpaper: not selected: `check` failed (--force selects it anyway)"
                );
                return 1;
            }
            Err(e) => {
                eprintln!("caelum-wallpaper: check: {e}");
                return 2;
            }
        }
    }
    let package = match pkg::resolve(name) {
        // An installed package is written by name, anything else by path.
        Some(p)
            if pkg::search_dirs()
                .iter()
                .any(|d| p.parent() == Some(d.as_path())) =>
        {
            name.clone()
        }
        Some(p) => std::fs::canonicalize(&p).unwrap_or(p).display().to_string(),
        None => {
            eprintln!("caelum-wallpaper: no package `{name}`");
            return 1;
        }
    };
    if let Some(dir) = pkg::resolve(&package) {
        pkg::forget_fault(&dir);
    }
    let path = config_path(a);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = match text.parse() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("caelum-wallpaper: {}: {e}", path.display());
            return 2;
        }
    };
    let desktop = doc.entry("desktop").or_insert(toml_edit::table());
    let Some(desktop) = desktop.as_table_like_mut() else {
        eprintln!(
            "caelum-wallpaper: {}: `desktop` is not a table",
            path.display()
        );
        return 2;
    };
    let old = desktop.get("wallpaper").and_then(|w| w.as_table_like());
    let get = |k: &str| {
        old.and_then(|t| t.get(k))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    };
    let old_kind = get("kind");
    let fallback = a
        .get("fallback")
        .map(str::to_owned)
        .or_else(|| match old_kind.as_deref() {
            Some("image") => get("path"),
            Some("deskloop" | "shader") => get("fallback"),
            _ => None,
        });
    let fill = get("fill");
    let color = get("color");
    let mut t = toml_edit::Table::new();
    t["kind"] = toml_edit::value("shader");
    t["package"] = toml_edit::value(package.clone());
    if let Some(f) = &fallback {
        t["fallback"] = toml_edit::value(f.clone());
    }
    if let Some(f) = fill {
        t["fill"] = toml_edit::value(f);
    }
    if let Some(c) = color {
        t["color"] = toml_edit::value(c);
    }
    for k in ["fps", "scale"] {
        if let Some(v) = a.get(k).and_then(|s| s.parse::<f64>().ok()) {
            t[k] = toml_edit::value(v);
        }
    }
    match params(a.all("param")) {
        Ok(p) if !p.is_empty() => {
            let mut pt = toml_edit::Table::new();
            for (k, v) in p {
                if let Ok(doc) = format!("v = {v}").parse::<toml_edit::DocumentMut>()
                    && let Some(i) = doc.get("v")
                {
                    pt[k.as_str()] = i.clone();
                }
            }
            t["params"] = toml_edit::Item::Table(pt);
        }
        Ok(_) => {}
        Err(e) => {
            eprintln!("caelum-wallpaper: {e}");
            return 2;
        }
    }
    desktop.insert("wallpaper", toml_edit::Item::Table(t));
    let out = doc.to_string();
    if let Err(e) = caelum_config::Config::from_toml(&out) {
        eprintln!("caelum-wallpaper: the edited config would not load, left unchanged: {e}");
        return 2;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("toml.caelum-wallpaper");
    if let Err(e) = std::fs::write(&tmp, &out).and_then(|()| std::fs::rename(&tmp, &path)) {
        eprintln!("caelum-wallpaper: {}: {e}", path.display());
        return 2;
    }
    println!(
        "{}: wallpaper = {package}{}",
        path.display(),
        fallback
            .map(|f| format!(" (fallback {f})"))
            .unwrap_or_default()
    );
    match caelum_ipc::Client::connect().and_then(|mut c| c.send(&caelum_ipc::Request::ReloadConfig))
    {
        Ok(()) => println!("asked the compositor to reload"),
        Err(e) => println!("no compositor to tell ({e}); it applies at the next start"),
    }
    0
}

fn ask_print(a: &Args, req: serde_json::Value) -> i32 {
    match crate::live::ask(req) {
        Ok(v) => {
            let ok = v["ok"].as_bool().unwrap_or(false);
            if a.has("json") {
                println!("{v}");
            } else if let Some(e) = v["error"].as_str() {
                eprintln!("{e}");
            } else if v.get("package").is_some() {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else {
                println!("ok");
            }
            if ok { 0 } else { 1 }
        }
        Err(e) => {
            eprintln!("caelum-wallpaper: {e}");
            2
        }
    }
}

pub fn reload(a: &Args) -> i32 {
    ask_print(a, json!({ "cmd": "reload" }))
}

pub fn status(a: &Args) -> i32 {
    ask_print(a, json!({ "cmd": "status" }))
}

pub fn param(a: &Args) -> i32 {
    let Some((k, v)) = a.pos.first().and_then(|kv| kv.split_once('=')) else {
        eprintln!("caelum-wallpaper: param NAME=VALUE");
        return 2;
    };
    let v = match parse_value(v.trim()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("caelum-wallpaper: {e}");
            return 2;
        }
    };
    ask_print(a, json!({ "cmd": "param", "name": k.trim(), "value": v }))
}

pub fn capture(a: &Args) -> i32 {
    let Some(p) = a.pos.first() else {
        eprintln!("caelum-wallpaper: capture FILE.png");
        return 2;
    };
    let p = std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p));
    ask_print(a, json!({ "cmd": "capture", "path": p }))
}

/// `new`: a package that renders, from one of three starting points.
pub fn new(a: &Args) -> i32 {
    let Some(name) = a.pos.first() else {
        eprintln!("caelum-wallpaper: new NAME");
        return 2;
    };
    let dir = a
        .get("dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| caelum_config::paths::data_home().join("caelum/wallpapers"))
        .join(name);
    if dir.exists() {
        eprintln!("caelum-wallpaper: {} exists", dir.display());
        return 2;
    }
    let t = a.get("template").unwrap_or("basic");
    let Some(files) = template(t) else {
        eprintln!("caelum-wallpaper: no template `{t}` (basic, feedback, particles)");
        return 2;
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("caelum-wallpaper: {}: {e}", dir.display());
        return 2;
    }
    for (f, body) in files {
        let body = body.replace("{{name}}", name);
        if let Err(e) = std::fs::write(dir.join(f), body) {
            eprintln!("caelum-wallpaper: {}: {e}", dir.join(f).display());
            return 2;
        }
    }
    println!("{}", dir.display());
    0
}

/// The files of template `t`.
fn template(t: &str) -> Option<&'static [(&'static str, &'static str)]> {
    Some(match t {
        "basic" => &[
            ("wallpaper.toml", TPL_BASIC_TOML),
            ("image.frag", TPL_BASIC_FRAG),
        ],
        "feedback" => &[
            ("wallpaper.toml", TPL_FEEDBACK_TOML),
            ("state.frag", TPL_FEEDBACK_STATE),
            ("image.frag", TPL_FEEDBACK_IMAGE),
        ],
        "particles" => &[
            ("wallpaper.toml", TPL_PARTICLES_TOML),
            ("sky.frag", TPL_PARTICLES_SKY),
            ("dots.vert", TPL_PARTICLES_VERT),
            ("dots.frag", TPL_PARTICLES_FRAG),
        ],
        _ => return None,
    })
}

const TPL_BASIC_TOML: &str = r#"name = "{{name}}"
fps = 240

[[pass]]
name = "image"
shader = "image.frag"

[params]
speed = { default = 0.2, min = 0.0, max = 2.0, description = "how fast the colours drift" }
"#;

const TPL_BASIC_FRAG: &str = r#"// Shadertoy-style: write fragColor for the pixel at fragCoord.
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    vec3 col = 0.5 + 0.5 * cos(iTime * speed + uv.xyx * 3.0 + vec3(0.0, 2.0, 4.0));
    fragColor = vec4(col, 1.0);
}
"#;

const TPL_FEEDBACK_TOML: &str = r#"name = "{{name}}"
fps = 240

# A state pass that reads its own previous frame, at half resolution.
[[pass]]
name = "state"
shader = "state.frag"
scale = 0.5
format = "rgba16f"
channels = ["state"]

[[pass]]
name = "image"
shader = "image.frag"
channels = ["state"]
"#;

const TPL_FEEDBACK_STATE: &str = r#"// iChannel0 is this pass's previous frame (black on the first).
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    // Steps of 1/30 s since the previous frame: the trail is the same at any frame rate.
    float steps = iTimeDelta * 30.0;
    vec4 prev = texture(iChannel0, uv + vec2(0.0, 0.6 * steps) / iResolution.xy);
    vec2 p = vec2(0.5 + 0.3 * cos(iTime), 0.5 + 0.3 * sin(iTime * 1.3));
    float ink = smoothstep(0.03, 0.0, length((uv - p) * vec2(iResolution.x / iResolution.y, 1.0)));
    fragColor = vec4(prev.rgb * pow(0.985, steps) + ink * steps * vec3(0.4, 0.7, 1.0), 1.0);
}
"#;

const TPL_FEEDBACK_IMAGE: &str = r#"void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec3 c = texture(iChannel0, fragCoord / iResolution.xy).rgb;
    fragColor = vec4(c / (1.0 + c), 1.0);
}
"#;

const TPL_PARTICLES_TOML: &str = r#"name = "{{name}}"
fps = 240

# 2000 points from a vertex shader (no vertex buffers: gl_VertexID is the
# particle), added into a float texture...
[[pass]]
name = "dots"
shader = "dots.frag"
format = "rgba16f"
blend = "add"
draw = { vertex = "dots.vert", primitive = "points", vertices = 2000 }

# ...which the shown pass composes over the sky.
[[pass]]
name = "image"
shader = "sky.frag"
channels = ["dots"]
"#;

const TPL_PARTICLES_SKY: &str = r#"void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    vec3 sky = mix(vec3(0.01, 0.01, 0.04), vec3(0.05, 0.08, 0.2), uv.y);
    fragColor = vec4(sky + texture(dots, uv).rgb, 1.0);
}
"#;

const TPL_PARTICLES_VERT: &str = r#"out float vBright;
void main() {
    float i = float(gl_VertexID);
    vec2 seed = vec2(fract(sin(i * 12.9898) * 43758.5453), fract(sin(i * 78.233) * 12345.678));
    // A whole number of trips per 4096 s, so iTime's wrap is seamless.
    float trips = floor((0.01 + 0.03 * seed.x) * 4096.0);
    vec2 p = vec2(seed.x, fract(seed.y - trips * (iTime / 4096.0)));
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
    gl_PointSize = (1.0 + 2.0 * seed.y) * cOutput.z;
    vBright = 0.3 + 0.7 * seed.y;
}
"#;

const TPL_PARTICLES_FRAG: &str = r#"in float vBright;
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    float d = length(gl_PointCoord - 0.5);
    fragColor = vec4(vec3(0.6, 0.8, 1.0) * vBright * smoothstep(0.5, 0.0, d), 1.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// Every template and every bundled example passes the manifest and
    /// source checks with no warnings (the GPU half is `check`).
    #[test]
    fn templates_and_examples_load() {
        let root = std::env::temp_dir().join(format!("caelum-wp-tpl-{}", std::process::id()));
        for t in ["basic", "feedback", "particles"] {
            let d = root.join(t);
            std::fs::create_dir_all(&d).unwrap();
            for (f, body) in template(t).unwrap() {
                std::fs::write(d.join(f), body.replace("{{name}}", t)).unwrap();
            }
            let (_, w) = crate::pkg::Package::load(&d, &BTreeMap::new())
                .unwrap_or_else(|e| panic!("{t}: {e:?}"));
            assert!(w.is_empty(), "{t}: {w:?}");
        }
        std::fs::remove_dir_all(&root).unwrap();
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("wallpapers");
        for e in ["aurora", "currents", "embers", "horizon"] {
            let (_, w) = crate::pkg::Package::load(&examples.join(e), &BTreeMap::new())
                .unwrap_or_else(|err| panic!("{e}: {err:?}"));
            assert!(w.is_empty(), "{e}: {w:?}");
        }
    }
}

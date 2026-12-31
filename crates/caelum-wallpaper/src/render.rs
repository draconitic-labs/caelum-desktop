//! Running a package on the GPU: its programs and assets (`Renderer`, one
//! per package and context) and the textures its passes draw into
//! (`Targets`, one per output size). The shown pass draws into whatever
//! framebuffer the caller binds: a dmabuf the compositor samples in place
//! (live), or a texture read back to a PNG (the CLI).

use crate::glsl;
use crate::gpu::{Gpu, TIME_ELAPSED_EXT};
use crate::inputs::Frame;
use crate::pkg::{Blend, Diagnostic, Filter, Format, Package, Primitive, Source, Value, Wrap};
use smithay::backend::renderer::gles::ffi;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug)]
pub struct Tex {
    pub id: u32,
    pub w: u32,
    pub h: u32,
}

/// Which inputs some pass reads: derived from the compiled programs'
/// active uniforms, so a package never declares them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Uses {
    pub time: bool,
    pub date: bool,
    pub pointer: bool,
    pub desktop: bool,
    pub sun: bool,
    pub weather: bool,
    pub audio: bool,
}

#[derive(Clone, Copy, Default)]
struct Locs {
    res: i32,
    time: i32,
    dt: i32,
    frame: i32,
    fps: i32,
    mouse: i32,
    date: i32,
    chres: i32,
    output: i32,
    pointer: i32,
    desktop: i32,
    sun: i32,
    weather: i32,
    wind: i32,
    audio: i32,
}

struct Program {
    id: u32,
    locs: Locs,
    /// Distinct channel names: (sampler location, first channel slot).
    samplers: Vec<(i32, usize)>,
    /// Active parameter uniforms: (location, name).
    params: Vec<(i32, String)>,
}

/// The programs and assets of one package on one context.
pub struct Renderer {
    pub pkg: Package,
    programs: Vec<Program>,
    assets: BTreeMap<String, Tex>,
    noise: Tex,
    audio: Tex,
    vao: u32,
    queries: Vec<u32>,
    pub uses: Uses,
    /// Some pass reads its previous frame: frames must keep coming.
    pub feedback: bool,
}

/// One pass's textures at one output size.
struct PassTex {
    tex: [u32; 2],
    fbo: [u32; 2],
    double: bool,
    w: u32,
    h: u32,
    /// Depth and multisample storage: the framebuffer drawn into (0: draw
    /// straight into `fbo`) and its renderbuffers (colour, depth).
    draw_fbo: u32,
    rb: [u32; 2],
}

/// The passes' textures for one output (sizes follow the output).
pub struct Targets {
    /// Output size in pixels.
    pub out: [u32; 2],
    /// The shown pass's size (the package scale applied).
    pub render: [u32; 2],
    passes: Vec<Option<PassTex>>,
    /// Frames drawn into these targets (`iFrame`); 0 after a resize.
    pub frame: i32,
}

fn uloc(gl: &ffi::Gles2, p: u32, name: &str) -> i32 {
    let c = std::ffi::CString::new(name).expect("uniform names have no NUL");
    // SAFETY: GL is current; `p` is a linked program.
    unsafe { gl.GetUniformLocation(p, c.as_ptr()) }
}

fn formats(f: Format) -> (u32, u32, u32) {
    match f {
        Format::Rgba8 => (ffi::RGBA8, ffi::RGBA, ffi::UNSIGNED_BYTE),
        Format::Rgba16f => (ffi::RGBA16F, ffi::RGBA, ffi::HALF_FLOAT),
        Format::Rgba32f => (ffi::RGBA32F, ffi::RGBA, ffi::FLOAT),
    }
}

fn wrap_mode(w: Wrap) -> i32 {
    (match w {
        Wrap::Clamp => ffi::CLAMP_TO_EDGE,
        Wrap::Repeat => ffi::REPEAT,
        Wrap::Mirror => ffi::MIRRORED_REPEAT,
    }) as i32
}

/// A texture with immutable storage and its sampling state.
fn texture(
    gl: &ffi::Gles2,
    w: u32,
    h: u32,
    f: Format,
    filter: Filter,
    wrap: Wrap,
    levels: i32,
) -> u32 {
    let (internal, _, _) = formats(f);
    let (min, mag) = match filter {
        Filter::Linear => (ffi::LINEAR, ffi::LINEAR),
        Filter::Nearest => (ffi::NEAREST, ffi::NEAREST),
        Filter::Mipmap => (ffi::LINEAR_MIPMAP_LINEAR, ffi::LINEAR),
    };
    let mut t = 0;
    // SAFETY: GL is current.
    unsafe {
        gl.GenTextures(1, &mut t);
        gl.BindTexture(ffi::TEXTURE_2D, t);
        gl.TexStorage2D(ffi::TEXTURE_2D, levels, internal, w as i32, h as i32);
        gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, min as i32);
        gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, mag as i32);
        gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_WRAP_S, wrap_mode(wrap));
        gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_WRAP_T, wrap_mode(wrap));
    }
    t
}

/// Uploads RGBA8 rows (top first; `flip` puts them bottom-up as GL's
/// origin wants).
fn upload(
    gl: &ffi::Gles2,
    img: &crate::image::Rgba,
    filter: Filter,
    wrap: Wrap,
    flip: bool,
) -> Tex {
    let levels = if filter == Filter::Mipmap {
        32 - img.width.max(img.height).max(1).leading_zeros() as i32
    } else {
        1
    };
    let t = texture(
        gl,
        img.width,
        img.height,
        Format::Rgba8,
        filter,
        wrap,
        levels,
    );
    let row = img.width as usize * 4;
    let data: std::borrow::Cow<[u8]> = if flip {
        img.data
            .chunks_exact(row)
            .rev()
            .flatten()
            .copied()
            .collect::<Vec<u8>>()
            .into()
    } else {
        (&img.data[..]).into()
    };
    // SAFETY: GL is current; `data` holds width×height RGBA8 texels.
    unsafe {
        gl.PixelStorei(ffi::UNPACK_ALIGNMENT, 1);
        gl.TexSubImage2D(
            ffi::TEXTURE_2D,
            0,
            0,
            0,
            img.width as i32,
            img.height as i32,
            ffi::RGBA,
            ffi::UNSIGNED_BYTE,
            data.as_ptr() as *const _,
        );
        if levels > 1 {
            gl.GenerateMipmap(ffi::TEXTURE_2D);
        }
    }
    Tex {
        id: t,
        w: img.width,
        h: img.height,
    }
}

/// A framebuffer drawing into `tex`; `Err` when the driver cannot render
/// that format.
fn framebuffer(gl: &ffi::Gles2, tex: u32) -> Result<u32, String> {
    let mut f = 0;
    // SAFETY: GL is current; `tex` is a texture of ours.
    unsafe {
        gl.GenFramebuffers(1, &mut f);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, f);
        gl.FramebufferTexture2D(
            ffi::FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::TEXTURE_2D,
            tex,
            0,
        );
        let s = gl.CheckFramebufferStatus(ffi::FRAMEBUFFER);
        if s != ffi::FRAMEBUFFER_COMPLETE {
            gl.DeleteFramebuffers(1, &f);
            return Err(format!("framebuffer incomplete (0x{s:x})"));
        }
        gl.ClearColor(0.0, 0.0, 0.0, 0.0);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
    }
    Ok(f)
}

/// Depth (and multisampled colour) renderbuffers for one pass. Returns the
/// framebuffer to draw into, 0 when depth hangs on the pass's own `fbo`s.
fn attachments(
    gl: &ffi::Gles2,
    f: Format,
    (w, h): (u32, u32),
    samples: u32,
    depth: bool,
    fbo: &[u32],
) -> Result<(u32, [u32; 2]), String> {
    let mut rb = [0u32; 2];
    let mut draw = 0;
    let (w, h, n) = (w as i32, h as i32, samples as i32);
    // SAFETY: GL is current; every object is ours.
    unsafe {
        if samples > 1 {
            gl.GenFramebuffers(1, &mut draw);
            gl.GenRenderbuffers(1, &mut rb[0]);
            gl.BindRenderbuffer(ffi::RENDERBUFFER, rb[0]);
            gl.RenderbufferStorageMultisample(ffi::RENDERBUFFER, n, formats(f).0, w, h);
            gl.BindFramebuffer(ffi::FRAMEBUFFER, draw);
            gl.FramebufferRenderbuffer(
                ffi::FRAMEBUFFER,
                ffi::COLOR_ATTACHMENT0,
                ffi::RENDERBUFFER,
                rb[0],
            );
        }
        if depth {
            gl.GenRenderbuffers(1, &mut rb[1]);
            gl.BindRenderbuffer(ffi::RENDERBUFFER, rb[1]);
            if samples > 1 {
                gl.RenderbufferStorageMultisample(
                    ffi::RENDERBUFFER,
                    n,
                    ffi::DEPTH_COMPONENT24,
                    w,
                    h,
                );
            } else {
                gl.RenderbufferStorage(ffi::RENDERBUFFER, ffi::DEPTH_COMPONENT24, w, h);
            }
            let one = [draw];
            for &t in if samples > 1 { &one[..] } else { fbo } {
                gl.BindFramebuffer(ffi::FRAMEBUFFER, t);
                gl.FramebufferRenderbuffer(
                    ffi::FRAMEBUFFER,
                    ffi::DEPTH_ATTACHMENT,
                    ffi::RENDERBUFFER,
                    rb[1],
                );
            }
        }
        let s = gl.CheckFramebufferStatus(ffi::FRAMEBUFFER);
        if s != ffi::FRAMEBUFFER_COMPLETE {
            return Err(format!("framebuffer incomplete (0x{s:x})"));
        }
    }
    Ok((draw, rb))
}

impl Renderer {
    /// Compiles and links every pass and uploads the assets. `Err` holds
    /// every diagnostic, compile errors mapped to the author's files.
    pub fn new(gpu: &Gpu, pkg: Package) -> Result<(Renderer, Vec<Diagnostic>), Vec<Diagnostic>> {
        let gl = &gpu.gl;
        let base = gpu.info.line_base;
        let mut diags = Vec::new();
        let common = pkg.common.as_ref().map(|(f, _)| f.as_str());
        let last = pkg.manifest.pass.len() - 1;
        let fullscreen = gpu
            .compile(ffi::VERTEX_SHADER, glsl::FULLSCREEN_VS)
            .map_err(|log| {
                vec![Diagnostic::error(
                    Some("<engine>".into()),
                    None,
                    format!("the full-screen vertex shader failed: {log}"),
                )]
            })?;
        let mut programs = Vec::new();
        let mut failed = false;
        for i in 0..pkg.manifest.pass.len() {
            let file = &pkg.sources[i].0.0;
            let fs_src = glsl::fragment(&pkg, i, i == last, base);
            let fs = match gpu.compile(ffi::FRAGMENT_SHADER, &fs_src) {
                Ok(s) => s,
                Err(log) => {
                    diags.extend(glsl::diagnostics(&log, common, file));
                    failed = true;
                    continue;
                }
            };
            let vs = match glsl::vertex(&pkg, i, base) {
                Some(src) => {
                    let vfile = &pkg.sources[i]
                        .1
                        .as_ref()
                        .expect("geometry passes have a vertex file")
                        .0;
                    match gpu.compile(ffi::VERTEX_SHADER, &src) {
                        Ok(s) => s,
                        Err(log) => {
                            diags.extend(glsl::diagnostics(&log, common, vfile));
                            // SAFETY: GL is current; our shader.
                            unsafe { gl.DeleteShader(fs) };
                            failed = true;
                            continue;
                        }
                    }
                }
                None => fullscreen,
            };
            let linked = gpu.link(vs, fs);
            // SAFETY: GL is current; our shaders (the shared vertex shader
            // stays until the end).
            unsafe {
                gl.DeleteShader(fs);
                if vs != fullscreen {
                    gl.DeleteShader(vs);
                }
            }
            let id = match linked {
                Ok(id) => id,
                Err(log) => {
                    diags.push(Diagnostic::error(
                        Some(file.clone()),
                        None,
                        format!("link: {}", log.trim()),
                    ));
                    failed = true;
                    continue;
                }
            };
            let l = |n: &str| uloc(gl, id, n);
            let locs = Locs {
                res: l("iResolution"),
                time: l("iTime"),
                dt: l("iTimeDelta"),
                frame: l("iFrame"),
                fps: l("iFrameRate"),
                mouse: l("iMouse"),
                date: l("iDate"),
                chres: l("iChannelResolution"),
                output: l("cOutput"),
                pointer: l("cPointer"),
                desktop: l("cDesktop"),
                sun: l("cSun"),
                weather: l("cWeather"),
                wind: l("cWind"),
                audio: l("cAudio"),
            };
            let mut samplers: Vec<(i32, usize)> = Vec::new();
            let mut seen: Vec<String> = Vec::new();
            for (k, c) in pkg.channels[i].iter().enumerate() {
                let n = glsl::channel_name(&pkg, c);
                if !seen.contains(&n) {
                    samplers.push((l(&n), k));
                    seen.push(n);
                }
            }
            let params = pkg
                .values
                .keys()
                .map(|n| (l(n), n.clone()))
                .filter(|(loc, _)| *loc >= 0)
                .collect();
            programs.push(Program {
                id,
                locs,
                samplers,
                params,
            });
        }
        // SAFETY: GL is current; the shared vertex shader is ours.
        unsafe { gl.DeleteShader(fullscreen) };
        if failed {
            for p in &programs {
                // SAFETY: GL is current; our programs.
                unsafe { gl.DeleteProgram(p.id) };
            }
            return Err(diags);
        }
        // Assets.
        let mut assets = BTreeMap::new();
        for (name, a) in &pkg.manifest.assets {
            match crate::image::load(&pkg.dir.join(&a.path)) {
                Ok(img)
                    if img.width <= crate::pkg::MAX_SIDE && img.height <= crate::pkg::MAX_SIDE =>
                {
                    assets.insert(name.clone(), upload(gl, &img, a.filter, a.wrap, a.flip));
                }
                Ok(img) => diags.push(Diagnostic::error(
                    Some(crate::pkg::MANIFEST.into()),
                    None,
                    format!(
                        "asset `{name}` is {}×{}: at most {} a side",
                        img.width,
                        img.height,
                        crate::pkg::MAX_SIDE
                    ),
                )),
                Err(e) => diags.push(Diagnostic::error(
                    Some(crate::pkg::MANIFEST.into()),
                    None,
                    format!("asset `{name}`: {e}"),
                )),
            }
        }
        if diags.iter().any(Diagnostic::is_error) {
            return Err(diags);
        }
        let noise = upload(
            gl,
            &crate::image::noise(),
            Filter::Linear,
            Wrap::Repeat,
            false,
        );
        // The audio channel: 512×2 (spectrum, waveform), silent until a
        // source feeds it.
        let audio = Tex {
            id: texture(gl, 512, 2, Format::Rgba8, Filter::Linear, Wrap::Clamp, 1),
            w: 512,
            h: 2,
        };
        let zero = vec![0u8; 512 * 2 * 4];
        // SAFETY: GL is current; the buffer is 512×2 RGBA8.
        unsafe {
            gl.TexSubImage2D(
                ffi::TEXTURE_2D,
                0,
                0,
                0,
                512,
                2,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                zero.as_ptr() as *const _,
            );
        }
        for (i, p) in pkg.manifest.pass.iter().enumerate() {
            if p.format == Format::Rgba32f
                && p.filter == Filter::Linear
                && !gpu.info.float_linear
                && i != last
            {
                diags.push(Diagnostic::warning(
                    Some(crate::pkg::MANIFEST.into()),
                    None,
                    format!(
                        "pass `{}`: this GPU cannot filter rgba32f linearly; sampled as nearest",
                        p.name
                    ),
                ));
            }
        }
        let mut vao = 0;
        let mut queries = vec![0u32; programs.len()];
        // SAFETY: GL is current.
        unsafe {
            gl.GenVertexArrays(1, &mut vao);
            if gpu.info.timer_queries {
                gl.GenQueries(queries.len() as i32, queries.as_mut_ptr());
            }
        }
        let any = |f: fn(&Locs) -> i32| programs.iter().any(|p| f(&p.locs) >= 0);
        let uses = Uses {
            time: any(|l| l.time) || any(|l| l.dt) || any(|l| l.frame) || any(|l| l.fps),
            date: any(|l| l.date),
            pointer: any(|l| l.mouse) || any(|l| l.pointer),
            desktop: any(|l| l.desktop),
            sun: any(|l| l.sun),
            weather: any(|l| l.weather) || any(|l| l.wind),
            audio: any(|l| l.audio) || pkg.channels.iter().flatten().any(|c| *c == Source::Audio),
        };
        let feedback = pkg.has_feedback();
        Ok((
            Renderer {
                pkg,
                programs,
                assets,
                noise,
                audio,
                vao,
                queries,
                uses,
                feedback,
            },
            diags,
        ))
    }

    /// Whether frames must keep coming while shown (time is read, or a
    /// pass carries state from frame to frame).
    pub fn animated(&self) -> bool {
        self.uses.time || self.feedback
    }

    /// The textures for an output of `w`×`h` pixels.
    pub fn targets(&self, gpu: &Gpu, w: u32, h: u32) -> Result<Targets, String> {
        let gl = &gpu.gl;
        let m = &self.pkg.manifest;
        let last = m.pass.len() - 1;
        let size = |s: f64| {
            (
                (f64::from(w) * s).round().max(1.0) as u32,
                (f64::from(h) * s).round().max(1.0) as u32,
            )
        };
        let render = size(m.scale);
        let mut passes = Vec::new();
        for (i, p) in m.pass.iter().enumerate() {
            if i == last {
                passes.push(None);
                continue;
            }
            let (pw, ph) = match p.size {
                Some([a, b]) => (a, b),
                None => size(p.scale.unwrap_or(1.0)),
            };
            let filter = if p.format == Format::Rgba32f && !gpu.info.float_linear {
                Filter::Nearest
            } else {
                p.filter
            };
            let double = self.pkg.feedback[i] || p.clear.as_ref().is_some_and(|c| c.keeps());
            let n = if double { 2 } else { 1 };
            let mut tex = [0; 2];
            let mut fbo = [0; 2];
            for k in 0..n {
                tex[k] = texture(gl, pw, ph, p.format, filter, p.wrap, 1);
                fbo[k] = framebuffer(gl, tex[k])
                    .map_err(|e| format!("pass `{}` ({:?}): {e}", p.name, p.format))?;
            }
            let (draw_fbo, rb) = if p.depth || p.samples > 1 {
                attachments(gl, p.format, (pw, ph), p.samples, p.depth, &fbo[..n])
                    .map_err(|e| format!("pass `{}`: {e}", p.name))?
            } else {
                (0, [0; 2])
            };
            passes.push(Some(PassTex {
                tex,
                fbo,
                double,
                w: pw,
                h: ph,
                draw_fbo,
                rb,
            }));
        }
        Ok(Targets {
            out: [w, h],
            render: [render.0, render.1],
            passes,
            frame: 0,
        })
    }

    /// Draws one frame: every pass, the shown one into `out_fbo` (bound by
    /// the caller's choice: a dmabuf or a texture of `t.render` size).
    /// With `timed`, each pass is bracketed by a timer query.
    pub fn render(&mut self, gpu: &Gpu, t: &mut Targets, f: &mut Frame, out_fbo: u32, timed: bool) {
        let gl = &gpu.gl;
        let m = &self.pkg.manifest;
        let cur = (t.frame & 1) as usize;
        let prev = cur ^ 1;
        let timed = timed && gpu.info.timer_queries;
        // SAFETY: GL is current; every object named is ours and alive.
        unsafe {
            gl.Disable(ffi::DEPTH_TEST);
            gl.Disable(ffi::SCISSOR_TEST);
            gl.Disable(ffi::CULL_FACE);
            gl.BindVertexArray(self.vao);
            for (i, p) in m.pass.iter().enumerate() {
                let prog = &self.programs[i];
                let (fbo, w, h, double) = match &t.passes[i] {
                    Some(pt) => (
                        pt.fbo[if pt.double { cur } else { 0 }],
                        pt.w,
                        pt.h,
                        pt.double,
                    ),
                    None => (out_fbo, t.render[0], t.render[1], false),
                };
                if timed {
                    gl.BeginQuery(TIME_ELAPSED_EXT, self.queries[i]);
                }
                let target = t.passes[i]
                    .as_ref()
                    .map_or(fbo, |pt| if pt.draw_fbo != 0 { pt.draw_fbo } else { fbo });
                gl.BindFramebuffer(ffi::FRAMEBUFFER, target);
                gl.Viewport(0, 0, w as i32, h as i32);
                if p.depth {
                    gl.Enable(ffi::DEPTH_TEST);
                    gl.DepthFunc(ffi::LESS);
                    gl.DepthMask(ffi::TRUE);
                    gl.ClearDepthf(1.0);
                    gl.Clear(ffi::DEPTH_BUFFER_BIT);
                } else {
                    gl.Disable(ffi::DEPTH_TEST);
                }
                // Start: keep (copy the previous frame in), clear, or
                // nothing (a full-screen pass that overwrites).
                match &p.clear {
                    Some(c) if c.keeps() => {
                        if double && let Some(pt) = &t.passes[i] {
                            gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, pt.fbo[prev]);
                            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, fbo);
                            let (w, h) = (w as i32, h as i32);
                            gl.BlitFramebuffer(
                                0,
                                0,
                                w,
                                h,
                                0,
                                0,
                                w,
                                h,
                                ffi::COLOR_BUFFER_BIT,
                                ffi::NEAREST,
                            );
                            gl.BindFramebuffer(ffi::FRAMEBUFFER, fbo);
                        }
                    }
                    Some(crate::pkg::Clear::Color(c)) => {
                        gl.ClearColor(c[0], c[1], c[2], c[3]);
                        gl.Clear(ffi::COLOR_BUFFER_BIT);
                    }
                    _ if p.draw.is_some() || p.blend != Blend::None => {
                        gl.ClearColor(0.0, 0.0, 0.0, 0.0);
                        gl.Clear(ffi::COLOR_BUFFER_BIT);
                    }
                    _ => {}
                }
                match p.blend {
                    Blend::None => gl.Disable(ffi::BLEND),
                    b => {
                        gl.Enable(ffi::BLEND);
                        let (s, d) = match b {
                            Blend::Add => (ffi::ONE, ffi::ONE),
                            Blend::Alpha => (ffi::SRC_ALPHA, ffi::ONE_MINUS_SRC_ALPHA),
                            _ => (ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA),
                        };
                        gl.BlendFunc(s, d);
                    }
                }
                gl.UseProgram(prog.id);
                let l = prog.locs;
                let set4 = |loc: i32, v: [f32; 4]| {
                    if loc >= 0 {
                        gl.Uniform4f(loc, v[0], v[1], v[2], v[3]);
                    }
                };
                if l.res >= 0 {
                    gl.Uniform3f(l.res, w as f32, h as f32, 1.0);
                }
                if l.time >= 0 {
                    gl.Uniform1f(l.time, f.time);
                }
                if l.dt >= 0 {
                    gl.Uniform1f(l.dt, f.dt);
                }
                if l.frame >= 0 {
                    gl.Uniform1i(l.frame, t.frame);
                }
                if l.fps >= 0 {
                    gl.Uniform1f(l.fps, f.fps);
                }
                set4(l.mouse, f.mouse.imouse(w as f32, h as f32));
                set4(l.date, f.date);
                set4(l.output, f.output);
                set4(l.pointer, f.pointer);
                set4(l.desktop, f.desktop);
                set4(l.sun, f.sun);
                set4(l.weather, f.weather);
                set4(l.wind, f.wind);
                set4(l.audio, f.audio);
                // Channels.
                let mut res = [0f32; 24];
                let tex_of = |c: &Source| -> Tex {
                    match c {
                        Source::Pass(j) | Source::Previous(j) => {
                            let pt = t.passes[*j]
                                .as_ref()
                                .expect("the shown pass is never a channel");
                            let k = match c {
                                Source::Previous(_) if pt.double => prev,
                                _ if pt.double => cur,
                                _ => 0,
                            };
                            Tex {
                                id: pt.tex[k],
                                w: pt.w,
                                h: pt.h,
                            }
                        }
                        Source::Asset(a) => self.assets[a],
                        Source::Noise => self.noise,
                        Source::Audio => self.audio,
                    }
                };
                for (k, c) in self.pkg.channels[i].iter().enumerate() {
                    let tx = tex_of(c);
                    res[k * 3] = tx.w as f32;
                    res[k * 3 + 1] = tx.h as f32;
                    res[k * 3 + 2] = 1.0;
                }
                if l.chres >= 0 {
                    gl.Uniform3fv(l.chres, 8, res.as_ptr());
                }
                for (unit, &(loc, k)) in prog.samplers.iter().enumerate() {
                    let tx = tex_of(&self.pkg.channels[i][k]);
                    gl.ActiveTexture(ffi::TEXTURE0 + unit as u32);
                    gl.BindTexture(ffi::TEXTURE_2D, tx.id);
                    if loc >= 0 {
                        gl.Uniform1i(loc, unit as i32);
                    }
                }
                for (loc, name) in &prog.params {
                    match &self.pkg.values[name].1 {
                        Value::Float(x) => gl.Uniform1f(*loc, *x),
                        Value::Int(x) => gl.Uniform1i(*loc, *x),
                        Value::Bool(b) => gl.Uniform1i(*loc, i32::from(*b)),
                        Value::Vec(v) => match v.len() {
                            2 => gl.Uniform2f(*loc, v[0], v[1]),
                            3 => gl.Uniform3f(*loc, v[0], v[1], v[2]),
                            _ => gl.Uniform4f(*loc, v[0], v[1], v[2], v[3]),
                        },
                    }
                }
                match &p.draw {
                    None => gl.DrawArrays(ffi::TRIANGLES, 0, 3),
                    Some(d) => {
                        let mode = match d.primitive {
                            Primitive::Points => ffi::POINTS,
                            Primitive::Lines => ffi::LINES,
                            Primitive::Triangles => ffi::TRIANGLES,
                        };
                        gl.DrawArraysInstanced(mode, 0, d.vertices as i32, d.instances as i32);
                    }
                }
                if target != fbo {
                    gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, target);
                    gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, fbo);
                    let (w, h) = (w as i32, h as i32);
                    gl.BlitFramebuffer(
                        0,
                        0,
                        w,
                        h,
                        0,
                        0,
                        w,
                        h,
                        ffi::COLOR_BUFFER_BIT,
                        ffi::NEAREST,
                    );
                }
                if timed {
                    gl.EndQuery(TIME_ELAPSED_EXT);
                }
            }
            gl.Disable(ffi::BLEND);
            gl.BindVertexArray(0);
        }
        f.mouse.end_frame();
        t.frame = t.frame.wrapping_add(1).max(0);
    }

    /// Each pass's GPU time of the last timed frame, once the GPU has
    /// finished it (`None` before, or without timer queries).
    pub fn timings(&self, gpu: &Gpu) -> Option<Vec<u64>> {
        if !gpu.info.timer_queries || gpu.disjoint() {
            return None;
        }
        self.queries.iter().map(|&q| gpu.query_ns(q)).collect()
    }

    /// Replaces a parameter's value (live tweaks); `false` if the package
    /// has no such parameter.
    pub fn set_param(&mut self, name: &str, v: &toml::Value) -> Result<(), String> {
        let decl = self
            .pkg
            .manifest
            .params
            .get(name)
            .ok_or_else(|| format!("no parameter `{name}`"))?;
        let value = decl.value(v)?;
        let kind = decl.kind()?;
        self.pkg.values.insert(name.to_owned(), (kind, value));
        Ok(())
    }

    /// Frees every GL object of the package (the context stays).
    pub fn destroy(self, gpu: &Gpu) {
        let gl = &gpu.gl;
        // SAFETY: GL is current; all objects are ours.
        unsafe {
            for p in &self.programs {
                gl.DeleteProgram(p.id);
            }
            for t in self.assets.values().chain([&self.noise, &self.audio]) {
                gl.DeleteTextures(1, &t.id);
            }
            gl.DeleteVertexArrays(1, &self.vao);
            if gpu.info.timer_queries {
                gl.DeleteQueries(self.queries.len() as i32, self.queries.as_ptr());
            }
        }
    }

    /// Uploads a new audio row pair (512 spectrum texels, 512 waveform).
    pub fn audio(&self, gpu: &Gpu, rows: &[u8; 512 * 2 * 4]) {
        // SAFETY: GL is current; the buffer is 512×2 RGBA8.
        unsafe {
            gpu.gl.BindTexture(ffi::TEXTURE_2D, self.audio.id);
            gpu.gl.TexSubImage2D(
                ffi::TEXTURE_2D,
                0,
                0,
                0,
                512,
                2,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                rows.as_ptr() as *const _,
            );
        }
    }
}

impl Targets {
    pub fn destroy(self, gpu: &Gpu) {
        let gl = &gpu.gl;
        for pt in self.passes.into_iter().flatten() {
            let n = if pt.double { 2 } else { 1 };
            // SAFETY: GL is current; our objects.
            unsafe {
                gl.DeleteFramebuffers(n, pt.fbo.as_ptr());
                gl.DeleteFramebuffers(1, &pt.draw_fbo);
                gl.DeleteRenderbuffers(2, pt.rb.as_ptr());
                gl.DeleteTextures(n, pt.tex.as_ptr());
            }
        }
    }
}

/// An RGBA8 texture with a framebuffer: the CLI's shown-pass target.
pub struct Offscreen {
    pub tex: u32,
    pub fbo: u32,
    pub w: u32,
    pub h: u32,
}

impl Offscreen {
    pub fn new(gpu: &Gpu, w: u32, h: u32, filter: Filter) -> Result<Offscreen, String> {
        let tex = texture(&gpu.gl, w, h, Format::Rgba8, filter, Wrap::Clamp, 1);
        let fbo = framebuffer(&gpu.gl, tex)?;
        Ok(Offscreen { tex, fbo, w, h })
    }

    /// Scales `self` onto `dst` with the bilinear filter (what the
    /// compositor's sampler does with a scaled wallpaper).
    pub fn blit_to(&self, gpu: &Gpu, dst: &Offscreen) {
        let gl = &gpu.gl;
        // SAFETY: GL is current; both framebuffers are ours.
        unsafe {
            gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, self.fbo);
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, dst.fbo);
            gl.BlitFramebuffer(
                0,
                0,
                self.w as i32,
                self.h as i32,
                0,
                0,
                dst.w as i32,
                dst.h as i32,
                ffi::COLOR_BUFFER_BIT,
                ffi::LINEAR,
            );
            gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
        }
    }

    /// The pixels, top row first (GL reads bottom-up).
    pub fn read(&self, gpu: &Gpu) -> Vec<u8> {
        let gl = &gpu.gl;
        let row = self.w as usize * 4;
        let mut buf = vec![0u8; row * self.h as usize];
        // SAFETY: GL is current; the buffer holds w×h RGBA8.
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, self.fbo);
            gl.PixelStorei(ffi::PACK_ALIGNMENT, 1);
            gl.ReadPixels(
                0,
                0,
                self.w as i32,
                self.h as i32,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                buf.as_mut_ptr() as *mut _,
            );
        }
        buf.chunks_exact(row).rev().flatten().copied().collect()
    }

    pub fn destroy(self, gpu: &Gpu) {
        // SAFETY: GL is current; our objects.
        unsafe {
            gpu.gl.DeleteFramebuffers(1, &self.fbo);
            gpu.gl.DeleteTextures(1, &self.tex);
        }
    }
}

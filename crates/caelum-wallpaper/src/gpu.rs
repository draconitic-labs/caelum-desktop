//! The GPU: a render node (never a card's primary node, so nothing here
//! can become DRM master), a GBM device on it, an EGL display on the GBM
//! platform, and a GLES 3 context of our own.
//!
//! The context is created by hand rather than through Smithay's
//! `EGLContext` (which asks for GLES 2 without a config) so it can ask
//! for GLES 3.2, robust buffer access with lose-context-on-reset (a
//! faulting wallpaper shader costs only this context), and a priority
//! (low for the live wallpaper, so the compositor's context goes first).

use smithay::backend::allocator::gbm::GbmDevice;
use smithay::backend::egl::{self, EGLDisplay, ffi::egl as egl_ffi};
use smithay::backend::renderer::gles::ffi;
use smithay::utils::DeviceFd;
use std::ffi::{CStr, c_void};
use std::fs::OpenOptions;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A render node and what sysfs says about its device.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Device {
    pub path: PathBuf,
    pub vendor: u16,
    pub driver: String,
    /// Some connector of this card is connected to a monitor.
    pub connected: bool,
}

impl Device {
    pub fn vendor_name(&self) -> &'static str {
        match self.vendor {
            0x10de => "nvidia",
            0x1002 => "amd",
            0x8086 => "intel",
            _ => "other",
        }
    }
}

fn read_hex(p: &Path) -> Option<u16> {
    let s = std::fs::read_to_string(p).ok()?;
    u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

/// Every render node, in name order.
pub fn devices() -> Vec<Device> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/dev/dri") else {
        return out;
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("renderD"))
        .collect();
    names.sort();
    for n in names {
        let sys = PathBuf::from("/sys/class/drm").join(&n).join("device");
        let vendor = read_hex(&sys.join("vendor")).unwrap_or(0);
        let driver = std::fs::read_link(sys.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let mut connected = false;
        if let Ok(cards) = std::fs::read_dir(sys.join("drm")) {
            for c in cards.flatten() {
                let cn = c.file_name().to_string_lossy().into_owned();
                if !cn.starts_with("card") {
                    continue;
                }
                if let Ok(conns) = std::fs::read_dir(c.path()) {
                    for k in conns.flatten() {
                        let kn = k.file_name().to_string_lossy().into_owned();
                        if kn.starts_with(&format!("{cn}-"))
                            && std::fs::read_to_string(k.path().join("status"))
                                .is_ok_and(|s| s.trim() == "connected")
                        {
                            connected = true;
                        }
                    }
                }
            }
        }
        out.push(Device {
            path: PathBuf::from("/dev/dri").join(&n),
            vendor,
            driver,
            connected,
        });
    }
    out
}

/// The device for `spec`: a path, `nvidia`/`amd`/`intel`, or `None` for
/// the one the compositor would render on (a card with a connected
/// monitor; then NVIDIA, AMD, Intel). `$CAELUM_WALLPAPER_DEVICE` stands
/// in for a missing `spec`.
pub fn pick(spec: Option<&str>) -> Result<Device, String> {
    let env = std::env::var("CAELUM_WALLPAPER_DEVICE").ok();
    let spec = spec.or(env.as_deref());
    let all = devices();
    if all.is_empty() {
        return Err("no render node in /dev/dri".into());
    }
    match spec {
        Some(s) if s.starts_with('/') => all
            .into_iter()
            .find(|d| d.path == Path::new(s))
            .ok_or_else(|| format!("{s} is not a render node")),
        Some(s) => all
            .into_iter()
            .find(|d| d.vendor_name() == s || d.driver == s)
            .ok_or_else(|| {
                format!("no {s} render node (try nvidia, amd, intel or a /dev/dri/renderD* path)")
            }),
        None => {
            let rank = |d: &Device| {
                let v = match d.vendor {
                    0x10de => 0,
                    0x1002 => 1,
                    0x8086 => 2,
                    _ => 3,
                };
                (!d.connected, v)
            };
            all.into_iter()
                .min_by_key(rank)
                .ok_or_else(|| "no render node".into())
        }
    }
}

/// The render node of the device `dev` (a `dev_t` from linux-dmabuf
/// feedback, which may name a primary node).
pub fn render_node_of(dev: u64) -> Option<PathBuf> {
    let (maj, min) = (libc::major(dev), libc::minor(dev));
    let sys = PathBuf::from(format!("/sys/dev/char/{maj}:{min}/device/drm"));
    if let Ok(rd) = std::fs::read_dir(&sys) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("renderD") {
                return Some(PathBuf::from("/dev/dri").join(n));
            }
        }
    }
    // A render node's own dev_t.
    devices()
        .into_iter()
        .map(|d| d.path)
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.rdev() == dev))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Low,
    Medium,
    High,
}

/// What the context turned out to be.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Info {
    pub device: String,
    pub vendor: String,
    pub renderer: String,
    pub version: String,
    pub glsl: String,
    pub robust: bool,
    pub priority: String,
    pub timer_queries: bool,
    pub native_fences: bool,
    pub float_linear: bool,
    pub line_base: u32,
    pub extensions: Vec<String>,
}

// EGL constants by number (the generated names differ between the KHR,
// EXT and 1.5 spellings).
const CONTEXT_MAJOR_VERSION: i32 = 0x3098;
const CONTEXT_MINOR_VERSION: i32 = 0x30FB;
const CONTEXT_OPENGL_ROBUST_ACCESS_EXT: i32 = 0x30BF;
const CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY_EXT: i32 = 0x3138;
const LOSE_CONTEXT_ON_RESET_EXT: i32 = 0x31BF;
const CONTEXT_PRIORITY_LEVEL_IMG: i32 = 0x3100;
const CONTEXT_PRIORITY_HIGH_IMG: i32 = 0x3101;
const CONTEXT_PRIORITY_MEDIUM_IMG: i32 = 0x3102;
const CONTEXT_PRIORITY_LOW_IMG: i32 = 0x3103;
const EGL_NONE: i32 = 0x3038;
const EGL_OPENGL_ES_API: u32 = 0x30A0;

// GL constants Smithay's GLES 3.2 bindings leave out (extensions).
pub const TIME_ELAPSED_EXT: u32 = 0x88BF;
pub const GPU_DISJOINT_EXT: u32 = 0x8FBB;

type GetQueryObjectui64v = unsafe extern "system" fn(u32, u32, *mut u64);

/// An open GPU: keep it alive while anything made on it is.
pub struct Gpu {
    context: *const c_void,
    pub display: EGLDisplay,
    pub gbm: GbmDevice<DeviceFd>,
    pub gl: ffi::Gles2,
    pub info: Info,
    get_query_u64: Option<GetQueryObjectui64v>,
}

impl Gpu {
    pub fn open(dev: &Device, priority: Priority) -> Result<Gpu, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&dev.path)
            .map_err(|e| format!("{}: {e}", dev.path.display()))?;
        let fd = DeviceFd::from(OwnedFd::from(file));
        let gbm = GbmDevice::new(fd).map_err(|e| format!("GBM on {}: {e}", dev.path.display()))?;
        // SAFETY: the GBM device outlives the display (both in `Gpu`; the
        // display is dropped first, after the context).
        let display = unsafe { EGLDisplay::new(gbm.clone()) }
            .map_err(|e| format!("EGL on {}: {e}", dev.path.display()))?;
        let exts = display.extensions();
        let has = |e: &str| exts.iter().any(|x| x == e);
        if !has("EGL_KHR_surfaceless_context") {
            return Err("EGL_KHR_surfaceless_context missing".into());
        }
        let robust_ok = has("EGL_EXT_create_context_robustness");
        let prio_ok = has("EGL_IMG_context_priority");
        let dpy = **display.get_display_handle();
        // SAFETY: EGL is loaded (the display exists); plain calls.
        unsafe { egl_ffi::BindAPI(EGL_OPENGL_ES_API) };
        let level = match priority {
            Priority::Low => CONTEXT_PRIORITY_LOW_IMG,
            Priority::Medium => CONTEXT_PRIORITY_MEDIUM_IMG,
            Priority::High => CONTEXT_PRIORITY_HIGH_IMG,
        };
        let mut context = std::ptr::null();
        let mut got = (false, false);
        'tries: for minor in [2, 1, 0] {
            for (robust, prio) in [(true, true), (true, false), (false, true), (false, false)] {
                if (robust && !robust_ok) || (prio && !prio_ok) {
                    continue;
                }
                let mut a = vec![CONTEXT_MAJOR_VERSION, 3, CONTEXT_MINOR_VERSION, minor];
                if robust {
                    a.extend([
                        CONTEXT_OPENGL_ROBUST_ACCESS_EXT,
                        1,
                        CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY_EXT,
                        LOSE_CONTEXT_ON_RESET_EXT,
                    ]);
                }
                if prio {
                    a.extend([CONTEXT_PRIORITY_LEVEL_IMG, level]);
                }
                a.push(EGL_NONE);
                // SAFETY: valid display, attribute list ends with NONE.
                let c = unsafe {
                    egl_ffi::CreateContext(
                        dpy,
                        egl_ffi::NO_CONFIG_KHR,
                        egl_ffi::NO_CONTEXT,
                        a.as_ptr(),
                    )
                };
                if !c.is_null() {
                    context = c;
                    got = (robust, prio);
                    break 'tries;
                }
            }
        }
        if context.is_null() {
            return Err(format!("no GLES 3 context on {}", dev.path.display()));
        }
        // SAFETY: surfaceless make-current of the context just made.
        if unsafe { egl_ffi::MakeCurrent(dpy, egl_ffi::NO_SURFACE, egl_ffi::NO_SURFACE, context) }
            == 0
        {
            // SAFETY: the context is ours and not current.
            unsafe { egl_ffi::DestroyContext(dpy, context) };
            return Err("eglMakeCurrent failed".into());
        }
        // SAFETY: loading GL entry points for the current context.
        let gl = ffi::Gles2::load_with(|s| unsafe { egl::get_proc_address(s) });
        let mut info = Info {
            device: dev.path.display().to_string(),
            robust: got.0,
            priority: if got.1 {
                format!("{priority:?}").to_lowercase()
            } else {
                "default".into()
            },
            native_fences: has("EGL_KHR_fence_sync") && has("EGL_ANDROID_native_fence_sync"),
            ..Info::default()
        };
        // SAFETY: GL is current on this thread.
        unsafe {
            let s = |e: u32| {
                let p = gl.GetString(e);
                if p.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(p as *const _).to_string_lossy().into_owned()
                }
            };
            info.vendor = s(ffi::VENDOR);
            info.renderer = s(ffi::RENDERER);
            info.version = s(ffi::VERSION);
            info.glsl = s(ffi::SHADING_LANGUAGE_VERSION);
            let mut n = 0;
            gl.GetIntegerv(ffi::NUM_EXTENSIONS, &mut n);
            for i in 0..n.max(0) as u32 {
                let p = gl.GetStringi(ffi::EXTENSIONS, i);
                if !p.is_null() {
                    info.extensions
                        .push(CStr::from_ptr(p as *const _).to_string_lossy().into_owned());
                }
            }
        }
        let gl_has = |e: &str| info.extensions.iter().any(|x| x == e);
        let get_query_u64 = if gl_has("GL_EXT_disjoint_timer_query") {
            // SAFETY: looking up an extension entry point the driver lists.
            let p = unsafe { egl::get_proc_address("glGetQueryObjectui64vEXT") };
            // SAFETY: the signature of glGetQueryObjectui64vEXT.
            (!p.is_null())
                .then(|| unsafe { std::mem::transmute::<*const c_void, GetQueryObjectui64v>(p) })
        } else {
            None
        };
        info.timer_queries = get_query_u64.is_some();
        info.float_linear = gl_has("GL_OES_texture_float_linear");
        let mut gpu = Gpu {
            context,
            display,
            gbm,
            gl,
            info,
            get_query_u64,
        };
        gpu.info.line_base = gpu.calibrate();
        Ok(gpu)
    }

    /// Whether `#line L` numbers the next line `L` here (see
    /// `glsl::CALIBRATE`).
    fn calibrate(&self) -> u32 {
        match self.compile(ffi::FRAGMENT_SHADER, crate::glsl::CALIBRATE) {
            Ok(s) => {
                // SAFETY: a shader we made.
                unsafe { self.gl.DeleteShader(s) };
                1
            }
            Err(log) => crate::glsl::line_base_from(&log),
        }
    }

    /// Compiles one shader; `Err` is the driver's info log.
    pub fn compile(&self, kind: u32, src: &str) -> Result<u32, String> {
        let gl = &self.gl;
        // SAFETY: GL is current; the source pointer and length are valid
        // for the call.
        unsafe {
            let s = gl.CreateShader(kind);
            let ptr = src.as_ptr() as *const ffi::types::GLchar;
            let len = src.len() as i32;
            gl.ShaderSource(s, 1, &ptr, &len);
            gl.CompileShader(s);
            let mut ok = 0;
            gl.GetShaderiv(s, ffi::COMPILE_STATUS, &mut ok);
            let log = self.shader_log(s);
            if ok == 0 {
                gl.DeleteShader(s);
                return Err(if log.trim().is_empty() {
                    "compile failed (no log)".into()
                } else {
                    log
                });
            }
            Ok(s)
        }
    }

    fn shader_log(&self, s: u32) -> String {
        let gl = &self.gl;
        // SAFETY: GL is current; the buffer has the length GL reported.
        unsafe {
            let mut n = 0;
            gl.GetShaderiv(s, ffi::INFO_LOG_LENGTH, &mut n);
            let mut buf = vec![0u8; n.max(1) as usize];
            let mut got = 0;
            gl.GetShaderInfoLog(s, buf.len() as i32, &mut got, buf.as_mut_ptr() as *mut _);
            buf.truncate(got.max(0) as usize);
            String::from_utf8_lossy(&buf).into_owned()
        }
    }

    /// Links two shaders; `Err` is the info log.
    pub fn link(&self, vs: u32, fs: u32) -> Result<u32, String> {
        let gl = &self.gl;
        // SAFETY: GL is current; the shaders are ours.
        unsafe {
            let p = gl.CreateProgram();
            gl.AttachShader(p, vs);
            gl.AttachShader(p, fs);
            gl.LinkProgram(p);
            let mut ok = 0;
            gl.GetProgramiv(p, ffi::LINK_STATUS, &mut ok);
            if ok == 0 {
                let mut n = 0;
                gl.GetProgramiv(p, ffi::INFO_LOG_LENGTH, &mut n);
                let mut buf = vec![0u8; n.max(1) as usize];
                let mut got = 0;
                gl.GetProgramInfoLog(p, buf.len() as i32, &mut got, buf.as_mut_ptr() as *mut _);
                buf.truncate(got.max(0) as usize);
                gl.DeleteProgram(p);
                return Err(String::from_utf8_lossy(&buf).into_owned());
            }
            gl.DetachShader(p, vs);
            gl.DetachShader(p, fs);
            Ok(p)
        }
    }

    /// The result of a finished `TIME_ELAPSED` query, in nanoseconds.
    pub fn query_ns(&self, q: u32) -> Option<u64> {
        let f = self.get_query_u64?;
        let mut v = 0u64;
        // SAFETY: GL is current; `q` is a query object of ours.
        unsafe {
            let mut avail = 0u32;
            self.gl
                .GetQueryObjectuiv(q, ffi::QUERY_RESULT_AVAILABLE, &mut avail);
            if avail == 0 {
                return None;
            }
            f(q, ffi::QUERY_RESULT, &mut v);
        }
        Some(v)
    }

    /// Whether the GPU reported a disjoint event (timings since are void).
    pub fn disjoint(&self) -> bool {
        if self.get_query_u64.is_none() {
            return false;
        }
        let mut v = 0;
        // SAFETY: GL is current.
        unsafe { self.gl.GetIntegerv(GPU_DISJOINT_EXT, &mut v) };
        v != 0
    }

    /// `Some(status)` once the context was lost to a GPU reset.
    pub fn reset_status(&self) -> Option<u32> {
        if !self.gl.GetGraphicsResetStatus.is_loaded() {
            return None;
        }
        // SAFETY: GL is current.
        let s = unsafe { self.gl.GetGraphicsResetStatus() };
        (s != ffi::NO_ERROR).then_some(s)
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        let dpy = **self.display.get_display_handle();
        // SAFETY: the context is ours; releasing and destroying it.
        unsafe {
            egl_ffi::MakeCurrent(
                dpy,
                egl_ffi::NO_SURFACE,
                egl_ffi::NO_SURFACE,
                egl_ffi::NO_CONTEXT,
            );
            egl_ffi::DestroyContext(dpy, self.context);
        }
    }
}

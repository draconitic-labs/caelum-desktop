//! Shader programs compiled ahead of the compositor.
//!
//! NVIDIA's driver keeps compiled programs in a cache on disk, for one
//! driver version. After a driver update, or with a new Caelum whose
//! shaders changed, each program's first use compiled it on the main
//! thread: the first overview stood still for 0.45 s. The compiler also
//! left some 50 MB in the compositor until the next login.
//!
//! So a child process compiles all of them first and fills the cache. It
//! has to be done before the compositor links its first program: that is
//! when the driver reads the cache's index, once per process. It runs only
//! when the driver or Caelum changed, and if it fails, programs compile on
//! first use as before.

use std::fs::{self, OpenOptions};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use smithay::backend::allocator::gbm::GbmDevice;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::utils::DeviceFd;

use crate::BackendKind;

/// The option that makes this program the child: `--compile-shaders NODE`.
pub const OPTION: &str = "--compile-shaders";
/// A child that takes longer is stuck.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Whether to: in the real session by default, not for each short-lived
/// compositor of a test; `CAELUM_COMPILE_SHADERS=1` or `0` decides for any.
fn wanted(backend: BackendKind) -> bool {
    match std::env::var("CAELUM_COMPILE_SHADERS").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => backend == BackendKind::Udev,
    }
}

/// Fills the driver's cache for the GPU at `node`, unless it is known to be
/// filled. To be called before the first program is linked.
pub fn prepare(backend: BackendKind, node: &Path) {
    if !wanted(backend) {
        return;
    }
    let Some(key) = key(node) else { return };
    let marker = caelum_config::paths::cache_home().join("caelum/shaders");
    if fs::read_to_string(&marker).is_ok_and(|k| k == key) {
        return;
    }
    let started = Instant::now();
    let done = Command::new("/proc/self/exe")
        .arg(OPTION)
        .arg(node)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .inspect_err(|e| tracing::warn!("compiling shaders: {e}"))
        .is_ok_and(|child| finish(child, started + TIMEOUT));
    tracing::info!(
        ms = started.elapsed().as_millis() as u64,
        done,
        "shaders compiled"
    );
    if done
        && let Err(e) = fs::create_dir_all(marker.parent().unwrap_or(&marker))
            .and_then(|()| fs::write(&marker, key))
    {
        tracing::warn!("{}: {e}", marker.display());
    }
}

/// What a filled cache is good for: the driver's version and this binary.
/// `None` if the GPU is not NVIDIA's (Mesa compiles in a few milliseconds)
/// or its cache is off.
fn key(node: &Path) -> Option<String> {
    let name = node.file_name()?;
    let driver =
        fs::read_link(Path::new("/sys/class/drm").join(name).join("device/driver")).ok()?;
    if driver.file_name()? != "nvidia" {
        return None;
    }
    let version = fs::read_to_string("/sys/module/nvidia/version").ok()?;
    let exe = fs::metadata("/proc/self/exe").ok()?;
    Some(format!("{} {} {}", version.trim(), exe.len(), exe.mtime()))
}

/// Waits for `child` until `deadline`; whether it succeeded.
fn finish(mut child: Child, deadline: Instant) -> bool {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            _ => {
                tracing::warn!("compiling shaders took too long");
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// The child: compiles every program on the GPU at `node`. One child does
/// it all: of several at a time, each writes a cache file of its own, and
/// the driver then reads only one of them.
pub fn compile(node: &Path) -> Result<(), String> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(node)
        .map_err(|e| format!("{}: {e}", node.display()))?;
    let gbm =
        GbmDevice::new(DeviceFd::from(OwnedFd::from(file))).map_err(|e| format!("GBM: {e}"))?;
    // SAFETY: the GBM device outlives the display.
    let display = unsafe { EGLDisplay::new(gbm.clone()) }.map_err(|e| format!("EGL: {e}"))?;
    let context = EGLContext::new(&display).map_err(|e| format!("EGL context: {e}"))?;
    // SAFETY: the context is fresh, unshared and not current on any other thread.
    let mut renderer =
        unsafe { super::gles_renderer(context) }.map_err(|e| format!("GLES renderer: {e}"))?;
    // What failed to compile is reported where it is used.
    let _ = crate::color::compile(&mut renderer);
    let _ = crate::wm::thumb::compile(&mut renderer);
    let _ = crate::wm::fx::compile_tints(&mut renderer);
    let _ = crate::protocols::blur::compile(&mut renderer);
    Ok(())
}

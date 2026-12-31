//! Password checks through the system's PAM stack.
//!
//! `libpam.so.0` is loaded at run time: the machine has the library but not
//! its headers (pam-devel), and nothing here needs more than nine symbols.
//! Every attempt is a whole transaction (start, authenticate, refresh
//! credentials, end) on its own handle, run off the UI thread because
//! modules sleep (pam_faildelay) and may talk to devices.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::sync::OnceLock;

const PAM_SUCCESS: c_int = 0;
const PAM_BUF_ERR: c_int = 5;
const PAM_CONV_ERR: c_int = 19;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;
const PAM_REFRESH_CRED: c_int = 0x0010;
const PAM_MAX_NUM_MSG: c_int = 32;
/// Linux-PAM's `PAM_MAX_RESP_SIZE`; a longer answer is cut there anyway.
pub const MAX_PASSWORD: usize = 512 - 1;

#[repr(C)]
struct Message {
    style: c_int,
    text: *const c_char,
}

#[repr(C)]
struct Response {
    resp: *mut c_char,
    retcode: c_int,
}

type ConvFn =
    unsafe extern "C" fn(c_int, *mut *const Message, *mut *mut Response, *mut c_void) -> c_int;

#[repr(C)]
struct Conv {
    conv: ConvFn,
    data: *mut c_void,
}

enum Handle {}

type StartFn =
    unsafe extern "C" fn(*const c_char, *const c_char, *const Conv, *mut *mut Handle) -> c_int;
type StartConfdirFn = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    *const Conv,
    *const c_char,
    *mut *mut Handle,
) -> c_int;
type FlagsFn = unsafe extern "C" fn(*mut Handle, c_int) -> c_int;
type StrerrorFn = unsafe extern "C" fn(*mut Handle, c_int) -> *const c_char;

struct Lib {
    start: StartFn,
    start_confdir: Option<StartConfdirFn>,
    authenticate: FlagsFn,
    setcred: FlagsFn,
    end: FlagsFn,
    strerror: StrerrorFn,
}

fn lib() -> Result<&'static Lib, String> {
    static LIB: OnceLock<Result<Lib, String>> = OnceLock::new();
    LIB.get_or_init(|| {
        // SAFETY: dlopen and dlsym with NUL-terminated names; each symbol is
        // cast to the signature Linux-PAM declares for it in
        // <security/pam_appl.h>. The library stays loaded for the process.
        unsafe {
            let h = libc::dlopen(c"libpam.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if h.is_null() {
                return Err(format!(
                    "cannot load libpam.so.0: {}",
                    CStr::from_ptr(libc::dlerror()).to_string_lossy()
                ));
            }
            let sym = |name: &CStr| {
                let p = libc::dlsym(h, name.as_ptr());
                if p.is_null() {
                    Err(format!("libpam.so.0 has no {}", name.to_string_lossy()))
                } else {
                    Ok(p)
                }
            };
            Ok(Lib {
                start: std::mem::transmute::<*mut c_void, StartFn>(sym(c"pam_start")?),
                start_confdir: sym(c"pam_start_confdir")
                    .ok()
                    .map(|p| std::mem::transmute::<*mut c_void, StartConfdirFn>(p)),
                authenticate: std::mem::transmute::<*mut c_void, FlagsFn>(sym(
                    c"pam_authenticate",
                )?),
                setcred: std::mem::transmute::<*mut c_void, FlagsFn>(sym(c"pam_setcred")?),
                end: std::mem::transmute::<*mut c_void, FlagsFn>(sym(c"pam_end")?),
                strerror: std::mem::transmute::<*mut c_void, StrerrorFn>(sym(c"pam_strerror")?),
            })
        }
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// A password being typed. Its buffer is allocated once at full size, so
/// typing never moves it, and it is zeroed when cleared or dropped.
pub struct Password(Vec<u8>);

impl Default for Password {
    fn default() -> Self {
        Password(Vec::with_capacity(MAX_PASSWORD))
    }
}

impl Password {
    /// Appends `s`; false (and nothing added) past [`MAX_PASSWORD`] bytes.
    pub fn push_str(&mut self, s: &str) -> bool {
        if self.0.len() + s.len() > MAX_PASSWORD || s.contains('\0') {
            return false;
        }
        self.0.extend_from_slice(s.as_bytes());
        true
    }
    /// Removes the last character.
    pub fn pop(&mut self) {
        while let Some(b) = self.0.pop() {
            // SAFETY: the byte just past the new length is still allocated.
            unsafe { std::ptr::write_volatile(self.0.as_mut_ptr().add(self.0.len()), 0) };
            if b & 0xC0 != 0x80 {
                break;
            }
        }
    }
    pub fn clear(&mut self) {
        wipe(&mut self.0);
        self.0.clear();
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Characters typed, for the dots shown.
    pub fn chars(&self) -> usize {
        self.0.iter().filter(|&&b| b & 0xC0 != 0x80).count()
    }
}

impl Drop for Password {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

fn wipe(v: &mut [u8]) {
    for b in v.iter_mut() {
        // SAFETY: a valid, aligned byte of the slice.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// What one attempt came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub ok: bool,
    /// PAM's description of the result, such as "Authentication failure".
    pub message: String,
    /// What modules said along the way (`PAM_TEXT_INFO`, `PAM_ERROR_MSG`).
    pub notes: Vec<String>,
}

struct Talk<'a> {
    password: &'a [u8],
    answered: bool,
    notes: Vec<String>,
}

/// The conversation: the password answers the first hidden prompt; a second
/// prompt of either kind ends the attempt, because the lock screen cannot
/// tell what it would be for; messages are kept for the screen.
unsafe extern "C" fn converse(
    n: c_int,
    msgs: *mut *const Message,
    out: *mut *mut Response,
    data: *mut c_void,
) -> c_int {
    if n <= 0 || n > PAM_MAX_NUM_MSG || msgs.is_null() || out.is_null() || data.is_null() {
        return PAM_CONV_ERR;
    }
    // SAFETY: `data` is the `Talk` that `authenticate` passed to pam_start
    // and outlives the transaction; Linux-PAM passes `n` pointers to
    // messages (an array of pointers, not a pointer to an array); the
    // responses are allocated with calloc because PAM frees them.
    unsafe {
        let talk = &mut *data.cast::<Talk>();
        let resp = libc::calloc(n as usize, size_of::<Response>()).cast::<Response>();
        if resp.is_null() {
            return PAM_BUF_ERR;
        }
        for i in 0..n as usize {
            let m = &**msgs.add(i);
            match m.style {
                PAM_PROMPT_ECHO_OFF if !talk.answered => {
                    talk.answered = true;
                    let p = libc::calloc(talk.password.len() + 1, 1).cast::<u8>();
                    if p.is_null() {
                        free_responses(resp, i);
                        return PAM_BUF_ERR;
                    }
                    std::ptr::copy_nonoverlapping(talk.password.as_ptr(), p, talk.password.len());
                    (*resp.add(i)).resp = p.cast();
                }
                PAM_ERROR_MSG | PAM_TEXT_INFO => {
                    if !m.text.is_null() {
                        talk.notes
                            .push(CStr::from_ptr(m.text).to_string_lossy().into_owned());
                    }
                }
                // PAM_PROMPT_ECHO_ON, a second hidden prompt, or anything else.
                _ => {
                    free_responses(resp, i);
                    return PAM_CONV_ERR;
                }
            }
        }
        *out = resp;
    }
    PAM_SUCCESS
}

/// Frees the first `filled` answers (zeroing them) and the array.
unsafe fn free_responses(resp: *mut Response, filled: usize) {
    // SAFETY: the caller's array from calloc, whose first `filled` entries
    // are null or NUL-terminated strings from calloc.
    unsafe {
        for i in 0..filled {
            let p = (*resp.add(i)).resp;
            if !p.is_null() {
                let len = libc::strlen(p);
                wipe(std::slice::from_raw_parts_mut(p.cast::<u8>(), len));
                libc::free(p.cast());
            }
        }
        libc::free(resp.cast());
    }
}

/// Checks `password` for `user` with the PAM service `service`, whose
/// configuration is read from `confdir` instead of `/etc/pam.d` when given
/// (tests use that to run a throwaway stack). Blocks for as long as the
/// modules take; consumes and wipes the password.
pub fn authenticate(
    service: &str,
    user: &str,
    confdir: Option<&Path>,
    password: Password,
) -> Attempt {
    let fail = |message: String| Attempt {
        ok: false,
        message,
        notes: Vec::new(),
    };
    let lib = match lib() {
        Ok(l) => l,
        Err(e) => return fail(e),
    };
    let (Ok(service_c), Ok(user_c)) = (CString::new(service), CString::new(user)) else {
        return fail("service or user name contains NUL".into());
    };
    let mut talk = Talk {
        password: &password.0,
        answered: false,
        notes: Vec::new(),
    };
    let conv = Conv {
        conv: converse,
        data: (&raw mut talk).cast(),
    };
    let mut h: *mut Handle = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated strings, a conversation whose data
    // outlives the handle, and the handle used only until pam_end.
    unsafe {
        let r = match confdir {
            None => (lib.start)(service_c.as_ptr(), user_c.as_ptr(), &conv, &mut h),
            Some(dir) => {
                let Some(start_confdir) = lib.start_confdir else {
                    return fail("this libpam has no pam_start_confdir".into());
                };
                let Ok(dir_c) = CString::new(dir.as_os_str().as_encoded_bytes()) else {
                    return fail("confdir contains NUL".into());
                };
                start_confdir(
                    service_c.as_ptr(),
                    user_c.as_ptr(),
                    &conv,
                    dir_c.as_ptr(),
                    &mut h,
                )
            }
        };
        if r != PAM_SUCCESS || h.is_null() {
            return fail(format!("pam_start failed ({r})"));
        }
        let r = (lib.authenticate)(h, 0);
        if r == PAM_SUCCESS {
            // Renews tickets and the like; the unlock does not depend on it,
            // as with other lock screens.
            let _ = (lib.setcred)(h, PAM_REFRESH_CRED);
        }
        let message = {
            let s = (lib.strerror)(h, r);
            if s.is_null() {
                format!("PAM error {r}")
            } else {
                CStr::from_ptr(s).to_string_lossy().into_owned()
            }
        };
        (lib.end)(h, r);
        // `password` is wiped when it drops, after the conversation's last use.
        Attempt {
            ok: r == PAM_SUCCESS,
            message,
            notes: std::mem::take(&mut talk.notes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_edits_and_limits() {
        let mut p = Password::default();
        assert!(p.push_str("aé"));
        assert_eq!(p.chars(), 2);
        p.pop();
        assert_eq!(p.0, b"a");
        p.pop();
        p.pop();
        assert!(p.is_empty());
        assert!(!p.push_str("a\0b"));
        assert!(p.push_str(&"x".repeat(MAX_PASSWORD)));
        assert!(!p.push_str("y"), "nothing past the limit");
        let cap = p.0.capacity();
        p.clear();
        assert!(p.is_empty());
        assert_eq!(p.0.capacity(), cap, "the buffer never moves");
        // SAFETY: reading the cleared bytes within capacity.
        let first = unsafe { std::slice::from_raw_parts(p.0.as_ptr(), 4) };
        assert_eq!(first, [0, 0, 0, 0], "cleared bytes are zero");
    }

    #[test]
    fn libpam_loads() {
        let l = lib().expect("libpam.so.0");
        assert!(l.start_confdir.is_some(), "Linux-PAM 1.4 or later");
    }
}

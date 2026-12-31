//! `caelum-qalc`: KDE's calculator engine as a helper process for Caelum's
//! launcher. The launcher's calculator runner applies KRunner's gate and
//! sends what passes; this process evaluates it with the installed
//! libqalculate exactly as `QalculateEngine` does (`src/shim.cpp`), so the
//! results are Kickoff's.
//!
//! Protocol, one line each way, fields separated by tabs and `\`, tab and
//! newline escaped as `\\`, `\t`, `\n`:
//!
//! - request: `id`, a function name to check first (empty for none),
//!   `1` and the lower-cased base prefix when the runner found one (else
//!   `0` and empty), the expression;
//! - reply: `id`, `1` when approximate (else `0`), the result (empty for
//!   none).
//!
//! A request that arrives during an evaluation aborts it, as
//! `QalculateLock` aborts the previous evaluation; only the newest request
//! waiting is evaluated. Evaluations stop after 10 s
//! (`evaluationTimeout`). The process exits when stdin closes.

use std::io::{BufRead, Write};
use std::sync::{Arc, Condvar, Mutex};

#[cfg(qalculate)]
mod ffi {
    use std::ffi::{CStr, CString, c_char, c_int};

    unsafe extern "C" {
        fn caelum_qalc_init() -> c_int;
        fn caelum_qalc_known_function(name: *const c_char) -> c_int;
        fn caelum_qalc_abort();
        fn caelum_qalc_start_control(milliseconds: c_int);
        fn caelum_qalc_stop_control();
        fn caelum_qalc_evaluate(
            expression: *const c_char,
            prefix: *const c_char,
            approximate: *mut c_int,
        ) -> *mut c_char;
        fn caelum_qalc_free(s: *mut c_char);
    }

    pub fn init() -> bool {
        // SAFETY: called once, before any other function.
        unsafe { caelum_qalc_init() != 0 }
    }

    pub fn known_function(name: &str) -> bool {
        let Ok(name) = CString::new(name) else {
            return false;
        };
        // SAFETY: a valid NUL-terminated string; CALCULATOR exists after init.
        unsafe { caelum_qalc_known_function(name.as_ptr()) != 0 }
    }

    pub fn abort() {
        // SAFETY: libqalculate's abort is meant for another thread.
        unsafe { caelum_qalc_abort() }
    }

    pub fn start_control(milliseconds: i32) {
        // SAFETY: only the evaluating thread calls this, before evaluating.
        unsafe { caelum_qalc_start_control(milliseconds) }
    }

    pub fn stop_control() {
        // SAFETY: only the evaluating thread calls this, after evaluating.
        unsafe { caelum_qalc_stop_control() }
    }

    pub fn evaluate(expression: &str, prefix: Option<&str>) -> (String, bool) {
        let (Ok(expression), Ok(prefix)) = (
            CString::new(expression),
            prefix.map(CString::new).transpose(),
        ) else {
            return (String::new(), false);
        };
        let mut approximate = 0;
        // SAFETY: valid strings; the result is a malloc'd C string we free.
        unsafe {
            let out = caelum_qalc_evaluate(
                expression.as_ptr(),
                prefix.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
                &mut approximate,
            );
            if out.is_null() {
                return (String::new(), false);
            }
            let text = CStr::from_ptr(out).to_string_lossy().into_owned();
            caelum_qalc_free(out);
            (text, approximate != 0)
        }
    }
}

#[cfg(not(qalculate))]
mod ffi {
    pub fn init() -> bool {
        false
    }
    pub fn known_function(_: &str) -> bool {
        false
    }
    pub fn abort() {}
    pub fn start_control(_: i32) {}
    pub fn stop_control() {}
    pub fn evaluate(_: &str, _: Option<&str>) -> (String, bool) {
        (String::new(), false)
    }
}

/// `evaluationTimeout` in qalculate_engine.cpp.
const TIMEOUT_MS: i32 = 10_000;

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

struct Request {
    id: String,
    function: String,
    prefix: Option<String>,
    expression: String,
}

fn parse(line: &str) -> Option<Request> {
    let f: Vec<&str> = line.split('\t').collect();
    let [id, function, has_prefix, prefix, expression] = f[..] else {
        return None;
    };
    Some(Request {
        id: unescape(id),
        function: unescape(function),
        prefix: (has_prefix == "1").then(|| unescape(prefix)),
        expression: unescape(expression),
    })
}

#[derive(Default)]
struct Queue {
    next: Option<Request>,
    closed: bool,
}

fn main() {
    if !ffi::init() {
        eprintln!("caelum-qalc: libqalculate is not available");
        std::process::exit(1);
    }
    let shared = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
    let reader = shared.clone();
    std::thread::spawn(move || {
        let (lock, wake) = &*reader;
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Some(request) = parse(&line) else {
                continue;
            };
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            ffi::abort();
            q.next = Some(request);
            wake.notify_one();
        }
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        ffi::abort();
        q.closed = true;
        wake.notify_one();
    });
    let (lock, wake) = &*shared;
    let mut out = std::io::stdout().lock();
    loop {
        let request = {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(r) = q.next.take() {
                    // Under the queue's lock: a later request's abort comes
                    // after this and so reaches this evaluation.
                    ffi::start_control(TIMEOUT_MS);
                    break r;
                }
                if q.closed {
                    return;
                }
                q = wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let (result, approximate) =
            if request.function.is_empty() || ffi::known_function(&request.function) {
                ffi::evaluate(&request.expression, request.prefix.as_deref())
            } else {
                (String::new(), false)
            };
        ffi::stop_control();
        let line = format!(
            "{}\t{}\t{}\n",
            escape(&request.id),
            u8::from(approximate),
            escape(&result)
        );
        if out
            .write_all(line.as_bytes())
            .and_then(|_| out.flush())
            .is_err()
        {
            return;
        }
    }
}

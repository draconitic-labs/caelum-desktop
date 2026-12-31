//! Read-only SQLite queries through the system `libsqlite3.so.0`, loaded
//! at run time (no build dependency): the activity manager's resource
//! database for Recent Files and Firefox's `places.sqlite` for Bookmarks.

use std::ffi::{CString, c_char, c_int, c_void};
use std::path::Path;
use std::sync::OnceLock;

type Db = *mut c_void;
type Stmt = *mut c_void;

type OpenFn = unsafe extern "C" fn(*const c_char, *mut Db, c_int, *const c_char) -> c_int;
type DbFn = unsafe extern "C" fn(Db) -> c_int;
type BusyFn = unsafe extern "C" fn(Db, c_int) -> c_int;
type PrepareFn =
    unsafe extern "C" fn(Db, *const c_char, c_int, *mut Stmt, *mut *const c_char) -> c_int;
// The destructor argument is passed as `SQLITE_TRANSIENT` (-1).
type BindFn = unsafe extern "C" fn(Stmt, c_int, *const c_char, c_int, isize) -> c_int;
type StmtFn = unsafe extern "C" fn(Stmt) -> c_int;
type TextFn = unsafe extern "C" fn(Stmt, c_int) -> *const u8;
type ColFn = unsafe extern "C" fn(Stmt, c_int) -> c_int;

struct Api {
    open: OpenFn,
    close: DbFn,
    busy: BusyFn,
    prepare: PrepareFn,
    bind_text: BindFn,
    step: StmtFn,
    columns: StmtFn,
    text: TextFn,
    bytes: ColFn,
    finalize: StmtFn,
}

const ROW: c_int = 100;
const READONLY: c_int = 0x1;
const NOMUTEX: c_int = 0x8000;

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        // SAFETY: dlopen/dlsym with valid C strings; each symbol is cast to
        // its documented C signature.
        unsafe {
            let h = libc::dlopen(
                c"libsqlite3.so.0".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            );
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($n:literal, $t:ty) => {{
                    let p = libc::dlsym(h, $n.as_ptr());
                    if p.is_null() {
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $t>(p)
                }};
            }
            Some(Api {
                open: sym!(c"sqlite3_open_v2", OpenFn),
                close: sym!(c"sqlite3_close_v2", DbFn),
                busy: sym!(c"sqlite3_busy_timeout", BusyFn),
                prepare: sym!(c"sqlite3_prepare_v2", PrepareFn),
                bind_text: sym!(c"sqlite3_bind_text", BindFn),
                step: sym!(c"sqlite3_step", StmtFn),
                columns: sym!(c"sqlite3_column_count", StmtFn),
                text: sym!(c"sqlite3_column_text", TextFn),
                bytes: sym!(c"sqlite3_column_bytes", ColFn),
                finalize: sym!(c"sqlite3_finalize", StmtFn),
            })
        }
    })
    .as_ref()
}

/// Runs `sql` with `params` bound to `?1`, `?2`, … on the database at
/// `path`, opened read-only; every column as text (NULL as empty).
pub fn query(path: &Path, sql: &str, params: &[&str]) -> Option<Vec<Vec<String>>> {
    let a = api()?;
    let file = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let sql = CString::new(sql).ok()?;
    let params: Vec<CString> = params
        .iter()
        .map(|p| CString::new(*p))
        .collect::<Result<_, _>>()
        .ok()?;
    let mut rows = Vec::new();
    // SAFETY: the handles come from SQLite and are closed on every path;
    // column text is copied before the next step.
    unsafe {
        let mut db: Db = std::ptr::null_mut();
        if (a.open)(file.as_ptr(), &mut db, READONLY | NOMUTEX, std::ptr::null()) != 0 {
            (a.close)(db);
            return None;
        }
        (a.busy)(db, 200);
        let mut st: Stmt = std::ptr::null_mut();
        if (a.prepare)(db, sql.as_ptr(), -1, &mut st, std::ptr::null_mut()) != 0 || st.is_null() {
            (a.close)(db);
            return None;
        }
        for (i, p) in params.iter().enumerate() {
            (a.bind_text)(st, i as c_int + 1, p.as_ptr(), -1, -1);
        }
        let n = (a.columns)(st);
        while (a.step)(st) == ROW {
            let row = (0..n)
                .map(|c| {
                    let t = (a.text)(st, c);
                    if t.is_null() {
                        return String::new();
                    }
                    let len = (a.bytes)(st, c).max(0) as usize;
                    String::from_utf8_lossy(std::slice::from_raw_parts(t, len)).into_owned()
                })
                .collect();
            rows.push(row);
        }
        (a.finalize)(st);
        (a.close)(db);
    }
    Some(rows)
}

/// As `query`, on a copy in Caelum's cache (refreshed when the source is
/// newer), for a database its owner keeps locked, as Firefox does.
pub fn query_copy(path: &Path, sql: &str, params: &[&str]) -> Option<Vec<Vec<String>>> {
    let dir = caelum_config::paths::cache_home().join("caelum/launcher");
    std::fs::create_dir_all(&dir).ok()?;
    let name = path.to_string_lossy().replace('/', "_");
    let copy = dir.join(name);
    let newer = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    if newer(path) > newer(&copy) || newer(&copy).is_none() {
        std::fs::copy(path, &copy).ok()?;
    }
    query(&copy, sql, params)
}

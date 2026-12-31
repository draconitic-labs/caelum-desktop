//! Software Center (plasma-workspace `runners/appstream`): applications
//! the AppStream catalog offers that are not installed, as "Get <name>…",
//! through the installed libappstream (AppStreamQt, which the runner uses,
//! is a thin layer over its C API).
//!
//! The runner's 200 ms pause and its "no `exec://` match so far" check
//! become a filter in [`super::results`]: in Caelum the in-process
//! runners' matches are there at once, so every query is checked against
//! all of them.

use super::worker::{Lib, Reply, Worker};
use super::{Match, Run, RunnerInfo, cr, rank};
use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::sync::{Arc, OnceLock};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::APPSTREAM,
    name: "Software Center",
    unique: false,
    weak: false,
};

/// `AS_COMPONENT_KIND_DESKTOP_APP` (as-component.h, AppStream 1.1.3).
const KIND_DESKTOP_APP: c_int = 2;
/// `AsIconKind`: stock, cached, local.
const ICON_STOCK: c_int = 1;
const ICON_CACHED: c_int = 2;
const ICON_LOCAL: c_int = 3;

type P = *mut c_void;

/// `GPtrArray`'s public layout.
#[repr(C)]
struct PtrArray {
    pdata: *mut P,
    len: c_uint,
}

struct Api {
    pool_search: unsafe extern "C" fn(P, *const c_char) -> P,
    box_size: unsafe extern "C" fn(P) -> c_uint,
    box_index: unsafe extern "C" fn(P, c_uint) -> P,
    kind: unsafe extern "C" fn(P) -> c_int,
    id: unsafe extern "C" fn(P) -> *const c_char,
    name: unsafe extern "C" fn(P) -> *const c_char,
    summary: unsafe extern "C" fn(P) -> *const c_char,
    icons: unsafe extern "C" fn(P) -> *mut PtrArray,
    icon_kind: unsafe extern "C" fn(P) -> c_int,
    icon_name: unsafe extern "C" fn(P) -> *const c_char,
    icon_filename: unsafe extern "C" fn(P) -> *const c_char,
    icon_width: unsafe extern "C" fn(P) -> c_uint,
    unref: unsafe extern "C" fn(P),
}

/// The pool (`InstallerRunner::s_db`).
struct Catalog {
    api: Api,
    pool: P,
}

impl Drop for Catalog {
    fn drop(&mut self) {
        // SAFETY: the pool is ours, and nothing uses it any more.
        unsafe { (self.api.unref)(self.pool) };
    }
}

// SAFETY: the pool is only touched from the runner's own thread.
unsafe impl Send for Catalog {}

impl Catalog {
    fn open() -> Option<Catalog> {
        let lib = Lib::open("libappstream.so.5")?;
        // SAFETY: the types match as-pool.h, as-component(-box).h,
        // as-icon.h and gobject.h.
        unsafe {
            let new: unsafe extern "C" fn() -> P = lib.get("as_pool_new")?;
            let load: unsafe extern "C" fn(P, P, *mut P) -> c_int = lib.get("as_pool_load")?;
            let error_free: unsafe extern "C" fn(P) = lib.get("g_error_free")?;
            let api = Api {
                pool_search: lib.get("as_pool_search")?,
                box_size: lib.get("as_component_box_get_size")?,
                box_index: lib.get("as_component_box_index_safe")?,
                kind: lib.get("as_component_get_kind")?,
                id: lib.get("as_component_get_id")?,
                name: lib.get("as_component_get_name")?,
                summary: lib.get("as_component_get_summary")?,
                icons: lib.get("as_component_get_icons")?,
                icon_kind: lib.get("as_icon_get_kind")?,
                icon_name: lib.get("as_icon_get_name")?,
                icon_filename: lib.get("as_icon_get_filename")?,
                icon_width: lib.get("as_icon_get_width")?,
                unref: lib.get("g_object_unref")?,
            };
            let pool = new();
            if pool.is_null() {
                return None;
            }
            // Like the runner, search what loaded even after errors.
            let mut error: P = std::ptr::null_mut();
            if load(pool, std::ptr::null_mut(), &mut error) == 0 && !error.is_null() {
                eprintln!("caelum-shell: launcher: errors loading the AppStream pool");
                error_free(error);
            }
            // After software sources change, the load rebuilds AppStream's
            // cache in this process, through 370 MB of small blocks.
            caelum_sysui::memory::trim();
            Some(Catalog { api, pool })
        }
    }

    /// `Pool::search`: (id, name, summary, icon) of the desktop
    /// applications found, in the pool's order.
    fn search(&self, q: &str) -> Vec<(String, String, String, String)> {
        let Ok(term) = CString::new(q) else {
            return Vec::new();
        };
        let a = &self.api;
        let text = |p: *const c_char| {
            if p.is_null() {
                String::new()
            } else {
                // SAFETY: a NUL-terminated string owned by the component.
                unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
            }
        };
        let mut out = Vec::new();
        // SAFETY: a live pool; the box is ours to unref, its components
        // live as long as it does.
        unsafe {
            let found = (a.pool_search)(self.pool, term.as_ptr());
            if found.is_null() {
                return out;
            }
            for i in 0..(a.box_size)(found) {
                let c = (a.box_index)(found, i);
                if c.is_null() || (a.kind)(c) != KIND_DESKTOP_APP {
                    continue;
                }
                out.push((
                    text((a.id)(c)),
                    text((a.name)(c)),
                    text((a.summary)(c)),
                    self.icon(c, &text),
                ));
            }
            (a.unref)(found);
        }
        out
    }

    /// `componentIcon`: the local or cached files (the largest, as QIcon
    /// would pick for a list row's size from them), else the first stock
    /// name, else `package-x-generic` when the component has no icons.
    ///
    /// # Safety
    ///
    /// `c` is a live component.
    unsafe fn icon(&self, c: P, text: &dyn Fn(*const c_char) -> String) -> String {
        let a = &self.api;
        // SAFETY: the component's own array.
        let icons = unsafe { (a.icons)(c) };
        // SAFETY: a GPtrArray of AsIcon, or null.
        let list: &[P] = match unsafe { icons.as_ref() } {
            Some(arr) if !arr.pdata.is_null() && arr.len > 0 => unsafe {
                std::slice::from_raw_parts(arr.pdata, arr.len as usize)
            },
            _ => return "package-x-generic".into(),
        };
        let mut file: Option<(c_uint, String)> = None;
        for &icon in list {
            // SAFETY: live icons of the component.
            let kind = unsafe { (a.icon_kind)(icon) };
            if kind == ICON_LOCAL || kind == ICON_CACHED {
                // SAFETY: as above.
                let (w, path) = unsafe { ((a.icon_width)(icon), text((a.icon_filename)(icon))) };
                if !path.is_empty() && file.as_ref().is_none_or(|(fw, _)| w > *fw) {
                    file = Some((w, path));
                }
            } else if kind == ICON_STOCK && file.is_none() {
                // SAFETY: as above.
                return text(unsafe { (a.icon_name)(icon) });
            }
        }
        file.map(|(_, p)| p).unwrap_or_default()
    }
}

/// What `KApplicationTrader::query` would find for a component id: the
/// desktop entry names (file name without `.desktop`) and
/// `X-Flatpak-RenamedFrom` names of the applications with an `Exec`
/// shown on this desktop, lower-cased.
fn installed(index: &crate::apps::AppIndex, desktops: &[String]) -> HashSet<String> {
    let mut names = HashSet::new();
    for e in &index.apps {
        if e.exec.is_empty() || !e.shown_in(desktops) {
            continue;
        }
        if let Some(stem) = e.path.file_stem().and_then(|s| s.to_str()) {
            names.insert(stem.to_lowercase());
        }
        let Ok(text) = std::fs::read_to_string(&e.path) else {
            continue;
        };
        let mut main = false;
        for l in text.lines() {
            let l = l.trim();
            if l.starts_with('[') {
                main = l == "[Desktop Entry]";
            } else if main
                && let Some(v) = l.strip_prefix("X-Flatpak-RenamedFrom")
                && let Some(v) = v.trim_start().strip_prefix('=')
            {
                names.extend(
                    v.split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_lowercase),
                );
            }
        }
    }
    names
}

/// `InstallerRunner::match` after its pause: up to three desktop
/// applications not installed.
fn find(catalog: &Catalog, q: &str, is_installed: &dyn Fn(&str) -> bool) -> Vec<Match> {
    let mut out: Vec<Match> = Vec::new();
    let mut seen = HashSet::new();
    for (id, name, summary, icon) in catalog.search(q) {
        if seen.len() >= 3 {
            break;
        }
        if is_installed(&id) || !seen.insert(id.clone()) {
            continue;
        }
        out.push(Match {
            info: &INFO,
            relevance: if name.to_lowercase() == q.to_lowercase() {
                1.0
            } else {
                0.7
            },
            text: format!("Get {name}\u{2026}"),
            subtext: summary,
            icon,
            category: String::new(),
            category_relevance: cr::LOWEST,
            run: Run::Open(format!("appstream://{id}")),
            actions: Vec::new(),
            app: None,
            multiline: false,
            image: None,
            id,
        });
    }
    out
}

/// Asks the catalog off the UI thread (loading it when needed, as the
/// runner does); `false` (and `reply` dropped) under the runner's two
/// letters. Without libappstream the answer is nothing.
pub fn query(q: &str, reply: Reply) -> bool {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    if super::letters(q) < 2 {
        return false;
    }
    let worker = WORKER.get_or_init(|| {
        type Names = (Arc<crate::apps::AppIndex>, HashSet<String>);
        type State = (Option<Option<Catalog>>, Option<Names>);
        Worker::new("caelum-appstream", |(catalog, names): &mut State, q| {
            let Some(catalog) = catalog.get_or_insert_with(Catalog::open) else {
                return Vec::new();
            };
            let index = crate::apps::index();
            if names.as_ref().is_none_or(|(i, _)| !Arc::ptr_eq(i, &index)) {
                let set = installed(&index, &crate::apps::desktop_names());
                *names = Some((index, set));
            }
            let set = names.as_ref().map(|(_, s)| s);
            let found = find(catalog, q, &|id| {
                let id = id.to_lowercase();
                let bare = id.replace(".desktop", "");
                set.is_some_and(|s| s.contains(&id) || s.contains(&bare))
            });
            // A search leaves up to 60 MB of free blocks behind.
            caelum_sysui::memory::trim();
            found
        })
    });
    worker.ask(q, reply);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `KApplicationTrader`'s view: entry names and `X-Flatpak-RenamedFrom`
    /// of applications with an `Exec` shown here.
    #[test]
    fn installed_names() {
        let dir = caelum_config::paths::cache_home().join(format!(
            "caelum-test/appstream-{}/applications",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = |name: &str, body: &str| {
            std::fs::write(
                dir.join(name),
                format!("[Desktop Entry]\nType=Application\nName=X\n{body}"),
            )
            .unwrap();
        };
        entry(
            "org.kde.Kate.desktop",
            "Exec=kate\nX-Flatpak-RenamedFrom=kate.desktop;Old.Kate;\n",
        );
        entry("NoExec.desktop", "Exec=\n");
        entry("gnome-only.desktop", "Exec=x\nOnlyShowIn=GNOME;\n");
        entry("hidden-menu.desktop", "Exec=x\nNoDisplay=true\n");
        let index = crate::apps::AppIndex::load(
            std::slice::from_ref(&dir),
            &["KDE".to_owned()],
            &crate::apps::Locale::parse("C"),
        );
        let names = installed(&index, &["KDE".to_owned()]);
        let mut v: Vec<&str> = names.iter().map(String::as_str).collect();
        v.sort();
        assert_eq!(
            v,
            ["hidden-menu", "kate.desktop", "old.kate", "org.kde.kate"]
        );
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    /// Against the installed catalog: at most three desktop applications,
    /// none installed, as "Get <name>…" at the lowest category relevance.
    #[test]
    fn catalog() {
        let Some(c) = Catalog::open() else {
            eprintln!("no libappstream: skipped");
            return;
        };
        let found = c.search("editor");
        if found.is_empty() {
            eprintln!("empty AppStream catalog: skipped");
            return;
        }
        let ms = find(&c, "editor", &|_| false);
        assert!(!ms.is_empty() && ms.len() <= 3, "{ms:?}");
        let ids: HashSet<&str> = ms.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), ms.len());
        for m in &ms {
            assert!(
                m.text.starts_with("Get ") && m.text.ends_with('\u{2026}'),
                "{}",
                m.text
            );
            assert_eq!(m.category_relevance, cr::LOWEST);
            assert_eq!(m.run, Run::Open(format!("appstream://{}", m.id)));
            assert!(!m.icon.is_empty(), "{}", m.id);
        }
        assert!(find(&c, "editor", &|_| true).is_empty());
        // An exact name scores 1.
        let (_, name, ..) = &found[0];
        let exact = find(&c, name, &|_| false);
        assert!(
            exact
                .iter()
                .any(|m| m.relevance == 1.0 && m.text == format!("Get {name}\u{2026}")),
            "{exact:?}"
        );
    }
}

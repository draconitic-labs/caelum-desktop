//! `clipboard`: clipboard history (Plasma's `org.kde.plasma.clipboard` and
//! Klipper's defaults: 20 entries, kept across sessions, the clipboard
//! never left empty).
//!
//! The compositor reports each new selection (`Event::Clipboard`); a pick
//! goes back as `Request::SetClipboard`. The history is written to
//! `~/.local/state/caelum/clipboard.json` (mode 0600) two seconds after
//! the last change, on a worker thread. Meta+V
//! (`Action::ClipboardMenu`) opens the list at the pointer: an invisible
//! full-output surface learns where the pointer is from the enter event
//! the compositor sends when it maps, then the menu opens there; typing
//! searches it, Delete removes an entry, a click outside or Escape closes it.
//!
//! Once, Klipper's history (`~/.local/share/klipper/history3.sqlite`,
//! read only, with the `sqlite3` program) joins the end of this one, so
//! switching from Plasma keeps it; `clipboard.klipper` beside
//! `clipboard.json` records that it was taken.

use super::cell::Cell as PressCell;
use super::icon::Icon;
use super::{Category, ItemContext, ItemCx, ItemView, Status, TrayItem};
use crate::widget::Msg;
use caelum_config::Action;
use caelum_ipc::{Event, Request};
use std::any::Any;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use wisp::event::{Event as UiEvent, Key, KeyEvent, PointerKind};
use wisp::prelude::*;
use wisp::ui::widgets::Align;
use wisp::ui::{Constraints, EventCx, LayoutCx, Widget};
use wisp::{Anchor, KeyboardMode, Layer, LayerOptions, Point, WindowId};

/// Klipper's `MaxClipItems` default.
const DEFAULT_CAP: usize = 20;
const SAVE_AFTER: Duration = Duration::from_secs(2);
const MENU_W: f32 = 380.0;
const ROW_H: f32 = 30.0;
const MENU_PAD: f32 = 6.0;
/// How long to wait for the pointer before centring the menu.
const POINTER_WAIT: Duration = Duration::from_millis(200);

pub fn new(cx: &ItemContext) -> Box<dyn TrayItem> {
    let cap = cx
        .widget
        .options
        .get("clipboard_history")
        .and_then(|v| v.as_integer())
        .map_or(DEFAULT_CAP, |n| n.clamp(1, 2048) as usize);
    let path = state_path();
    let mut entries = path.as_deref().map(load).unwrap_or_default();
    entries.truncate(cap);
    if let Some(p) = path.as_deref() {
        take_klipper(&mut entries, cap, &klipper_path(), p);
    }
    Box::new(Clipboard {
        entries,
        cap,
        path,
        saves: 0,
        filter: String::new(),
        menu: None,
        menus: 0,
        restored: false,
    })
}

/// `$XDG_STATE_HOME/caelum/clipboard.json`.
fn state_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("caelum/clipboard.json"))
}

/// `$XDG_DATA_HOME/klipper/history3.sqlite`.
fn klipper_path() -> PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_default();
    data.join("klipper/history3.sqlite")
}

/// Adds Klipper's history after `entries` (what was copied under Caelum
/// is newer), without repeats, up to `cap`, and saves the result to `to`;
/// once: the mark beside `to` says it was done, and is left only when the
/// database was read or does not exist.
fn take_klipper(entries: &mut Vec<String>, cap: usize, db: &Path, to: &Path) {
    let mark = to.with_extension("klipper");
    if mark.exists() {
        return;
    }
    let Some(old) = read_klipper(db, cap) else {
        return;
    };
    let before = entries.len();
    for e in old {
        if entries.len() < cap && !entries.contains(&e) {
            entries.push(e);
        }
    }
    if entries.len() > before {
        if let Err(e) = save(to, entries) {
            eprintln!("caelum-shell: clipboard: {e}");
            return;
        }
        eprintln!(
            "caelum-shell: clipboard: {} entries from Klipper",
            entries.len() - before
        );
    }
    if let Some(dir) = mark.parent() {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir);
    }
    if let Err(e) = std::fs::write(&mark, "") {
        eprintln!("caelum-shell: clipboard: {}: {e}", mark.display());
    }
}

/// Klipper's text entries, most recently used first, at most `cap`: none
/// without the database, `None` when it could not be read.
fn read_klipper(db: &Path, cap: usize) -> Option<Vec<String>> {
    if !db.exists() {
        return Some(Vec::new());
    }
    let uri = format!("file:{}?mode=ro", db.display());
    let out = std::process::Command::new("sqlite3")
        .args(["-readonly", "-json", &uri])
        .arg(format!(
            "SELECT text FROM main WHERE text IS NOT NULL AND text <> '' \
             ORDER BY last_used_time DESC LIMIT {cap}"
        ))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    // sqlite3 prints nothing at all for no rows.
    if out.stdout.iter().all(u8::is_ascii_whitespace) {
        return Some(Vec::new());
    }
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).ok()?;
    Some(
        rows.iter()
            .filter_map(|r| r.get("text")?.as_str().map(str::to_owned))
            .collect(),
    )
}

fn load(path: &Path) -> Vec<String> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Writes atomically (temporary file, then rename), readable by the owner
/// only: a clipboard holds whatever was copied.
fn save(path: &Path, entries: &[String]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&serde_json::to_vec(entries).unwrap_or_default())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// One line for a list row: the first non-blank line, at most `max`
/// characters, with an ellipsis when anything was left out.
pub fn one_line(s: &str, max: usize) -> String {
    let trimmed = s.trim();
    let first = trimmed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut out: String = first.chars().take(max).collect();
    if out.len() < trimmed.len() {
        out.push('…');
    }
    out
}

struct Menu {
    catcher: WindowId,
    window: Option<WindowId>,
    /// The catcher's size: the output's, in logical pixels.
    area: Rc<Cell<Size>>,
    generation: u64,
    selected: usize,
}

enum CMsg {
    Pick(String),
    Remove(String),
    Clear,
    Filter(String),
    Save(u64),
    PointerAt(Point),
    PointerWait(u64),
    Dismiss,
}

pub struct Clipboard {
    /// Newest first.
    entries: Vec<String>,
    cap: usize,
    path: Option<PathBuf>,
    saves: u64,
    filter: String,
    menu: Option<Menu>,
    menus: u64,
    restored: bool,
}

impl Clipboard {
    fn changed(&mut self, cx: &mut ItemCx) {
        self.saves += 1;
        cx.after(SAVE_AFTER, CMsg::Save(self.saves));
    }

    fn push(&mut self, text: String, cx: &mut ItemCx) {
        if self.entries.first() == Some(&text) {
            return;
        }
        self.entries.retain(|e| e != &text);
        self.entries.insert(0, text);
        self.entries.truncate(self.cap);
        self.changed(cx);
    }

    fn pick(&mut self, text: String, cx: &mut ItemCx) {
        cx.request(Request::SetClipboard { text: text.clone() });
        self.push(text, cx);
        self.close_menu(cx);
        cx.close_popup();
    }

    fn shown(&self) -> Vec<&String> {
        let f = self.filter.to_lowercase();
        self.entries
            .iter()
            .filter(|e| f.is_empty() || e.to_lowercase().contains(&f))
            .collect()
    }

    fn open_menu(&mut self, cx: &mut ItemCx) {
        if self.menu.is_some() {
            return self.close_menu(cx);
        }
        let layer = LayerOptions::new(Layer::Overlay, Anchor::ALL)
            .exclusive_zone(-1)
            .namespace("caelum-clipboard-catcher");
        let catcher = cx.open_surface(
            WindowOptions::new("caelum-clipboard-catcher")
                .layer(layer)
                .invisible(true),
        );
        self.menus += 1;
        self.filter.clear();
        self.menu = Some(Menu {
            catcher,
            window: None,
            area: Rc::new(Cell::new(Size::ZERO)),
            generation: self.menus,
            selected: 0,
        });
        cx.after(POINTER_WAIT, CMsg::PointerWait(self.menus));
    }

    fn menu_height(&self) -> f32 {
        let rows = 1.0 + self.entries.len().max(1) as f32;
        rows * ROW_H + 2.0 * MENU_PAD
    }

    /// Opens the menu with its top-left at `at` (moved to stay on the
    /// output), or centred by the compositor when `at` is `None`.
    fn show_menu(&mut self, at: Option<Point>, cx: &mut ItemCx) {
        let h = self.menu_height();
        let Some(m) = self.menu.as_mut() else { return };
        if m.window.is_some() {
            return;
        }
        let area = m.area.get();
        let layer = match at {
            Some(p) if area.w > 0.0 => {
                let x = p.x.min(area.w - MENU_W - 4.0).max(0.0);
                let y = if p.y + h > area.h {
                    (p.y - h).max(0.0)
                } else {
                    p.y
                };
                LayerOptions::new(Layer::Overlay, Anchor::TOP | Anchor::LEFT)
                    .exclusive_zone(-1)
                    .margin([y.round() as i32, 0, 0, x.round() as i32])
            }
            _ => LayerOptions::new(Layer::Overlay, Anchor::NONE),
        }
        .keyboard(KeyboardMode::Exclusive)
        .namespace("caelum-clipboard-menu");
        m.window = Some(
            cx.open_surface(
                WindowOptions::new("caelum-clipboard-menu")
                    .size(MENU_W, h)
                    .layer(layer)
                    .transparent(true),
            ),
        );
    }

    fn close_menu(&mut self, cx: &mut ItemCx) {
        if let Some(m) = self.menu.take() {
            self.filter.clear();
            cx.close_surface(m.catcher);
            if let Some(w) = m.window {
                cx.close_surface(w);
            }
        }
    }

    fn row(
        &self,
        entry: &str,
        current: bool,
        selected: bool,
        removable: bool,
        v: &ItemView,
    ) -> Element<Msg> {
        let t = v.palette;
        let fg = crate::theme::color(t.text);
        let label = text(one_line(entry, 120)).no_wrap().color(fg);
        let label = if current { label.semibold() } else { label };
        let mut line: Vec<Element<Msg>> = vec![gap(8.0), Element::new(label).fill_width()];
        if removable {
            line.push(
                button(
                    icon(IconKind::Trash)
                        .size(14.0)
                        .color(crate::theme::color(t.text_inactive)),
                )
                .ghost()
                .padding(4.0)
                .on_press(v.msg(CMsg::Remove(entry.to_owned())))
                .into(),
            );
        }
        line.push(gap(4.0));
        let addr = v.addr();
        let pick = entry.to_owned();
        PressCell::new(Element::new(row(line).gap(6.0).align(Align::Center)).fill_width())
            .on_press(move |_| addr.msg(CMsg::Pick(pick.clone())))
            .highlight(fg, 4.0)
            .active(selected)
            .el()
            .fill_width()
            .height(Length::Px(ROW_H))
    }
}

impl TrayItem for Clipboard {
    fn title(&self) -> String {
        "Clipboard".to_owned()
    }

    fn icon(&self) -> Icon {
        Icon::name("klipper-symbolic")
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    fn status(&self) -> Status {
        if self.entries.is_empty() {
            Status::Passive
        } else {
            Status::Active
        }
    }

    fn tooltip(&self) -> Option<super::Tooltip> {
        Some(super::Tooltip {
            title: self.title(),
            text: self
                .entries
                .first()
                .map_or_else(|| "Clipboard is empty".to_owned(), |e| one_line(e, 80)),
        })
    }

    fn compositor(&mut self, event: &Event, cx: &mut ItemCx) {
        match event {
            // Klipper's KeepClipboardContents: the last entry is back on
            // the clipboard when the session starts.
            Event::Snapshot { .. } if !self.restored => {
                self.restored = true;
                if let Some(top) = self.entries.first() {
                    cx.request(Request::SetClipboard { text: top.clone() });
                }
            }
            Event::Clipboard { text } => {
                if text.is_empty() {
                    // PreventEmptyClipboard.
                    if let Some(top) = self.entries.first() {
                        cx.request(Request::SetClipboard { text: top.clone() });
                    }
                } else if !text.trim().is_empty() {
                    self.push(text.clone(), cx);
                }
            }
            _ => {}
        }
    }

    fn action(&mut self, action: &Action, cx: &mut ItemCx) -> bool {
        if matches!(action, Action::ClipboardMenu) {
            self.open_menu(cx);
            return true;
        }
        false
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        let Some(m) = msg.downcast_ref::<CMsg>() else {
            return;
        };
        match m {
            CMsg::Pick(text) => self.pick(text.clone(), cx),
            CMsg::Remove(text) => {
                self.entries.retain(|e| e != text);
                self.changed(cx);
            }
            CMsg::Clear => {
                self.entries.clear();
                self.changed(cx);
            }
            CMsg::Filter(f) => self.filter = f.clone(),
            CMsg::Save(n) if *n == self.saves => {
                if let Some(path) = self.path.clone() {
                    let entries = self.entries.clone();
                    cx.spawn(move || {
                        if let Err(e) = save(&path, &entries) {
                            eprintln!("caelum-shell: clipboard history: {e}");
                        }
                    });
                }
            }
            CMsg::Save(_) => {}
            CMsg::PointerAt(p) => self.show_menu(Some(*p), cx),
            CMsg::PointerWait(n) => {
                if self.menu.as_ref().is_some_and(|m| m.generation == *n) {
                    self.show_menu(None, cx);
                }
            }
            CMsg::Dismiss => self.close_menu(cx),
        }
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        let t = v.palette;
        let muted = crate::theme::color(t.text_inactive);
        let addr = v.addr();
        let search = text_input(self.filter.clone())
            .placeholder("Search…")
            .on_input(move |s| addr.msg(CMsg::Filter(s)));
        let header = row![
            Element::new(search).fill_width(),
            button(icon(IconKind::Trash).size(16.0))
                .ghost()
                .padding(6.0)
                .on_press_maybe((!self.entries.is_empty()).then(|| v.msg(CMsg::Clear)))
        ]
        .gap(6.0)
        .align(Align::Center);
        let shown = self.shown();
        let body: Element<Msg> = if shown.is_empty() {
            let note = if self.entries.is_empty() {
                "Clipboard is empty"
            } else {
                "No matches"
            };
            Element::new(text(note).color(muted)).center().fill()
        } else {
            let rows: Vec<Element<Msg>> = shown
                .iter()
                .map(|e| self.row(e, Some(*e) == self.entries.first(), false, true, v))
                .collect();
            Element::new(scroll(Element::new(column(rows).gap(2.0)).fill_width())).fill()
        };
        Some(column(vec![header.into(), body]).gap(8.0).into())
    }

    fn surface(&self, id: WindowId, v: &ItemView) -> Option<Element<Msg>> {
        let m = self.menu.as_ref()?;
        if id == m.catcher {
            let addr = v.addr();
            return Some(Element::new(Catch {
                area: m.area.clone(),
                on_pointer: Box::new(move |p| addr.msg(CMsg::PointerAt(p))),
                on_press: Box::new(move || addr.msg(CMsg::Dismiss)),
            }));
        }
        if Some(id) != m.window {
            return None;
        }
        let t = v.palette;
        let muted = crate::theme::color(t.text_inactive);
        let line = |s: &str, c| {
            Element::new(text(s.to_owned()).no_wrap().color(c))
                .padding((8.0, 6.0))
                .height(Length::Px(ROW_H))
        };
        let shown = self.shown();
        // What is typed; the window has the keyboard, not a field.
        let mut rows = vec![if self.filter.is_empty() {
            line("Search…", muted)
        } else {
            line(&self.filter, crate::theme::color(t.text))
        }];
        if shown.is_empty() {
            rows.push(line(
                if self.entries.is_empty() {
                    "Clipboard is empty"
                } else {
                    "No matches"
                },
                muted,
            ));
        }
        rows.extend(shown.iter().enumerate().map(|(i, e)| {
            let current = Some(*e) == self.entries.first();
            self.row(e, current, i == m.selected, false, v)
        }));
        Some(
            Element::new(
                container(column(rows))
                    .padding(MENU_PAD)
                    .background(crate::theme::color(t.window))
                    .border(1.0, crate::theme::color(t.text).with_alpha(0.15))
                    .radius(t.corner_radius)
                    .clip(true),
            )
            .fill(),
        )
    }

    fn surface_key(&mut self, id: WindowId, key: &KeyEvent, cx: &mut ItemCx) {
        let n = self.shown().len();
        let chosen = |s: &Self, i: usize| s.shown().get(i).map(|e| (*e).clone());
        let Some(m) = self.menu.as_mut().filter(|m| m.window == Some(id)) else {
            return;
        };
        let selected = m.selected;
        match key.key {
            Key::Escape if self.filter.is_empty() => self.close_menu(cx),
            Key::Escape => {
                m.selected = 0;
                self.filter.clear();
            }
            Key::Down if n > 0 => m.selected = (selected + 1) % n,
            Key::Up if n > 0 => m.selected = (selected + n - 1) % n,
            Key::Enter => {
                if let Some(e) = chosen(self, selected) {
                    self.pick(e, cx);
                }
            }
            Key::Delete if n > 0 => {
                m.selected = selected.min(n.saturating_sub(2));
                if let Some(e) = chosen(self, selected) {
                    self.entries.retain(|x| *x != e);
                    self.changed(cx);
                }
            }
            Key::Backspace => {
                m.selected = 0;
                self.filter.pop();
            }
            _ if !(key.mods.ctrl || key.mods.alt || key.mods.logo) => {
                let typed = key.text.as_deref().unwrap_or("");
                if !typed.is_empty() && !typed.chars().any(char::is_control) {
                    m.selected = 0;
                    self.filter.push_str(typed);
                }
            }
            _ => {}
        }
    }

    fn surface_closed(&mut self, id: WindowId, cx: &mut ItemCx) {
        if self
            .menu
            .as_ref()
            .is_some_and(|m| m.catcher == id || m.window == Some(id))
        {
            self.close_menu(cx);
        }
    }
}

/// The invisible full-output surface behind the menu: the first pointer
/// position it sees (the enter event when it maps) places the menu, and a
/// press anywhere on it dismisses the menu.
struct Catch {
    area: Rc<Cell<Size>>,
    on_pointer: Box<dyn Fn(Point) -> Msg>,
    on_press: Box<dyn Fn() -> Msg>,
}

#[derive(Default)]
struct Placed(bool);

impl Widget<Msg> for Catch {
    fn layout(&mut self, _cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = bc.constrain(bc.max);
        self.area.set(s);
        s
    }

    fn event(&mut self, cx: &mut EventCx<Msg>, ev: &UiEvent, _size: Size) -> bool {
        let UiEvent::Pointer(p) = ev else {
            return false;
        };
        match p.kind {
            PointerKind::Move if !cx.state::<Placed>().0 => {
                cx.state::<Placed>().0 = true;
                cx.emit((self.on_pointer)(p.pos));
                true
            }
            PointerKind::Down(_) => {
                cx.emit((self.on_press)());
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_show_one_line() {
        assert_eq!(one_line("  hello  ", 10), "hello");
        assert_eq!(one_line("\n\nfirst\nsecond", 10), "first…");
        assert_eq!(one_line("abcdefghijkl", 5), "abcde…");
    }

    #[test]
    fn history_round_trips_privately() {
        let dir = PathBuf::from(std::env::var("HOME").unwrap())
            .join(".cache/caelum-tray-test")
            .join(format!("clip-{}", std::process::id()));
        let path = dir.join("clipboard.json");
        let entries = vec!["one".to_owned(), "two\nlines".to_owned()];
        save(&path, &entries).unwrap();
        assert_eq!(load(&path), entries);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    /// Klipper's schema (`history3.sqlite`): three entries and an empty
    /// one. They join the end of Caelum's history, newest first, without
    /// repeats and within the cap, once.
    #[test]
    fn klippers_history_comes_across_once() {
        let dir = PathBuf::from(std::env::var("HOME").unwrap())
            .join(".cache/caelum-tray-test")
            .join(format!("klipper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("history3.sqlite");
        let to = dir.join("clipboard.json");
        let made = std::process::Command::new("sqlite3")
            .arg(&db)
            .arg(
                "CREATE TABLE main (uuid char(40) PRIMARY KEY, added_time REAL NOT NULL, \
                 last_used_time REAL, mimetypes TEXT NOT NULL, text NTEXT, starred BOOLEAN);\
                 INSERT INTO main VALUES ('a', 1, 10, 'text/plain', 'old', 0);\
                 INSERT INTO main VALUES ('b', 2, 30, 'text/plain', 'newest\nline ''two''', 0);\
                 INSERT INTO main VALUES ('c', 3, 20, 'text/plain', 'copied again', 0);\
                 INSERT INTO main VALUES ('d', 4, 40, 'image/png', '', 0);",
            )
            .status()
            .unwrap();
        assert!(made.success());
        let mut entries = vec!["under Caelum".to_owned(), "copied again".to_owned()];
        take_klipper(&mut entries, 4, &db, &to);
        assert_eq!(
            entries,
            ["under Caelum", "copied again", "newest\nline 'two'", "old"]
        );
        assert_eq!(load(&to), entries, "saved");
        let mark = dir.join("clipboard.klipper");
        assert!(mark.exists());
        let mut again = vec!["later".to_owned()];
        take_klipper(&mut again, 4, &db, &to);
        assert_eq!(again, ["later"], "only once");
        assert_eq!(read_klipper(&dir.join("none.sqlite"), 2), Some(Vec::new()));
        for f in [&db, &to, &mark] {
            std::fs::remove_file(f).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
    }
}

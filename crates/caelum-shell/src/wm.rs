//! Compositor UI that the shell draws: the window operations menu and the
//! logout prompt.
//!
//! The compositor keeps the decisions (keys, focus order, which window);
//! the shell draws what it is told and reports clicks. The Alt+Tab switcher
//! is the compositor's own (it draws live window thumbnails,
//! `caelum-comp/src/wm/switcher.rs`); the shell ignores its events.
//!
//! - Window menu: `Event::WindowMenu { id, x, y }` opens it at `x, y`,
//!   with KWin's submenus (Desktops, Show in Activities, Move to Screen,
//!   More Actions) opening beside their row when the pointer reaches it or
//!   it is pressed. A choice sends `WindowAction { id, action, menu: true }`.
//!   Escape, a click outside or the window going away closes it; Escape or
//!   Left in a submenu closes that.
//! - Key recorder for a window's own shortcut (KWin's `ShortcutDialog`):
//!   `Event::WindowShortcutDialog { id, x, y, keys }` opens it at `x, y`
//!   showing `keys`. A key with its modifiers replaces what it shows; the
//!   clear button empties it. OK or Enter sends `SetWindowShortcut`, with
//!   none for an empty field or a key without a modifier (Space included),
//!   as KWin's `accept` means; Escape, Cancel, a click outside or the
//!   window going away close it and send nothing.
//! - Logout prompt: `Action::LogoutPrompt` (Ctrl+Alt+Delete) dims every
//!   output and offers lock, sleep, hibernate (when the kernel can),
//!   restart, shut down and log out, with no countdown. `LogoutConfirm`,
//!   `RebootConfirm` and `PowerOffConfirm` (the launcher's Log Out,
//!   Restart and Shut Down) offer that one choice and Cancel and count
//!   down 30 seconds to it, as Plasma does ([`crate::leave`]). Any key
//!   stops the count; Escape, Cancel, the backdrop or a lock cancels.
//!   Log Out, Restart and Shut Down then end the session as Plasma does,
//!   closing the apps first ([`crate::ending`]).
//!
//! Cost: nothing while closed.

use crate::desktop::Desktop;
use crate::ending::{DEADLINE, Ending, LOGOUT_SOUND_MAX, NOTICE_AFTER, SessionFiles};
use crate::ipc::Outbox;
use crate::leave::{Countdown, KeyWatch, Prompt, TIMEOUT};
use crate::popup::catcher_options;
use crate::theme::{color, pt_to_px};
use crate::widget::Msg;
use caelum_config::keys::to_kde;
use caelum_config::{Action, Theme as Palette};
use caelum_ipc::{Request, WindowInfo};
use std::time::Instant;
use wisp::event::{Event, Key, MouseButton, PointerKind};
use wisp::prelude::*;
use wisp::ui::widgets::Align;
use wisp::ui::{Constraints, EventCx, LayoutCx, Widget as WispWidget};
use wisp::{Ctx, WindowId};

#[derive(Clone, Debug, PartialEq)]
pub enum WmMsg {
    MenuChoose(Action),
    /// The pointer reached, or a press landed on, this top-level row;
    /// `None` closes the submenu.
    MenuHover(Option<usize>),
    /// Put the menu's window on these activities (empty: all).
    MenuActivities(Vec<String>),
    MenuClose,
    Logout(Choice),
    LogoutCancel,
    /// The countdown's timer, tagged with the prompt that armed it.
    LogoutTick(u64),
    /// A key press in the logout prompt.
    LogoutKey(KeyEvent),
    /// The end of the session (tagged with its generation): time for the
    /// notice of the apps still open.
    EndingNotice(u64),
    /// Two minutes: the session ends whatever is still open.
    EndingDeadline(u64),
    /// The notice is up, with this id.
    EndingShown(u64, u32),
    /// The notice's answer: `true` for "Log Out Anyway", `false` for
    /// "Cancel Logout" or the notice closed.
    EndingAnswer(u64, bool),
    /// The logout sound has played: time to leave.
    Leave,
    /// A key press in the shortcut recorder.
    ShortcutKey(KeyEvent),
    /// The recorder's clear button.
    ShortcutClear,
    /// The recorder's OK (`true`) or Cancel (`false`).
    ShortcutDone(bool),
}

/// A logout prompt choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Lock,
    Sleep,
    Hibernate,
    Restart,
    ShutDown,
    LogOut,
}

impl Choice {
    fn request(self) -> Request {
        let run = |action| Request::RunAction { action };
        match self {
            Choice::Lock => run(Action::Lock),
            Choice::Sleep => run(Action::Suspend),
            Choice::Hibernate => run(Action::Hibernate),
            Choice::Restart => run(Action::Reboot),
            Choice::ShutDown => run(Action::PowerOff),
            Choice::LogOut => Request::Quit,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Choice::Lock => "Lock",
            Choice::Sleep => "Sleep",
            Choice::Hibernate => "Hibernate",
            Choice::Restart => "Restart",
            Choice::ShutDown => "Shut Down",
            Choice::LogOut => "Log Out",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Choice::Lock => "system-lock-screen",
            Choice::Sleep => "system-suspend",
            Choice::Hibernate => "system-suspend-hibernate",
            Choice::Restart => "system-reboot",
            Choice::ShutDown => "system-shutdown",
            Choice::LogOut => "system-log-out",
        }
    }
}

struct Menu {
    window: WindowId,
    catcher: WindowId,
    id: u64,
    facts: MenuFacts,
    /// Its output, its top-left there and that output's size.
    output: Option<String>,
    at: (i32, i32),
    area: (i32, i32),
    font_px: f32,
    /// The top-level row the pointer was last on.
    hover: Option<usize>,
    /// The open submenu and its surface.
    sub: Option<(Sub, WindowId)>,
}

/// What the menu shows beyond the window's info.
#[derive(Default)]
pub struct MenuFacts {
    /// The window cannot be resized: Resize and Maximize are disabled
    /// (KWin's `isResizable`, `isMaximizable`).
    fixed_size: bool,
    /// A rule decides the decoration: No Titlebar and Frame is disabled
    /// (KWin's `userCanSetNoBorder`).
    no_border_fixed: bool,
    /// A rule forces the window's shortcut: Set Window Shortcut… is
    /// disabled (KWin's `checkShortcut`).
    shortcut_fixed: bool,
    /// Each action's first shortcut key, shown beside its entry (KWin's
    /// `setShortcut`).
    keys: Vec<(Action, String)>,
}

impl MenuFacts {
    pub fn new(
        fixed_size: bool,
        no_border_fixed: bool,
        shortcut_fixed: bool,
        shortcuts: &[caelum_config::Shortcut],
    ) -> MenuFacts {
        let mut keys: Vec<(Action, String)> = Vec::new();
        for s in shortcuts {
            if let Some(k) = s.keys.first().filter(|k| !k.is_empty())
                && !keys.iter().any(|(a, _)| *a == s.action)
            {
                keys.push((s.action.clone(), caelum_config::keys::to_kde(k)));
            }
        }
        MenuFacts {
            fixed_size,
            no_border_fixed,
            shortcut_fixed,
            keys,
        }
    }

    fn key(&self, action: &Action) -> Option<String> {
        self.keys
            .iter()
            .find(|(a, _)| a == action)
            .map(|(_, k)| k.clone())
    }
}

struct Logout {
    windows: Vec<WindowId>,
    hibernate: bool,
    prompt: Prompt,
    /// Running until a key press; `None` once stopped, and always with
    /// every choice.
    countdown: Option<Countdown>,
    /// Tags the countdown's timers, so one from an earlier prompt or from
    /// before a stop finds nothing to do.
    generation: u64,
    /// The keyboard selection, an index into [`Logout::buttons`].
    selected: usize,
    /// A key was pressed, so the selection is drawn (Qt's visual focus).
    keyed: bool,
}

/// Every choice, in the prompt's order.
const ALL_CHOICES: [Choice; 6] = [
    Choice::Lock,
    Choice::Sleep,
    Choice::Hibernate,
    Choice::Restart,
    Choice::ShutDown,
    Choice::LogOut,
];

impl Logout {
    /// The buttons in keyboard order; `None` is Cancel.
    fn buttons(&self) -> Vec<Option<Choice>> {
        let choices: Vec<Choice> = match self.prompt {
            Prompt::Only(c) => vec![c],
            Prompt::All => ALL_CHOICES
                .into_iter()
                .filter(|c| self.hibernate || *c != Choice::Hibernate)
                .collect(),
        };
        choices.into_iter().map(Some).chain([None]).collect()
    }
}

/// The key recorder for a window's own shortcut.
struct KeyDialog {
    window: WindowId,
    catcher: WindowId,
    id: u64,
    /// The key it holds, in Caelum's syntax and as shown (KDE's spelling).
    keys: Option<(String, String)>,
}

/// A key press as the recorder takes it, in Caelum's syntax and as shown
/// (KDE's spelling), the modifiers in Qt's order; `None` for a modifier
/// alone, as Qt's `QKeySequenceEdit` waits for the key. Keys without a
/// plain name go by keysym number, which the compositor names.
fn recorded(k: &KeyEvent) -> Option<(String, String)> {
    let named = |n: &str| (n.to_owned(), None);
    let (name, glyph) = match k.key {
        Key::Shift | Key::Control | Key::Alt | Key::Logo | Key::CapsLock => return None,
        Key::Char(c) if c.is_ascii_alphanumeric() => (c.to_string(), None),
        // Latin-1 keysyms are their code points, the rest Unicode's + 0x1000000.
        Key::Char(c) => {
            let sym = if (c as u32) < 0x100 {
                c as u32
            } else {
                0x0100_0000 + c as u32
            };
            (format!("0x{sym:x}"), Some(c.to_uppercase().to_string()))
        }
        Key::Unknown(sym) => (format!("0x{sym:x}"), None),
        Key::F(n) => (format!("F{n}"), None),
        Key::Enter => named("Return"),
        Key::Tab => named("Tab"),
        Key::Backspace => named("BackSpace"),
        Key::Delete => named("Delete"),
        Key::Escape => named("Escape"),
        Key::Space => named("space"),
        Key::Left => named("Left"),
        Key::Right => named("Right"),
        Key::Up => named("Up"),
        Key::Down => named("Down"),
        Key::Home => named("Home"),
        Key::End => named("End"),
        Key::PageUp => named("Prior"),
        Key::PageDown => named("Next"),
        Key::Insert => named("Insert"),
        Key::Menu => named("Menu"),
    };
    let m = &k.mods;
    let mods: Vec<&str> = [
        (m.logo, "Super"),
        (m.ctrl, "Ctrl"),
        (m.alt, "Alt"),
        (m.shift, "Shift"),
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect();
    let mut parts = mods.clone();
    parts.push(&name);
    let keys = parts.join("+");
    let shown = match glyph {
        Some(g) => {
            let mut kde: Vec<&str> = mods
                .iter()
                .map(|&m| if m == "Super" { "Meta" } else { m })
                .collect();
            kde.push(&g);
            kde.join("+")
        }
        None => to_kde(&keys),
    };
    Some((keys, shown))
}

/// The open compositor UI surfaces.
#[derive(Default)]
pub struct WmUi {
    menu: Option<Menu>,
    key_dialog: Option<KeyDialog>,
    logout: Option<Logout>,
    /// The last logout prompt's generation.
    logout_gen: u64,
    ending: Option<Ending>,
    ending_gen: u64,
    /// Leaving, once the logout sound has played.
    leaving: Option<Choice>,
    /// Where the session is saved for the next login; `None` saves nothing
    /// (the shell's tests, unless they give a scratch place).
    files: Option<SessionFiles>,
}

const MENU_W: f32 = 280.0;
const MENU_PAD: f32 = 6.0;
/// How far a submenu overlaps its menu, as Breeze's do.
const SUB_OVERLAP: i32 = 4;
const SEPARATOR_H: f32 = 9.0;
const KEYS_W: f32 = 300.0;
const KEYS_PAD: f32 = 12.0;
const KEYS_ROW: f32 = 32.0;
const KEYS_H: f32 = 2.0 * KEYS_PAD + 2.0 * KEYS_ROW + 10.0;

fn menu_row_height(font_px: f32) -> f32 {
    (font_px * 1.4).round() + 10.0
}

/// A submenu of the window menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sub {
    Desktops,
    Activities,
    Screens,
    More,
}

enum Item {
    Entry {
        label: String,
        on: WmMsg,
        checked: Option<bool>,
        /// A theme icon, shown when the entry is not checked.
        icon: Option<String>,
        /// Greyed out and inert when false.
        enabled: bool,
        /// The shortcut, shown at the right.
        keys: Option<String>,
    },
    /// Opens a submenu beside it.
    Sub {
        label: &'static str,
        icon: &'static str,
        sub: Sub,
    },
    Separator,
}

/// What toggling `id` in KWin's "Show in Activities" does to a window on
/// `on` (empty: all) with `all` the activities
/// (`Activities::toggleWindowOnActivity`, `Window::setOnActivity`): from
/// all, only `id`; else `id` joins or leaves, and none left or every one
/// listed means all (`Window::setOnActivities`).
fn toggle_activity(on: &[String], id: &str, all: &[String]) -> Vec<String> {
    if on.is_empty() {
        return vec![id.to_owned()];
    }
    let mut next: Vec<String> = on.iter().filter(|a| *a != id).cloned().collect();
    if next.len() == on.len() {
        next.push(id.to_owned());
    }
    if next.len() > 1 && all.iter().all(|a| next.contains(a)) {
        next.clear();
    }
    next
}

/// The window operations menu for `w`, as KWin's `UserActionsMenu` shows
/// it: Desktops, Show in Activities, Maximize, Move to Screen, Minimize,
/// Keep Above Others, More Actions and Close, each submenu only when it
/// has a choice.
fn menu_items(w: &WindowInfo, d: &Desktop, f: &MenuFacts) -> Vec<Item> {
    let sub = |label, icon, sub| Item::Sub { label, icon, sub };
    let mut items = Vec::new();
    if d.desktops.len() > 1 {
        items.push(sub("Desktops", "virtual-desktops", Sub::Desktops));
    }
    if d.activities.len() > 1 {
        items.push(sub("Show in Activities", "activities", Sub::Activities));
    }
    items.push(enabled_if(
        !f.fixed_size,
        entry(
            f,
            "Maximize",
            Action::ToggleMaximize,
            Some(w.maximized),
            "window-maximize",
        ),
    ));
    if screens(d).len() > 1 {
        items.push(sub("Move to Screen", "computer", Sub::Screens));
    }
    items.extend([
        entry(f, "Minimize", Action::Minimize, None, "window-minimize"),
        entry(
            f,
            "Keep Above Others",
            Action::ToggleKeepAbove,
            Some(w.keep_above),
            "window-keep-above",
        ),
        sub("More Actions", "overflow-menu", Sub::More),
        Item::Separator,
        entry(f, "Close", Action::CloseWindow, None, "window-close"),
    ]);
    items
}

/// An entry that runs `action` on the window, with its shortcut's key.
fn entry(f: &MenuFacts, label: &str, action: Action, checked: Option<bool>, icon: &str) -> Item {
    Item::Entry {
        label: label.into(),
        keys: f.key(&action),
        on: WmMsg::MenuChoose(action),
        checked,
        icon: (!icon.is_empty()).then(|| icon.to_owned()),
        enabled: true,
    }
}

fn enabled_if(on: bool, mut item: Item) -> Item {
    if let Item::Entry { enabled, .. } = &mut item {
        *enabled = on;
    }
    item
}

/// The outputs KWin's "Move to Screen" lists, in its output order.
fn screens(d: &Desktop) -> Vec<&caelum_ipc::OutputInfo> {
    let mut screens: Vec<_> = d
        .outputs
        .iter()
        .filter(|o| o.enabled && o.priority > 0)
        .collect();
    screens.sort_by_key(|o| o.priority);
    screens
}

/// What submenu `sub` holds for `w` (KWin's `desktopPopupAboutToShow`,
/// `activityPopupAboutToShow`, `screenPopupAboutToShow` and its "More
/// Actions" menu).
fn sub_items(sub: Sub, w: &WindowInfo, d: &Desktop, f: &MenuFacts) -> Vec<Item> {
    match sub {
        Sub::More => vec![
            entry(f, "Move", Action::InteractiveMove, None, "transform-move"),
            enabled_if(
                !f.fixed_size,
                entry(
                    f,
                    "Resize",
                    Action::InteractiveResize,
                    None,
                    "transform-scale",
                ),
            ),
            entry(
                f,
                "Keep Below Others",
                Action::ToggleKeepBelow,
                Some(w.keep_below),
                "window-keep-below",
            ),
            entry(
                f,
                "Fullscreen",
                Action::ToggleFullscreen,
                Some(w.fullscreen),
                "view-fullscreen",
            ),
            enabled_if(
                !f.no_border_fixed,
                entry(
                    f,
                    "No Titlebar and Frame",
                    Action::ToggleNoBorder,
                    Some(w.no_border),
                    "edit-none-border",
                ),
            ),
            entry(
                f,
                "Hide from Screenshots and Screen Recordings",
                Action::ToggleExcludeFromCapture,
                Some(w.exclude_from_capture),
                "view-private",
            ),
            Item::Separator,
            enabled_if(
                !f.shortcut_fixed,
                entry(
                    f,
                    "Set Window Shortcut…",
                    Action::SetupWindowShortcut,
                    None,
                    "configure-shortcuts",
                ),
            ),
            entry(
                f,
                "Configure Special Window Settings…",
                Action::WindowRules { whole_app: false },
                None,
                "preferences-system-windows-actions",
            ),
            entry(
                f,
                "Configure Special Application Settings…",
                Action::WindowRules { whole_app: true },
                None,
                "preferences-system-windows-actions",
            ),
        ],
        // The window is on one desktop or all of them in Caelum, so KWin's
        // per-desktop toggles and new-desktop entries are left out.
        Sub::Desktops => {
            let mut items = vec![
                entry(
                    f,
                    "All Desktops",
                    Action::ToggleOnAllDesktops,
                    Some(w.desktop.is_none()),
                    "",
                ),
                Item::Separator,
            ];
            for desk in &d.desktops {
                items.push(entry(
                    f,
                    &format!("Move to {}", desk.name),
                    Action::WindowToDesktop { index: desk.index },
                    Some(w.desktop == Some(desk.index)),
                    "",
                ));
            }
            items
        }
        // "Screen N (name)", checked on the window's output.
        Sub::Screens => screens(d)
            .into_iter()
            .map(|o| {
                entry(
                    f,
                    &format!("Screen {} ({})", o.priority, o.name),
                    Action::WindowToScreen {
                        index: o.priority - 1,
                    },
                    Some(w.output.as_deref() == Some(o.name.as_str())),
                    "",
                )
            })
            .collect(),
        Sub::Activities => {
            let all: Vec<String> = d.activities.iter().map(|a| a.id.clone()).collect();
            let on_all = w.activities.is_empty();
            let to_all = if on_all {
                vec![d.current_activity.clone()]
            } else {
                Vec::new()
            };
            let activity = |label: String, ids: Vec<String>, checked, icon: &str| Item::Entry {
                label,
                on: WmMsg::MenuActivities(ids),
                checked,
                icon: (!icon.is_empty()).then(|| icon.to_owned()),
                enabled: true,
                keys: None,
            };
            let mut items = vec![
                activity("All Activities".into(), to_all, Some(on_all), ""),
                Item::Separator,
            ];
            for a in &d.activities {
                items.push(activity(
                    a.name.clone(),
                    toggle_activity(&w.activities, &a.id, &all),
                    Some(!on_all && w.activities.contains(&a.id)),
                    &a.icon,
                ));
            }
            items.push(Item::Separator);
            for a in &d.activities {
                // Not where the window already is only.
                if w.activities != [a.id.clone()] {
                    items.push(activity(
                        format!("Move to {}", a.name),
                        vec![a.id.clone()],
                        None,
                        &a.icon,
                    ));
                }
            }
            items
        }
    }
}

fn item_height(item: &Item, font_px: f32) -> f32 {
    match item {
        Item::Separator => SEPARATOR_H,
        _ => menu_row_height(font_px),
    }
}

fn menu_height(items: &[Item], font_px: f32) -> f32 {
    items.iter().map(|i| item_height(i, font_px)).sum::<f32>() + 2.0 * MENU_PAD
}

/// Where a `size` surface with its top-left at global `x, y` goes: the
/// output holding that point (named if the shell knows it), the top-left
/// margin there that keeps it inside, as KWin keeps its menu and its
/// shortcut dialog on screen, and that output's size.
fn place(
    d: &Desktop,
    known: &[String],
    (x, y): (i32, i32),
    (w, h): (f32, f32),
) -> (Option<String>, (i32, i32), (i32, i32)) {
    let inside = |r: &caelum_ipc::Rect| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
    let out = d
        .outputs
        .iter()
        .filter(|o| o.enabled)
        .find(|o| inside(&o.logical));
    let (name, r) = out.map_or(
        (
            None,
            caelum_ipc::Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
        ),
        |o| (Some(o.name.clone()), o.logical),
    );
    let name = name.filter(|n| known.contains(n));
    let left = (x - r.x).min(r.w - w as i32).max(0);
    let top = (y - r.y).min(r.h - h as i32).max(0);
    (name, (left, top), (r.w, r.h))
}

/// A window menu or submenu surface, `h` tall, its top-left at `at` on
/// `output`. The newest one has the keyboard.
fn menu_options(output: &Option<String>, (left, top): (i32, i32), h: f32) -> WindowOptions {
    let layer = LayerOptions::new(Layer::Overlay, Anchor::TOP | Anchor::LEFT)
        .margin([top, 0, 0, left])
        .keyboard(KeyboardMode::Exclusive)
        .namespace("caelum-window-menu");
    let mut o = WindowOptions::new("caelum-window-menu")
        .size(MENU_W, h)
        .layer(layer)
        .transparent(true);
    o.output = output.clone();
    o
}

fn can_hibernate() -> bool {
    std::fs::read_to_string("/sys/power/state")
        .is_ok_and(|s| s.split_whitespace().any(|w| w == "disk"))
}

impl WmUi {
    /// Opens the window menu for `id` with its top-left at global `x, y`,
    /// kept on the output that holds that point; `facts` tell what the
    /// window info does not.
    pub fn window_menu(
        &mut self,
        (id, x, y): (u64, i32, i32),
        facts: MenuFacts,
        d: &Desktop,
        palette: &Palette,
        known: &[String],
        cx: &mut Ctx<Msg>,
    ) {
        self.close_menu(cx);
        let Some(w) = d.window(id) else { return };
        let font_px = pt_to_px(palette.font_size);
        let h = menu_height(&menu_items(w, d, &facts), font_px);
        let (output, at, area) = place(d, known, (x, y), (MENU_W, h));
        let catcher = cx.open_window(catcher_options(output.as_deref()));
        let window = cx.open_window(menu_options(&output, at, h));
        self.menu = Some(Menu {
            window,
            catcher,
            id,
            facts,
            output,
            at,
            area,
            font_px,
            hover: None,
            sub: None,
        });
    }

    pub fn close_menu(&mut self, cx: &mut Ctx<Msg>) {
        if let Some(m) = self.menu.take() {
            if let Some((_, sub)) = m.sub {
                cx.close_window(sub);
            }
            cx.close_window(m.window);
            cx.close_window(m.catcher);
        }
    }

    /// The pointer reached top-level row `row`, or it was pressed: a
    /// submenu row opens its submenu beside it, to the right if it fits,
    /// else to the left, as Qt places them; any other row closes the open
    /// one. `None` closes it.
    fn menu_hover(&mut self, row: Option<usize>, d: &Desktop, cx: &mut Ctx<Msg>) {
        let Some(m) = &mut self.menu else { return };
        let Some(w) = d.window(m.id) else { return };
        let items = menu_items(w, d, &m.facts);
        if row.is_some() {
            m.hover = row;
        }
        let want = match row.and_then(|r| items.get(r)) {
            Some(Item::Sub { sub, .. }) => Some(*sub),
            _ => None,
        };
        if m.sub.map(|(s, _)| s) == want {
            return;
        }
        if let Some((_, surface)) = m.sub.take() {
            cx.close_window(surface);
        }
        let (Some(sub), Some(row)) = (want, row) else {
            return;
        };
        // Its first row level with the row that opened it.
        let y: f32 = items[..row].iter().map(|i| item_height(i, m.font_px)).sum();
        let h = menu_height(&sub_items(sub, w, d, &m.facts), m.font_px);
        let (x0, y0) = m.at;
        let right = x0 + MENU_W as i32 - SUB_OVERLAP;
        let left = if right + MENU_W as i32 <= m.area.0 {
            right
        } else {
            (x0 - MENU_W as i32 + SUB_OVERLAP).max(0)
        };
        let top = (y0 + y as i32).min(m.area.1 - h as i32).max(0);
        let surface = cx.open_window(menu_options(&m.output, (left, top), h));
        m.sub = Some((sub, surface));
    }

    /// Opens the key recorder for window `id`'s own shortcut with its
    /// top-left at global `x, y`, kept on that output, showing `keys`.
    /// One already open stays, as KWin's `setupWindowShortcut` keeps it.
    pub fn shortcut_dialog(
        &mut self,
        (id, x, y): (u64, i32, i32),
        keys: Option<String>,
        d: &Desktop,
        known: &[String],
        cx: &mut Ctx<Msg>,
    ) {
        if self.key_dialog.is_some() || d.window(id).is_none() {
            return;
        }
        let (name, (left, top), _) = place(d, known, (x, y), (KEYS_W, KEYS_H));
        let catcher = cx.open_window(catcher_options(name.as_deref()));
        let layer = LayerOptions::new(Layer::Overlay, Anchor::TOP | Anchor::LEFT)
            .margin([top, 0, 0, left])
            .keyboard(KeyboardMode::Exclusive)
            .namespace("caelum-window-shortcut");
        let mut o = WindowOptions::new("caelum-window-shortcut")
            .size(KEYS_W, KEYS_H)
            .layer(layer)
            .transparent(true);
        o.output = name;
        let window = cx.open_window(o);
        let keys = keys.map(|k| {
            let shown = to_kde(&k);
            (k, shown)
        });
        self.key_dialog = Some(KeyDialog {
            window,
            catcher,
            id,
            keys,
        });
    }

    /// Closes the key recorder; with `ok`, sends its key (KWin's
    /// `ShortcutDialog::accept`: none for a key without a modifier).
    fn close_key_dialog(&mut self, ok: bool, outbox: Option<&Outbox>, cx: &mut Ctx<Msg>) {
        let Some(k) = self.key_dialog.take() else {
            return;
        };
        cx.close_window(k.window);
        cx.close_window(k.catcher);
        if ok && let Some(outbox) = outbox {
            let keys = k
                .keys
                .map(|(keys, _)| keys)
                .filter(|keys| keys.contains('+'));
            outbox
                .borrow_mut()
                .push_back(Request::SetWindowShortcut { id: k.id, keys });
        }
    }

    /// A key in the recorder: Escape cancels, Enter accepts, a modifier
    /// alone waits, any other key replaces the one shown.
    fn shortcut_key(&mut self, key: &KeyEvent, outbox: &Outbox, cx: &mut Ctx<Msg>) {
        let Some(k) = &mut self.key_dialog else {
            return;
        };
        let m = &key.mods;
        let plain = !(m.shift || m.ctrl || m.alt || m.logo);
        match key.key {
            Key::Escape if plain => self.close_key_dialog(false, None, cx),
            Key::Enter if plain => self.close_key_dialog(true, Some(outbox), cx),
            _ => {
                if let Some(r) = recorded(key) {
                    k.keys = Some(r);
                }
            }
        }
    }

    /// The window went away: its menu goes too, and an ending session
    /// waits for one window fewer.
    pub fn window_removed(&mut self, id: u64, outbox: &Outbox, cx: &mut Ctx<Msg>) {
        if self.menu.as_ref().is_some_and(|m| m.id == id) {
            self.close_menu(cx);
        }
        if self.key_dialog.as_ref().is_some_and(|k| k.id == id) {
            self.close_key_dialog(false, None, cx);
        }
        if let Some(e) = &mut self.ending
            && let Some(i) = e.open.iter().position(|(w, _)| *w == id)
        {
            e.open.remove(i);
            if e.open.is_empty() {
                self.finish_ending(true, outbox, cx);
            } else {
                e.update_notice();
            }
        }
    }

    /// Where the session is saved at its end.
    pub fn set_session_files(&mut self, files: SessionFiles) {
        self.files = Some(files);
    }

    /// Saves the open apps now, as Plasma's `saveSession`: only with
    /// `loginMode=restoreSavedSession`.
    pub fn save_session(&self, d: &Desktop) {
        if let Some(files) = &self.files {
            crate::ending::save_windows(files, &d.windows, crate::ending::Save::OnRequest);
        }
    }

    /// Acts on a choice: Log Out, Restart and Shut Down end the session
    /// ([`WmUi::end`]); the others are asked of the compositor.
    fn choose(&mut self, choice: Choice, d: &Desktop, outbox: &Outbox, cx: &mut Ctx<Msg>) {
        if crate::ending::ends(choice) {
            self.end(choice, d, outbox, cx);
        } else {
            outbox.borrow_mut().push_back(choice.request());
        }
    }

    /// Ends the session as Plasma does ([`crate::ending`]): saves the open
    /// apps, asks each Wayland window to close, and acts once they have
    /// gone, on "Log Out Anyway", or after 2 minutes. A second request
    /// while one runs is ignored.
    pub fn end(&mut self, choice: Choice, d: &Desktop, outbox: &Outbox, cx: &mut Ctx<Msg>) {
        if self.ending.is_some() || self.leaving.is_some() {
            return;
        }
        self.ending_gen += 1;
        let generation = self.ending_gen;
        let e = Ending::start(choice, generation, &d.windows, self.files.as_ref());
        if e.open.is_empty() {
            self.leave(choice, outbox, cx);
            return;
        }
        for (id, _) in &e.open {
            outbox
                .borrow_mut()
                .push_back(Request::CloseWindow { id: *id });
        }
        cx.after(NOTICE_AFTER, Msg::Wm(WmMsg::EndingNotice(generation)));
        cx.after(DEADLINE, Msg::Wm(WmMsg::EndingDeadline(generation)));
        self.ending = Some(e);
    }

    /// Ends the waiting: `go` leaves the session, otherwise it stays.
    fn finish_ending(&mut self, go: bool, outbox: &Outbox, cx: &mut Ctx<Msg>) {
        let Some(mut e) = self.ending.take() else {
            return;
        };
        e.close_notice();
        if go {
            self.leave(e.choice, outbox, cx);
        }
    }

    /// Leaves the session as ksmserver does once the apps have gone: the
    /// logout sound first, when it is on, and the choice once
    /// it has played, or after [`LOGOUT_SOUND_MAX`].
    fn leave(&mut self, choice: Choice, outbox: &Outbox, cx: &mut Ctx<Msg>) {
        match crate::sound::logout() {
            Some(length) => {
                self.leaving = Some(choice);
                cx.after(length.min(LOGOUT_SOUND_MAX), Msg::Wm(WmMsg::Leave));
            }
            None => outbox.borrow_mut().push_back(choice.request()),
        }
    }

    /// The running end of the session, if any.
    pub fn ending(&self) -> Option<&Ending> {
        self.ending.as_ref()
    }

    /// Dims every enabled output and shows the choices; a single-choice
    /// prompt starts its countdown. A prompt already open stays as it is,
    /// as Plasma's greeter ignores a second request.
    pub fn logout(&mut self, prompt: Prompt, d: &Desktop, known: &[String], cx: &mut Ctx<Msg>) {
        if self.logout.is_some() || self.ending.is_some() || self.leaving.is_some() {
            return;
        }
        let mut names: Vec<Option<String>> = d
            .outputs
            .iter()
            .filter(|o| o.enabled && known.contains(&o.name))
            .map(|o| Some(o.name.clone()))
            .collect();
        if names.is_empty() {
            names.push(None);
        }
        let windows = names
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                // One surface takes the keyboard, for Escape.
                let keyboard = if i == 0 {
                    KeyboardMode::Exclusive
                } else {
                    KeyboardMode::None
                };
                let layer = LayerOptions::new(Layer::Overlay, Anchor::ALL)
                    .exclusive_zone(-1)
                    .keyboard(keyboard)
                    .namespace("caelum-logout");
                let mut o = WindowOptions::new("caelum-logout")
                    .layer(layer)
                    .transparent(true);
                o.output = name;
                cx.open_window(o)
            })
            .collect();
        self.logout_gen += 1;
        let generation = self.logout_gen;
        let countdown = matches!(prompt, Prompt::Only(_)).then(|| {
            let now = Instant::now();
            let c = Countdown::new(now, TIMEOUT);
            if let Some(d) = c.next_wake(now) {
                cx.after(d, Msg::Wm(WmMsg::LogoutTick(generation)));
            }
            c
        });
        let mut l = Logout {
            windows,
            hibernate: can_hibernate(),
            prompt,
            countdown,
            generation,
            selected: 0,
            keyed: false,
        };
        // Plasma focuses the action, or Shut Down among every choice.
        let first = match prompt {
            Prompt::Only(c) => c,
            Prompt::All => Choice::ShutDown,
        };
        l.selected = l
            .buttons()
            .iter()
            .position(|b| *b == Some(first))
            .unwrap_or(0);
        self.logout = Some(l);
    }

    /// The countdown's timer: wait for the next change of the shown number,
    /// or act at the deadline.
    fn logout_tick(&mut self, generation: u64, d: &Desktop, outbox: &Outbox, cx: &mut Ctx<Msg>) {
        let Some(l) = self.logout.as_ref().filter(|l| l.generation == generation) else {
            return;
        };
        let (Some(c), Prompt::Only(choice)) = (l.countdown, l.prompt) else {
            return;
        };
        match c.next_wake(Instant::now()) {
            Some(d) => cx.after(d, Msg::Wm(WmMsg::LogoutTick(generation))),
            None => {
                self.close_logout(cx);
                self.choose(choice, d, outbox, cx);
            }
        }
    }

    /// A key press stops the countdown for good (Plasma's
    /// `cancelAutoTrigger`), then: Escape cancels, Enter or Space presses
    /// the selected button, the arrows and Tab move the selection.
    fn logout_key(&mut self, key: &KeyEvent, d: &Desktop, outbox: &Outbox, cx: &mut Ctx<Msg>) {
        let Some(l) = &mut self.logout else { return };
        l.countdown = None;
        l.keyed = true;
        let buttons = l.buttons();
        let n = buttons.len();
        let back = |i: usize| (i + n - 1) % n;
        match key.key {
            Key::Escape => self.close_logout(cx),
            Key::Enter | Key::Space => {
                let choice = buttons[l.selected.min(n - 1)];
                self.close_logout(cx);
                if let Some(c) = choice {
                    self.choose(c, d, outbox, cx);
                }
            }
            Key::Left => l.selected = back(l.selected),
            Key::Tab if key.mods.shift => l.selected = back(l.selected),
            Key::Right | Key::Tab => l.selected = (l.selected + 1) % n,
            _ => {}
        }
    }

    pub fn close_logout(&mut self, cx: &mut Ctx<Msg>) {
        for w in self.logout.take().map(|l| l.windows).unwrap_or_default() {
            cx.close_window(w);
        }
    }

    /// The compositor connection dropped: nothing here can be answered.
    pub fn close_all(&mut self, cx: &mut Ctx<Msg>) {
        self.close_menu(cx);
        self.close_key_dialog(false, None, cx);
        self.close_logout(cx);
        if let Some(mut e) = self.ending.take() {
            e.close_notice();
        }
        self.leaving = None;
    }

    /// The compositor closed one of our surfaces.
    pub fn closed(&mut self, id: WindowId, cx: &mut Ctx<Msg>) {
        if let Some(m) = &mut self.menu
            && m.sub.is_some_and(|(_, s)| s == id)
        {
            m.sub = None;
        }
        if self
            .menu
            .as_ref()
            .is_some_and(|m| m.window == id || m.catcher == id)
        {
            self.close_menu(cx);
        }
        if self
            .key_dialog
            .as_ref()
            .is_some_and(|k| k.window == id || k.catcher == id)
        {
            self.close_key_dialog(false, None, cx);
        }
        if let Some(l) = &mut self.logout {
            l.windows.retain(|w| *w != id);
            if l.windows.is_empty() {
                self.logout = None;
            }
        }
    }

    pub fn update(&mut self, m: WmMsg, d: &Desktop, outbox: &Outbox, cx: &mut Ctx<Msg>) {
        let send = |r| outbox.borrow_mut().push_back(r);
        match m {
            WmMsg::MenuChoose(action) => {
                if let Some(m) = &self.menu {
                    send(Request::WindowAction {
                        id: m.id,
                        action,
                        menu: true,
                    });
                }
                self.close_menu(cx);
            }
            WmMsg::MenuActivities(activities) => {
                if let Some(m) = &self.menu {
                    send(Request::SetWindowActivities {
                        id: m.id,
                        activities,
                    });
                }
                self.close_menu(cx);
            }
            WmMsg::MenuClose => self.close_menu(cx),
            WmMsg::MenuHover(row) => self.menu_hover(row, d, cx),
            WmMsg::ShortcutKey(key) => self.shortcut_key(&key, outbox, cx),
            WmMsg::ShortcutClear => {
                if let Some(k) = &mut self.key_dialog {
                    k.keys = None;
                }
            }
            WmMsg::ShortcutDone(ok) => self.close_key_dialog(ok, Some(outbox), cx),
            WmMsg::Logout(choice) => {
                self.close_logout(cx);
                self.choose(choice, d, outbox, cx);
            }
            WmMsg::LogoutCancel => self.close_logout(cx),
            WmMsg::LogoutTick(generation) => self.logout_tick(generation, d, outbox, cx),
            WmMsg::LogoutKey(key) => self.logout_key(&key, d, outbox, cx),
            WmMsg::EndingNotice(g) => {
                if let Some(e) = self.ending.as_mut().filter(|e| e.generation == g) {
                    e.show_notice(cx);
                }
            }
            WmMsg::EndingDeadline(g) => {
                if self.ending.as_ref().is_some_and(|e| e.generation == g) {
                    self.finish_ending(true, outbox, cx);
                }
            }
            WmMsg::EndingShown(g, id) => match self.ending.as_mut() {
                Some(e) if e.generation == g => {
                    e.notice = Some(id);
                    // Windows may have closed while it was on its way.
                    e.update_notice();
                }
                // Over before the notice arrived: take it away again.
                _ => crate::ending::close_notice_by_id(id),
            },
            WmMsg::EndingAnswer(g, anyway) => {
                if let Some(e) = self.ending.as_mut().filter(|e| e.generation == g) {
                    // The server closes a notice once a button is pressed.
                    e.notice = None;
                    self.finish_ending(anyway, outbox, cx);
                }
            }
            WmMsg::Leave => {
                if let Some(choice) = self.leaving.take() {
                    outbox.borrow_mut().push_back(choice.request());
                }
            }
        }
    }

    pub fn on_key(&self, window: WindowId, key: &KeyEvent) -> Option<Msg> {
        // While nothing in the prompt has the focus, every key but Tab comes
        // here (`leave::KeyWatch` reports that Tab itself).
        if self
            .logout
            .as_ref()
            .is_some_and(|l| l.windows.contains(&window))
        {
            return Some(Msg::Wm(WmMsg::LogoutKey(key.clone())));
        }
        if self.key_dialog.as_ref().is_some_and(|k| k.window == window) {
            return Some(Msg::Wm(WmMsg::ShortcutKey(key.clone())));
        }
        let m = self.menu.as_ref()?;
        if m.sub.is_some_and(|(_, s)| s == window) && matches!(key.key, Key::Escape | Key::Left) {
            return Some(Msg::Wm(WmMsg::MenuHover(None)));
        }
        (m.window == window && key.key == Key::Escape).then_some(Msg::Wm(WmMsg::MenuClose))
    }

    /// What `window` shows, if it is one of ours.
    pub fn view(&self, window: WindowId, d: &Desktop, palette: &Palette) -> Option<Element<Msg>> {
        if let Some(m) = self.menu.as_ref() {
            if m.window == window {
                return Some(menu_view(m, d, palette));
            }
            if let Some((sub, _)) = m.sub.filter(|(_, s)| *s == window) {
                return Some(sub_view(m, sub, d, palette));
            }
            if m.catcher == window {
                return Some(
                    button("")
                        .ghost()
                        .on_press(Msg::Wm(WmMsg::MenuClose))
                        .fill(),
                );
            }
        }
        if let Some(k) = self.key_dialog.as_ref() {
            if k.window == window {
                return Some(key_dialog_view(k, palette));
            }
            if k.catcher == window {
                return Some(
                    button("")
                        .ghost()
                        .on_press(Msg::Wm(WmMsg::ShortcutDone(false)))
                        .fill(),
                );
            }
        }
        self.logout
            .as_ref()
            .filter(|l| l.windows.contains(&window))
            .map(|l| logout_view(l, palette))
    }

    /// The key recorder's surface, the window it is for and the key it
    /// holds (Caelum's syntax).
    pub fn key_dialog_state(&self) -> Option<(WindowId, u64, Option<String>)> {
        self.key_dialog.as_ref().map(|k| {
            (
                k.window,
                k.id,
                k.keys.as_ref().map(|(keys, _)| keys.clone()),
            )
        })
    }

    /// The window menu's surface and the window it is for.
    pub fn menu_state(&self) -> Option<(WindowId, u64)> {
        self.menu.as_ref().map(|m| (m.window, m.id))
    }

    /// The open submenu's surface and which it is.
    pub fn submenu_state(&self) -> Option<(WindowId, Sub)> {
        self.menu.as_ref()?.sub.map(|(sub, w)| (w, sub))
    }

    /// The logout prompt's surfaces.
    pub fn logout_windows(&self) -> Option<&[WindowId]> {
        self.logout.as_ref().map(|l| l.windows.as_slice())
    }

    /// The open logout prompt and the seconds it shows, while it counts.
    pub fn logout_prompt(&self) -> Option<(Prompt, Option<u64>)> {
        self.logout
            .as_ref()
            .map(|l| (l.prompt, l.countdown.map(|c| c.shown(Instant::now()))))
    }
}

/// A card like the popups': the window colour, a faint border, rounded.
fn card(content: impl Into<Element<Msg>>, padding: f32, palette: &Palette) -> Element<Msg> {
    let fg = color(palette.text);
    Element::new(
        container(content)
            .padding(padding)
            .background(color(palette.window))
            .border(1.0, fg.with_alpha(0.15))
            .radius(palette.corner_radius)
            .clip(true),
    )
    .fill()
}

fn menu_view(m: &Menu, d: &Desktop, palette: &Palette) -> Element<Msg> {
    match d.window(m.id) {
        Some(w) => rows_view(menu_items(w, d, &m.facts), palette, Some(m.hover)),
        None => gap(0.0),
    }
}

fn sub_view(m: &Menu, sub: Sub, d: &Desktop, palette: &Palette) -> Element<Msg> {
    match d.window(m.id) {
        Some(w) => rows_view(sub_items(sub, w, d, &m.facts), palette, None),
        None => gap(0.0),
    }
}

/// A menu's rows on a card. `hover` is set for the top level: the row the
/// menu last heard the pointer reach, so the others report it.
fn rows_view(items: Vec<Item>, palette: &Palette, hover: Option<Option<usize>>) -> Element<Msg> {
    let font_px = pt_to_px(palette.font_size);
    let rows: Vec<Element<Msg>> = items
        .into_iter()
        .enumerate()
        .map(|(i, item)| {
            let (label, on, lead, enabled, tail) = match item {
                Item::Separator => {
                    return Element::new(container(hdivider()).padding((4.0, 4.0)))
                        .height(SEPARATOR_H)
                        .fill_width();
                }
                Item::Entry {
                    label,
                    on,
                    checked,
                    icon,
                    enabled,
                    keys,
                } => {
                    let lead = match (checked, icon) {
                        (Some(true), _) => Lead::Check,
                        (_, Some(name)) => Lead::Icon(name),
                        _ => Lead::None,
                    };
                    (label, Some(on), lead, enabled, keys.map(Tail::Keys))
                }
                Item::Sub { label, icon, .. } => (
                    label.to_owned(),
                    Some(WmMsg::MenuHover(Some(i))),
                    Lead::Icon(icon.to_owned()),
                    true,
                    Some(Tail::Arrow),
                ),
            };
            let fg = color(palette.text).with_alpha(if enabled { 1.0 } else { 0.4 });
            let lead: Element<Msg> = match lead {
                Lead::Check => Icon::new(IconKind::Check).size(16.0).color(fg).into(),
                Lead::Icon(name) => crate::glyphs::icon(&name, 16.0, fg),
                Lead::None => gap(16.0),
            };
            let mut line = vec![
                Element::new(container(lead).center()).size_px(16.0, 16.0),
                text(label).color(fg).no_wrap().into(),
                spacer(),
            ];
            match tail {
                Some(Tail::Keys(k)) => {
                    line.push(text(k).color(fg.with_alpha(0.6)).no_wrap().into())
                }
                Some(Tail::Arrow) => line.push(
                    Icon::new(IconKind::ChevronRight)
                        .size(16.0)
                        .color(fg)
                        .into(),
                ),
                None => {}
            }
            let line = row(line)
                .gap(10.0)
                .align(Align::Center)
                .width(MENU_W - 2.0 * MENU_PAD - 2.0 * 10.0);
            let b = button(line)
                .ghost()
                .padding((10.0, 0.0))
                .radius(palette.corner_radius);
            let b = match on {
                Some(on) if enabled => b.on_press(Msg::Wm(on)),
                _ => b,
            };
            let b = Element::new(b)
                .height(menu_row_height(font_px))
                .fill_width();
            match hover {
                Some(h) => Element::new(Hover {
                    child: [b],
                    on_enter: (h != Some(i)).then_some(Msg::Wm(WmMsg::MenuHover(Some(i)))),
                })
                .height(menu_row_height(font_px))
                .fill_width(),
                None => b,
            }
        })
        .collect();
    card(column(rows).fill_width(), MENU_PAD, palette)
}

/// What a row shows before its label.
enum Lead {
    Check,
    Icon(String),
    None,
}

/// What a row shows at its right.
enum Tail {
    Keys(String),
    Arrow,
}

/// Reports the pointer moving onto its child, once: `on_enter` is `None`
/// while the menu already knows the pointer is there.
struct Hover<M> {
    child: [Element<M>; 1],
    on_enter: Option<M>,
}

impl<M: Clone + 'static> WispWidget<M> for Hover<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        s
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, size: Size) -> bool {
        if let Event::Pointer(p) = ev
            && p.kind == PointerKind::Move
            && p.pos.x >= 0.0
            && p.pos.y >= 0.0
            && p.pos.x < size.w
            && p.pos.y < size.h
            && let Some(m) = self.on_enter.take()
        {
            cx.emit(m);
        }
        false
    }
    fn children(&self) -> &[Element<M>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

/// KWin's `ShortcutDialog`: the key (or Qt's "Press shortcut") with a
/// clear button, then OK and Cancel.
fn key_dialog_view(k: &KeyDialog, palette: &Palette) -> Element<Msg> {
    let fg = color(palette.text);
    let label: Element<Msg> = match &k.keys {
        Some((_, shown)) => text(shown.clone()).color(fg).no_wrap().into(),
        None => text("Press shortcut")
            .color(fg.with_alpha(0.5))
            .no_wrap()
            .into(),
    };
    let inner = KEYS_W - 2.0 * KEYS_PAD;
    let field = Element::new(
        container(label)
            .align(Align::Start, Align::Center)
            .padding((10.0, 0.0))
            .border(1.0, color(palette.accent))
            .radius(palette.corner_radius),
    )
    .size_px(inner - KEYS_ROW - 6.0, KEYS_ROW);
    let clear = button(crate::glyphs::icon("edit-clear-locationbar-rtl", 16.0, fg))
        .ghost()
        .padding(0.0)
        .radius(palette.corner_radius)
        .on_press(Msg::Wm(WmMsg::ShortcutClear));
    let clear = Element::new(clear).size_px(KEYS_ROW, KEYS_ROW);
    let ok = button("OK")
        .padding((18.0, 6.0))
        .on_press(Msg::Wm(WmMsg::ShortcutDone(true)));
    let cancel = button(text("Cancel").color(fg))
        .secondary()
        .padding((18.0, 6.0))
        .on_press(Msg::Wm(WmMsg::ShortcutDone(false)));
    let body = column(vec![
        row(vec![field, clear]).gap(6.0).into(),
        row(vec![spacer(), Element::new(ok), Element::new(cancel)])
            .gap(8.0)
            .align(Align::Center)
            .width(inner)
            .height(KEYS_ROW),
    ])
    .gap(10.0);
    Element::new(KeyWatch::new(card(body, KEYS_PAD, palette), |k| {
        Msg::Wm(WmMsg::ShortcutKey(k.clone()))
    }))
    .fill()
}

fn logout_view(l: &Logout, palette: &Palette) -> Element<Msg> {
    let fg = color(palette.text);
    let accent = color(palette.accent);
    let single = matches!(l.prompt, Prompt::Only(_));
    // The keyboard selection, drawn once a key was pressed: a ring whose
    // space every button keeps, so nothing moves when it appears.
    let mark = |b: Element<Msg>, i: usize| -> Element<Msg> {
        let on = l.keyed && i == l.selected;
        let ring = if on { accent } else { accent.with_alpha(0.0) };
        let tint = if on {
            accent.with_alpha(0.18)
        } else {
            accent.with_alpha(0.0)
        };
        Element::new(
            container(b)
                .padding(3.0)
                .background(tint)
                .border(2.0, ring)
                .radius(palette.corner_radius + 3.0),
        )
    };
    let buttons = l.buttons();
    let choice_buttons: Vec<Element<Msg>> = buttons
        .iter()
        .enumerate()
        .filter_map(|(i, b)| b.map(|c| (i, c)))
        .map(|(i, c)| {
            let disc = container(crate::glyphs::icon(c.icon(), 36.0, fg))
                .center()
                .background(fg.with_alpha(0.12))
                .radius(36.0);
            // Plasma: "Log Out Now" when it is the only choice.
            let label = if single {
                format!("{} Now", c.label())
            } else {
                c.label().to_owned()
            };
            let body = col![
                Element::new(disc).size_px(72.0, 72.0),
                text(label).color(fg)
            ]
            .gap(10.0)
            .align(Align::Center);
            let b = button(body)
                .ghost()
                .padding((14.0, 12.0))
                .radius(palette.corner_radius)
                .on_press(Msg::Wm(WmMsg::Logout(c)));
            mark(Element::new(b), i)
        })
        .collect();
    let cancel = button(text("Cancel").color(fg))
        .secondary()
        .padding((22.0, 8.0))
        .on_press(Msg::Wm(WmMsg::LogoutCancel));
    let cancel = mark(Element::new(cancel), buttons.len() - 1);
    let mut rows: Vec<Element<Msg>> = Vec::new();
    if let Prompt::Only(choice) = l.prompt {
        // Plasma fades the line out when a key stops the count; it keeps
        // its place so nothing moves.
        let (secs, ink) = match l.countdown {
            Some(c) => (c.shown(Instant::now()), fg),
            None => (TIMEOUT.as_secs(), fg.with_alpha(0.0)),
        };
        rows.push(
            text(crate::leave::countdown_text(choice, secs))
                .color(ink)
                .size(pt_to_px(palette.font_size + 1.0))
                .into(),
        );
    }
    rows.push(row(choice_buttons).gap(12.0).into());
    rows.push(cancel);
    let content = column(rows).gap(32.0).align(Align::Center);
    // A click on the dimmed backdrop cancels, as in Plasma.
    let backdrop = container(content)
        .center()
        .background(Color::BLACK.with_alpha(0.65));
    let area = PointerArea::new(backdrop).on_click(Msg::Wm(WmMsg::LogoutCancel));
    Element::new(KeyWatch::new(Element::new(area), |k| {
        Msg::Wm(WmMsg::LogoutKey(k.clone()))
    }))
    .fill()
}

/// Reports left clicks that its child did not handle.
struct PointerArea<M> {
    child: [Element<M>; 1],
    on_click: Option<M>,
}

impl<M> PointerArea<M> {
    fn new(child: impl Into<Element<M>>) -> Self {
        PointerArea {
            child: [child.into()],
            on_click: None,
        }
    }
    fn on_click(mut self, m: M) -> Self {
        self.on_click = Some(m);
        self
    }
}

impl<M: Clone + 'static> WispWidget<M> for PointerArea<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        s
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, size: Size) -> bool {
        let Event::Pointer(p) = ev else { return false };
        let inside = p.pos.x >= 0.0 && p.pos.y >= 0.0 && p.pos.x < size.w && p.pos.y < size.h;
        match (p.kind, &self.on_click) {
            (PointerKind::Down(MouseButton::Left), Some(_)) => {
                cx.capture_pointer();
                true
            }
            (PointerKind::Up(MouseButton::Left), Some(m)) if cx.has_capture() => {
                if inside {
                    cx.emit(m.clone());
                }
                true
            }
            _ => false,
        }
    }
    fn children(&self) -> &[Element<M>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use caelum_ipc::{DesktopInfo, Event as Ev, OutputInfo, Rect as R};

    /// ksmserver plays the logout sound once the apps have gone and ends
    /// the session when it has played: the choice waits for the sound's
    /// length, and a second request meanwhile does nothing.
    #[test]
    fn the_session_ends_once_the_logout_sound_has_played() {
        use crate::sound::testing::{Home, key_of, use_client, wav};
        use crate::widgets::system_tray::volume::pa::fake::{pair, pump};
        use pulseaudio::protocol::Command;
        use std::cell::RefCell;
        use std::rc::Rc;
        // No windows: leaving acts at once.
        let mut shell = wisp::Headless::without_window(
            crate::Shell::new(caelum_config::Config::default(), None),
            1.0,
        );
        let h = Home::new("leave");
        h.write(
            "usr/knotifications6/plasma_workspace.notifyrc",
            b"[Event/exitkde]\nAction=Sound\nSound=desktop-logout\n",
        );
        // 0.15 s at 48 kHz.
        let file = h.write("usr/sounds/ocean/stereo/desktop-logout.wav", &wav(7_200));
        let (c, mut server) = pair();
        let c = Rc::new(RefCell::new(c));
        use_client(&c);
        let sent = |h: &wisp::Headless<crate::Shell>| -> Vec<Request> {
            h.app().outbox().borrow_mut().drain(..).collect()
        };
        let start = std::time::Instant::now();
        shell.send(Msg::Wm(WmMsg::Logout(Choice::LogOut)));
        shell.send(Msg::Wm(WmMsg::Logout(Choice::Restart)));
        assert_eq!(sent(&shell), vec![], "nothing before the sound has played");
        for _ in 0..16 {
            pump(&mut c.borrow_mut(), &mut server);
            let jobs = c.borrow_mut().take_jobs();
            if jobs.is_empty() {
                break;
            }
            jobs.into_iter().for_each(|j| j());
        }
        let played: Vec<_> = server
            .log
            .iter()
            .filter_map(|c| match c {
                Command::PlaySample(p) => Some(p.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(played, vec![key_of("event", &file)]);
        let mut got = Vec::new();
        while got.is_empty() && start.elapsed() < std::time::Duration::from_secs(3) {
            crate::thread::sleep(std::time::Duration::from_millis(10));
            shell.settle();
            got = sent(&shell);
        }
        assert_eq!(got, vec![Request::Quit], "the first choice, once");
        assert!(start.elapsed() >= std::time::Duration::from_millis(150));
    }

    /// The top level's labels, each submenu's after its own.
    fn tree(w: &WindowInfo, d: &Desktop, f: &MenuFacts) -> Vec<String> {
        let mut v = Vec::new();
        for i in menu_items(w, d, f) {
            match i {
                Item::Entry { label, .. } => v.push(label),
                Item::Sub { label, sub, .. } => {
                    v.push(format!("{label} >"));
                    v.extend(sub_items(sub, w, d, f).into_iter().filter_map(|i| match i {
                        Item::Entry { label, .. } => Some(format!("  {label}")),
                        _ => None,
                    }));
                }
                Item::Separator => {}
            }
        }
        v
    }

    /// Every entry, in the top level and its submenus.
    fn entries(w: &WindowInfo, d: &Desktop, f: &MenuFacts) -> Vec<Item> {
        let mut v = Vec::new();
        for i in menu_items(w, d, f) {
            match i {
                Item::Sub { sub, .. } => v.extend(sub_items(sub, w, d, f)),
                i => v.push(i),
            }
        }
        v.retain(|i| matches!(i, Item::Entry { .. }));
        v
    }

    /// KWin's top level and submenus, the Desktops and Move to Screen ones
    /// only with a choice.
    #[test]
    fn the_menu_offers_desktops_and_screens_only_when_there_are_several() {
        let mut d = Desktop::default();
        let w = WindowInfo {
            id: 1,
            desktop: Some(0),
            keep_above: true,
            keep_below: true,
            ..Default::default()
        };
        d.apply(&Ev::WindowAdded { window: w.clone() });
        assert_eq!(
            tree(&w, &d, &MenuFacts::default()),
            [
                "Maximize",
                "Minimize",
                "Keep Above Others",
                "More Actions >",
                "  Move",
                "  Resize",
                "  Keep Below Others",
                "  Fullscreen",
                "  No Titlebar and Frame",
                "  Hide from Screenshots and Screen Recordings",
                "  Set Window Shortcut…",
                "  Configure Special Window Settings…",
                "  Configure Special Application Settings…",
                "Close"
            ]
        );
        d.apply(&Ev::DesktopsChanged {
            desktops: vec![
                DesktopInfo {
                    index: 0,
                    name: "A".into(),
                },
                DesktopInfo {
                    index: 1,
                    name: "B".into(),
                },
            ],
            current: 0,
        });
        let out = |n: &str, x| OutputInfo {
            name: n.into(),
            enabled: true,
            priority: if x == 0 { 2 } else { 1 },
            logical: R {
                x,
                y: 0,
                w: 100,
                h: 100,
            },
            ..Default::default()
        };
        d.apply(&Ev::OutputsChanged {
            outputs: vec![out("A", 0), out("B", 100)],
        });
        let l = tree(&w, &d, &MenuFacts::default());
        assert_eq!(
            &l[..9],
            [
                "Desktops >",
                "  All Desktops",
                "  Move to A",
                "  Move to B",
                "Maximize",
                "Move to Screen >",
                "  Screen 1 (B)",
                "  Screen 2 (A)",
                "Minimize",
            ]
        );
        let checked = entries(&w, &d, &MenuFacts::default())
            .iter()
            .filter_map(|i| {
                if let Item::Entry {
                    label,
                    checked: Some(true),
                    ..
                } = i
                {
                    Some(label.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            checked,
            ["Move to A", "Keep Above Others", "Keep Below Others"]
        );
    }

    /// A fixed-size window's Resize and Maximize are greyed out and inert;
    /// entries show their shortcut's first key; a screen entry sends the
    /// window to that place in KWin's output order.
    #[test]
    fn fixed_windows_shortcuts_and_screens() {
        use caelum_config::Shortcut;
        let mut d = Desktop::default();
        let w = WindowInfo {
            id: 1,
            output: Some("B".into()),
            ..Default::default()
        };
        d.apply(&Ev::WindowAdded { window: w.clone() });
        let out = |n: &str, priority| OutputInfo {
            name: n.into(),
            enabled: true,
            priority,
            ..Default::default()
        };
        d.apply(&Ev::OutputsChanged {
            outputs: vec![out("A", 2), out("B", 1), out("C", 0)],
        });
        let keys = |k: &str, action| Shortcut {
            keys: vec![k.into()],
            action,
            kde: None,
        };
        let shortcuts = [
            keys("Alt+F4", Action::CloseWindow),
            keys("Ctrl+F4", Action::CloseWindow),
            keys("Super+Prior", Action::ToggleMaximize),
        ];
        let f = MenuFacts::new(true, true, true, &shortcuts);
        let rows: Vec<_> = entries(&w, &d, &f)
            .into_iter()
            .filter_map(|i| match i {
                Item::Entry {
                    label,
                    on,
                    checked,
                    enabled,
                    keys,
                    ..
                } => Some((label, on, checked, enabled, keys)),
                _ => None,
            })
            .collect();
        let get = |l: &str| rows.iter().find(|r| r.0 == l).cloned().unwrap();
        assert!(!get("Resize").3 && !get("Maximize").3 && get("Move").3);
        assert!(!get("No Titlebar and Frame").3);
        assert_eq!(
            get("Set Window Shortcut…").1,
            WmMsg::MenuChoose(Action::SetupWindowShortcut)
        );
        assert!(!get("Set Window Shortcut…").3, "a rule forces the key");
        assert_eq!(
            get("Hide from Screenshots and Screen Recordings").1,
            WmMsg::MenuChoose(Action::ToggleExcludeFromCapture)
        );
        assert_eq!(get("Maximize").4.as_deref(), Some("Meta+PgUp"));
        assert_eq!(get("Close").4.as_deref(), Some("Alt+F4"));
        assert_eq!(get("Minimize").4, None);
        assert_eq!(
            get("Screen 1 (B)"),
            (
                "Screen 1 (B)".into(),
                WmMsg::MenuChoose(Action::WindowToScreen { index: 0 }),
                Some(true),
                true,
                None
            )
        );
        assert_eq!(get("Screen 2 (A)").2, Some(false));
        assert!(
            !rows.iter().any(|r| r.0.contains("(C)")),
            "not in the order"
        );
        assert_eq!(
            get("Configure Special Application Settings…").1,
            WmMsg::MenuChoose(Action::WindowRules { whole_app: true })
        );
    }

    #[test]
    fn the_menu_shows_the_window_in_activities_as_kwin() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let all = ids(&["a", "b", "c"]);
        // From all activities: only the one picked.
        assert_eq!(toggle_activity(&[], "b", &all), ids(&["b"]));
        // Joins, leaves; none left or every one listed means all.
        assert_eq!(toggle_activity(&ids(&["a"]), "b", &all), ids(&["a", "b"]));
        assert_eq!(toggle_activity(&ids(&["a", "b"]), "a", &all), ids(&["b"]));
        assert_eq!(toggle_activity(&ids(&["a"]), "a", &all), ids(&[]));
        assert_eq!(toggle_activity(&ids(&["a", "b"]), "c", &all), ids(&[]));

        let mut d = Desktop::default();
        let w = WindowInfo {
            id: 1,
            activities: ids(&["a"]),
            ..Default::default()
        };
        let activities = |d: &Desktop| {
            let f = MenuFacts::default();
            if !tree(&w, d, &f).contains(&"Show in Activities >".to_owned()) {
                return Vec::new();
            }
            sub_items(Sub::Activities, &w, d, &f)
                .into_iter()
                .filter_map(|i| match i {
                    Item::Entry {
                        label, on, checked, ..
                    } => Some((label, on, checked)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let info = |id: &str, name: &str| caelum_ipc::ActivityInfo {
            id: id.into(),
            name: name.into(),
            icon: String::new(),
        };
        // One activity: no entries, as KWin hides the submenu.
        d.apply(&Ev::ActivitiesChanged {
            activities: vec![info("a", "Work")],
            current: "a".into(),
            recent: ids(&["a"]),
            walking: false,
            managed: false,
        });
        assert!(activities(&d).is_empty());
        d.apply(&Ev::ActivitiesChanged {
            activities: vec![info("a", "Work"), info("b", "Home")],
            current: "a".into(),
            recent: ids(&["a", "b"]),
            walking: false,
            managed: false,
        });
        let m = |v: &[&str]| WmMsg::MenuActivities(ids(v));
        assert_eq!(
            activities(&d),
            [
                ("All Activities".into(), m(&[]), Some(false)),
                ("Work".into(), m(&[]), Some(true)),
                ("Home".into(), m(&[]), Some(false)),
                ("Move to Home".into(), m(&["b"]), None),
            ]
        );
        // Before Maximize, after Desktops.
        assert_eq!(
            tree(&w, &d, &MenuFacts::default())[0],
            "Show in Activities >"
        );
    }

    /// Keys as the recorder takes them: Caelum's syntax with the modifiers
    /// in Qt's order, and KDE's spelling to show.
    #[test]
    fn the_recorder_writes_keys_as_caelum_and_shows_them_as_kde() {
        use wisp::event::Modifiers;
        let press = |key, shift, ctrl, alt, logo| {
            recorded(&KeyEvent {
                key,
                text: None,
                mods: Modifiers {
                    shift,
                    ctrl,
                    alt,
                    logo,
                },
                repeat: false,
            })
        };
        let pair = |a: &str, b: &str| Some((a.to_owned(), b.to_owned()));
        assert_eq!(
            press(Key::Char('k'), false, true, true, true),
            pair("Super+Ctrl+Alt+k", "Meta+Ctrl+Alt+K")
        );
        assert_eq!(
            press(Key::Char(','), true, true, false, false),
            pair("Ctrl+Shift+0x2c", "Ctrl+Shift+,")
        );
        assert_eq!(
            press(Key::PageUp, false, false, false, true),
            pair("Super+Prior", "Meta+PgUp")
        );
        assert_eq!(
            press(Key::F(5), false, false, true, false),
            pair("Alt+F5", "Alt+F5")
        );
        assert_eq!(
            press(Key::Space, false, false, false, false),
            pair("space", "Space")
        );
        assert_eq!(
            press(Key::Control, false, true, false, false),
            None,
            "a modifier alone"
        );
    }

    #[test]
    fn choices_map_to_the_contracts_requests() {
        assert_eq!(
            Choice::Restart.request(),
            Request::RunAction {
                action: Action::Reboot
            }
        );
        assert_eq!(
            Choice::ShutDown.request(),
            Request::RunAction {
                action: Action::PowerOff
            }
        );
        assert_eq!(Choice::LogOut.request(), Request::Quit);
    }
}

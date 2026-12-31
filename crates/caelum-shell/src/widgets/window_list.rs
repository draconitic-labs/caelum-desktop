//! `window_list`: a menu of the open windows, as Plasma's window list.
//!
//! The panel button shows the active window's icon and application name.
//! Clicking it opens a list of the current desktop's windows, sorted by
//! application name then title, under the desktop's name; clicking a row
//! activates that window and closes the list.
//!
//! Meta+1 … Meta+9 (`Action::ActivateTaskEntry`, Plasma's "activate task
//! manager entry N") act on the Nth window of the list as Plasma's task
//! manager does on its Nth task (`TaskTools.activateTask`): a minimized
//! window is restored and activated, the active one is minimized, any
//! other is activated. (In Plasma only the Task Manager applet answers
//! these keys; this panel's window list answers them here.)
//!
//! Cost: nothing while idle; the button changes with the active window and
//! the list is built only while open.

use crate::desktop::Desktop;
use crate::theme::{color, pt_to_px};
use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx};
use caelum_config::Action;
use caelum_ipc::{Event, Request, WindowInfo};
use std::any::Any;
use wisp::prelude::*;
use wisp::ui::widgets::Align;

/// Plasma's icon size for list rows and the panel button
/// (`Kirigami.Units.iconSizes.sizeForLabels`).
const ICON: f32 = 16.0;
const ROW_PAD: f32 = 6.0;
/// The panel button's widest (20 grid units).
const MAX_BUTTON: f32 = 360.0;

enum Message {
    Toggle,
    Activate(u64),
}

pub struct WindowList {
    font_px: f32,
    /// The current activity (windows of others are not listed).
    activity: String,
    /// The popup's size, measured from the windows when it opens.
    size: (f32, f32),
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    Box::new(WindowList {
        font_px: pt_to_px(cx.config.theme.font_size),
        activity: String::new(),
        size: (240.0, 80.0),
    })
}

/// The application's name for an app id: its desktop entry's, else the
/// app id's last part capitalized (`org.example.viewer` is `Viewer`).
fn app_name(app_id: &str) -> String {
    if let Some(e) = crate::apps::try_index().and_then(|i| i.for_app_id(app_id).cloned()) {
        return e.name.clone();
    }
    let last = app_id.rsplit('.').next().unwrap_or(app_id);
    let mut c = last.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// The windows listed: the current desktop's (including those on all
/// desktops) on the current activity, sorted by application name, then
/// title.
fn listed<'a>(d: &'a Desktop, activity: &str) -> Vec<&'a WindowInfo> {
    let mut w: Vec<&WindowInfo> = d
        .windows_on(d.current_desktop)
        .filter(|w| activity.is_empty() || w.activities.is_empty() || w.activities.iter().any(|a| a == activity))
        .collect();
    w.sort_by_cached_key(|w| {
        (
            app_name(&w.app_id).to_lowercase(),
            w.title.to_lowercase(),
            w.id,
        )
    });
    w
}

fn row_height(font_px: f32) -> f32 {
    (font_px * 1.4).max(ICON).round() + 2.0 * ROW_PAD
}

impl WindowList {
    /// Plasma sizes the list to its longest title plus two icon widths;
    /// text width is estimated from the character count.
    fn measure(&self, d: &Desktop) -> (f32, f32) {
        let w = listed(d, &self.activity);
        let longest = w
            .iter()
            .map(|w| w.title.chars().count())
            .max()
            .unwrap_or(15) as f32;
        let width =
            (longest * self.font_px * 0.56 + 2.0 * ICON + 3.0 * ROW_PAD + 16.0).clamp(200.0, 720.0);
        let rows = w.len().max(1) as f32;
        let height = (rows * row_height(self.font_px) + self.font_px * 1.6 + 24.0).min(800.0);
        (width.round(), height.round())
    }
}

impl Widget for WindowList {
    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let fg = color(v.palette.text);
        let active = v.desktop.active_window.and_then(|id| v.desktop.window(id));
        let (glyph, label): (Element<Msg>, String) = match active {
            Some(w) => (
                crate::glyphs::window_icon(w, ICON, color(v.palette.accent)),
                Some(app_name(&w.app_id))
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| w.title.clone()),
            ),
            None => (
                crate::glyphs::icon("preferences-system-windows", ICON, fg),
                "Desktop".into(),
            ),
        };
        let mut content = vec![glyph];
        if v.horizontal() {
            content.push(Element::new(
                container(text(label).color(fg).no_wrap())
                    .max_width(MAX_BUTTON - ICON - 24.0)
                    .clip(true),
            ));
        }
        let b = button(row(content).gap(6.0).align(Align::Center))
            .padding((8.0, 0.0))
            .on_press(v.msg(Message::Toggle));
        let b = if v.popup_open {
            b.secondary()
        } else {
            b.ghost()
        };
        b.fill_height()
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        match msg.downcast_ref::<Message>() {
            Some(Message::Toggle) => {
                self.size = self.measure(cx.desktop);
                cx.toggle_popup();
            }
            Some(Message::Activate(id)) => {
                cx.request(Request::ActivateWindow { id: *id });
                cx.close_popup();
            }
            None => {}
        }
    }

    fn popup(&self, v: &ViewCx) -> Option<Element<Msg>> {
        let p = v.palette;
        let fg = color(p.text);
        let muted = color(p.text_inactive);
        let windows = listed(v.desktop, &self.activity);
        if windows.is_empty() {
            return Some(
                Element::new(container(text("No open windows").color(muted)).center()).fill(),
            );
        }
        let desktop_name = v
            .desktop
            .desktops
            .iter()
            .find(|d| d.index == v.desktop.current_desktop)
            .map(|d| d.name.clone())
            .unwrap_or_default();
        let mut rows: Vec<Element<Msg>> = Vec::with_capacity(windows.len() + 1);
        if !desktop_name.is_empty() {
            rows.push(Element::new(
                container(text(desktop_name).color(muted).size(self.font_px * 0.9))
                    .padding((ROW_PAD, 2.0)),
            ));
        }
        // A button gives its content all the width it wants; rows get the
        // list's width so titles start at the left and clip at the right.
        let width = self.size.0 - 16.0 - 2.0 * ROW_PAD;
        for w in windows {
            let line = row![
                crate::glyphs::window_icon(w, ICON, color(p.accent)),
                Element::new(container(text(w.title.clone()).color(fg).no_wrap()).clip(true))
                    .fill_width()
            ]
            .gap(ROW_PAD)
            .align(Align::Center)
            .width(width);
            let b = button(line)
                .ghost()
                .padding((ROW_PAD, ROW_PAD))
                .radius(p.corner_radius)
                .on_press(v.msg(Message::Activate(w.id)));
            rows.push(
                Element::new(b)
                    .height(row_height(self.font_px))
                    .fill_width(),
            );
        }
        Some(Element::new(scroll(column(rows).gap(0.0).fill_width())).fill())
    }

    fn popup_size(&self) -> (f32, f32) {
        self.size
    }

    fn compositor(&mut self, ev: &Event, _cx: &mut WidgetCx) {
        if let Event::ActivitiesChanged { current, .. } = ev {
            self.activity.clone_from(current);
        }
    }

    fn action(&mut self, action: &Action, cx: &mut WidgetCx) -> bool {
        let Action::ActivateTaskEntry { index } = action else {
            return false;
        };
        for r in task_entry(cx.desktop, &self.activity, *index as usize) {
            cx.request(r);
        }
        true
    }
}

/// What Meta+N asks of entry `index` (Plasma `TaskTools.activateTask` for
/// a single window, `minimizeActiveTaskOnClick` on as by default).
fn task_entry(d: &Desktop, activity: &str, index: usize) -> Vec<Request> {
    let Some(w) = listed(d, activity).get(index).copied() else {
        return Vec::new();
    };
    let id = w.id;
    if w.minimized {
        vec![Request::SetMinimized { id, minimized: false }, Request::ActivateWindow { id }]
    } else if d.active_window == Some(id) {
        vec![Request::SetMinimized { id, minimized: true }]
    } else {
        vec![Request::ActivateWindow { id }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use caelum_ipc::{DesktopInfo, Event};

    #[test]
    fn the_list_holds_the_current_desktop_sorted_by_application() {
        let mut d = Desktop::default();
        d.apply(&Event::DesktopsChanged {
            desktops: vec![
                DesktopInfo {
                    index: 0,
                    name: "One".into(),
                },
                DesktopInfo {
                    index: 1,
                    name: "Two".into(),
                },
            ],
            current: 0,
        });
        let win = |id, app: &str, title: &str, desktop| WindowInfo {
            id,
            app_id: app.into(),
            title: title.into(),
            desktop,
            ..Default::default()
        };
        for w in [
            win(1, "org.mozilla.firefox", "b", Some(0)),
            win(2, "org.kde.dolphin", "Home", Some(0)),
            win(3, "org.kde.konsole", "x", Some(1)),
            win(4, "firefox", "a", None),
        ] {
            d.apply(&Event::WindowAdded { window: w });
        }
        assert_eq!(
            listed(&d, "").iter().map(|w| w.id).collect::<Vec<_>>(),
            vec![2, 4, 1]
        );
        assert_eq!(app_name("org.kde.dolphin"), "Dolphin");
        assert_eq!(app_name(""), "");

        // Meta+N: entry N-1 of that order, with the task manager's rule.
        d.apply(&Event::ActiveWindow { id: Some(4) });
        assert_eq!(task_entry(&d, "", 0), [Request::ActivateWindow { id: 2 }]);
        assert_eq!(
            task_entry(&d, "", 1),
            [Request::SetMinimized { id: 4, minimized: true }]
        );
        let mut w1 = win(1, "org.mozilla.firefox", "b", Some(0));
        w1.minimized = true;
        d.apply(&Event::WindowChanged { window: w1 });
        assert_eq!(
            task_entry(&d, "", 2),
            [
                Request::SetMinimized { id: 1, minimized: false },
                Request::ActivateWindow { id: 1 }
            ]
        );
        assert!(task_entry(&d, "", 3).is_empty());

        // Windows of another activity are not listed.
        let mut w5 = win(5, "aaa", "elsewhere", Some(0));
        w5.activities = vec!["work".into()];
        d.apply(&Event::WindowAdded { window: w5 });
        assert_eq!(listed(&d, "home").len(), 3);
        assert_eq!(listed(&d, "work").len(), 4);
    }
}

//! `pager`: one cell per virtual desktop, the screen layout in miniature
//! with each window's outline; clicking a cell switches to that desktop.
//! `activity_pager` uses the same drawing with one cell per activity,
//! showing the current desktop's windows on that activity; clicking a cell
//! switches to that activity. Both show only windows of the activity a
//! cell stands for (the desktop pager: the current one), as Plasma's.
//! Under panel focus (Meta+Alt+P) each cell takes the keyboard in turn and
//! Enter or Space acts as a click.
//!
//! As in Plasma 6.8 (`applets/pager/main.qml`): the pager draws nothing
//! while there is only one desktop (one running activity, for the
//! activity pager), each cell's tooltip names its desktop and lists its
//! windows, and windows are drawn in the text colour (brighter on the
//! current desktop, brightest when active).
//!
//! Cost: nothing while idle. The cells are redrawn from the compositor
//! model on window and desktop events; the outlines are canvas paths that
//! wisp hashes by content, so a window event that moves nothing damages
//! nothing.

use crate::desktop::Desktop;
use crate::theme::color;
use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx, focus_ring};
use caelum_ipc::{ActivityInfo, Event, Request};
use std::any::Any;
use wisp::prelude::*;

/// Space between the cells and the panel's edges.
const PAD: f32 = 4.0;

#[derive(Clone, Copy)]
enum Mode {
    Desktops,
    Activities,
}

struct Switch(u32);

pub struct Pager {
    mode: Mode,
    /// Desktops from the config, until the compositor says otherwise.
    configured: u32,
    /// The activities and the current one (`Event::ActivitiesChanged`).
    activities: Vec<ActivityInfo>,
    activity: String,
    /// The cell with the panel focus.
    focus: Option<usize>,
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    Box::new(Pager {
        mode: Mode::Desktops,
        configured: cx.config.windows.desktops.len().max(1) as u32,
        activities: Vec::new(),
        activity: String::new(),
        focus: None,
    })
}

pub fn new_activities(_cx: &Context) -> Box<dyn Widget> {
    Box::new(Pager {
        mode: Mode::Activities,
        configured: 1,
        activities: Vec::new(),
        activity: String::new(),
        focus: None,
    })
}

/// The bounding box of the enabled outputs, in global logical pixels.
fn screen(d: &Desktop) -> Rect {
    let mut r: Option<Rect> = None;
    for o in d
        .outputs
        .iter()
        .filter(|o| o.enabled && o.logical.w > 0 && o.logical.h > 0)
    {
        let l = Rect::new(
            o.logical.x as f32,
            o.logical.y as f32,
            o.logical.w as f32,
            o.logical.h as f32,
        );
        r = Some(match r {
            None => l,
            Some(a) => {
                let (x0, y0) = (a.x.min(l.x), a.y.min(l.y));
                let (x1, y1) = ((a.x + a.w).max(l.x + l.w), (a.y + a.h).max(l.y + l.h));
                Rect::new(x0, y0, x1 - x0, y1 - y0)
            }
        });
    }
    r.unwrap_or(Rect::new(0.0, 0.0, 1920.0, 1080.0))
}

/// One cell: which desktop it switches to, whether it is the current one,
/// and its windows (geometry, active), with the titles of its windows and
/// of its minimized ones for the tooltip.
/// How a window is drawn: active, and asking for attention.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Look {
    active: bool,
    urgent: bool,
}

struct Cell {
    index: u32,
    current: bool,
    name: String,
    windows: Vec<(Rect, Look)>,
    titles: Vec<String>,
    minimized: Vec<String>,
}

/// Plasma's `generateWindowList`: at most four names (five when there are
/// exactly five), then how many more.
fn window_list(names: &[String]) -> String {
    let max = if names.len() == 5 { 5 } else { 4 };
    let mut out: Vec<String> = names.iter().take(max).map(|n| format!("• {n}")).collect();
    match names.len().saturating_sub(max) {
        0 => {}
        1 => out.push("…and 1 other window".into()),
        more => out.push(format!("…and {more} other windows")),
    }
    out.join("\n")
}

/// The tooltip's text under the desktop's name: its windows, then its
/// minimized windows (Plasma's `updateSubTextIfNeeded`).
fn tooltip_text(visible: &[String], minimized: &[String]) -> String {
    let mut parts = Vec::new();
    match visible.len() {
        0 => {}
        1 => parts.push(visible[0].clone()),
        n => parts.push(format!("{n} Windows:\n{}", window_list(visible))),
    }
    match minimized.len() {
        0 => {}
        1 => parts.push(format!("1 Minimized Window:\n{}", window_list(minimized))),
        n => parts.push(format!(
            "{n} Minimized Windows:\n{}",
            window_list(minimized)
        )),
    }
    parts.join("\n")
}

impl Pager {
    /// Plasma hides the pager (`HiddenStatus`) unless there is more than
    /// one desktop, or more than one activity for the activity pager.
    fn shown(&self, d: &Desktop) -> bool {
        match self.mode {
            Mode::Activities => self.activities.len() > 1,
            Mode::Desktops if d.desktops.is_empty() => self.configured > 1,
            Mode::Desktops => d.desktops.len() > 1,
        }
    }

    fn cells(&self, d: &Desktop) -> Vec<Cell> {
        let on = |index: u32, activity: &str| {
            d.windows_on(index)
                // `skip_pager` is not filtered: Plasma's pager filters
                // `SkipPager`, but its Wayland task model never reports it
                // (the window-management protocol has no such state), so
                // the user's Plasma pager shows those windows too.
                .filter(|w| {
                    activity.is_empty()
                        || w.activities.is_empty()
                        || w.activities.iter().any(|a| a == activity)
                })
                .collect::<Vec<_>>()
        };
        let cell = |index: u32, current: bool, name: String, activity: &str| {
            let all = on(
                if matches!(self.mode, Mode::Activities) {
                    d.current_desktop
                } else {
                    index
                },
                activity,
            );
            let titles = all
                .iter()
                .filter(|w| !w.minimized)
                .map(|w| w.title.clone())
                .collect();
            let minimized = all
                .iter()
                .filter(|w| w.minimized)
                .map(|w| w.title.clone())
                .collect();
            let mut windows: Vec<(Rect, Look)> = all
                .iter()
                .filter(|w| !w.minimized)
                .map(|w| {
                    (
                        Rect::new(
                            w.geometry.x as f32,
                            w.geometry.y as f32,
                            w.geometry.w as f32,
                            w.geometry.h as f32,
                        ),
                        Look {
                            active: d.active_window == Some(w.id),
                            urgent: w.urgent,
                        },
                    )
                })
                .collect();
            // The active window is on top.
            windows.sort_by_key(|&(_, look)| look.active);
            Cell {
                index,
                current,
                name,
                windows,
                titles,
                minimized,
            }
        };
        match self.mode {
            Mode::Activities if !self.activities.is_empty() => self
                .activities
                .iter()
                .enumerate()
                .map(|(i, a)| cell(i as u32, a.id == self.activity, a.name.clone(), &a.id))
                .collect(),
            // Before the compositor says: the one activity.
            Mode::Activities => vec![cell(0, true, String::new(), "")],
            Mode::Desktops => {
                let desktops: Vec<(u32, String)> = if d.desktops.is_empty() {
                    (0..self.configured)
                        .map(|i| (i, format!("Desktop {}", i + 1)))
                        .collect()
                } else {
                    d.desktops
                        .iter()
                        .map(|x| (x.index, x.name.clone()))
                        .collect()
                };
                desktops
                    .into_iter()
                    .map(|(i, name)| cell(i, i == d.current_desktop, name, &self.activity))
                    .collect()
            }
        }
    }
}

impl Widget for Pager {
    fn hidden(&self, desktop: &Desktop) -> bool {
        !self.shown(desktop)
    }

    fn view(&self, v: &ViewCx) -> Element<Msg> {
        if !self.shown(v.desktop) {
            return gap(0.0);
        }
        let p = v.palette;
        let (fg, accent, neutral) = (color(p.text), color(p.accent), color(p.neutral));
        let screen = screen(v.desktop);
        let aspect = screen.w / screen.h;
        let (cw, ch) = if v.horizontal() {
            let h = v.thickness - 2.0 * PAD;
            ((h * aspect).round(), h)
        } else {
            let w = v.thickness - 2.0 * PAD;
            (w, (w / aspect).round())
        };
        let cells: Vec<Element<Msg>> = self
            .cells(v.desktop)
            .into_iter()
            .enumerate()
            .map(|(i, cell)| {
                let current = cell.current;
                let windows = cell.windows;
                let tip = Tooltip::new(cell.name, tooltip_text(&cell.titles, &cell.minimized));
                let art = Canvas::new(move |cx, s| {
                    let k = s.w / screen.w;
                    let frame = Rect::new(0.0, 0.0, s.w, s.h);
                    let (bg, edge) = if current {
                        (accent.with_alpha(0.2), accent)
                    } else {
                        (fg.with_alpha(0.06), fg.with_alpha(0.3))
                    };
                    cx.painter.fill(frame, Radii::all(2.0), bg);
                    for &(g, look) in &windows {
                        let active = look.active;
                        let r = Rect::new(
                            ((g.x - screen.x) * k).round(),
                            ((g.y - screen.y) * k).round(),
                            (g.w * k).round().max(2.0),
                            (g.h * k).round().max(2.0),
                        );
                        // Plasma's window colours: the text colour, more
                        // opaque on the current desktop and when active.
                        let wf = fg.with_alpha(match (current, active) {
                            (true, true) => 0.6,
                            (true, false) => 0.35,
                            (false, true) => 0.5,
                            (false, false) => 0.17,
                        });
                        let wb = if active { fg } else { fg.with_alpha(0.5) };
                        cx.painter.fill(r, Radii::all(1.0), wf);
                        // A window asking for attention: 2 px in the
                        // neutral text colour, as Plasma's.
                        if look.urgent {
                            cx.painter.border(r, Radii::all(1.0), 2.0, neutral);
                        } else {
                            cx.painter.border(r, Radii::all(1.0), 1.0, wb);
                        }
                    }
                    cx.painter.border(frame, Radii::all(2.0), 1.0, edge);
                })
                .size_px(cw, ch);
                // Clicking the current desktop does nothing, as in Plasma.
                let press = (!current).then(|| v.msg(Switch(cell.index)));
                let el = Element::new(
                    button(art)
                        .ghost()
                        .padding(0.0)
                        .radius(2.0)
                        .on_press_maybe(press),
                )
                .tooltip(tip);
                if self.focus == Some(i) {
                    focus_ring(el, p)
                } else {
                    el
                }
            })
            .collect();
        let list = if v.horizontal() {
            row(cells)
        } else {
            column(cells)
        };
        Element::new(container(list.gap(PAD)).center().padding(PAD)).fill_height()
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        if let Some(Switch(index)) = msg.downcast_ref() {
            match self.mode {
                Mode::Desktops => cx.request(Request::SwitchDesktop { index: *index }),
                Mode::Activities => {
                    if let Some(a) = self.activities.get(*index as usize) {
                        cx.request(Request::SwitchActivity { id: a.id.clone() });
                    }
                }
            }
        }
    }

    fn focus_items(&self, desktop: &Desktop) -> usize {
        if self.shown(desktop) {
            self.cells(desktop).len()
        } else {
            0
        }
    }

    fn focus_item(&mut self, item: Option<usize>) {
        self.focus = item;
    }

    fn focus_activate(&mut self, item: usize, cx: &mut WidgetCx) {
        let cell = self.cells(cx.desktop).into_iter().nth(item);
        if let Some(cell) = cell.filter(|c| !c.current) {
            self.update(&Switch(cell.index), cx);
        }
    }

    fn compositor(&mut self, ev: &Event, _cx: &mut WidgetCx) {
        if let Event::ActivitiesChanged {
            activities,
            current,
            ..
        } = ev
        {
            self.activities.clone_from(activities);
            self.activity.clone_from(current);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use caelum_ipc::{DesktopInfo, Event, OutputInfo, Rect as R, WindowInfo};

    fn model() -> Desktop {
        let mut d = Desktop::default();
        let out = |name: &str, x| OutputInfo {
            name: name.into(),
            enabled: true,
            logical: R {
                x,
                y: 0,
                w: 1920,
                h: 1080,
            },
            ..Default::default()
        };
        d.apply(&Event::OutputsChanged {
            outputs: vec![out("DP-1", 0), out("DP-2", 1920)],
        });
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
            current: 1,
        });
        let win = |id, desktop, minimized| WindowInfo {
            id,
            desktop,
            minimized,
            geometry: R {
                x: 100,
                y: 100,
                w: 800,
                h: 600,
            },
            ..Default::default()
        };
        for w in [
            win(1, Some(0), false),
            win(2, Some(1), false),
            win(3, Some(1), true),
            win(4, None, false),
        ] {
            d.apply(&Event::WindowAdded { window: w });
        }
        d.apply(&Event::ActiveWindow { id: Some(2) });
        d
    }

    #[test]
    fn cells_hold_their_desktops_visible_windows_with_the_active_one_on_top() {
        let d = model();
        assert_eq!(screen(&d), Rect::new(0.0, 0.0, 3840.0, 1080.0));
        let mut p = Pager {
            mode: Mode::Desktops,
            configured: 1,
            activities: Vec::new(),
            activity: String::new(),
            focus: None,
        };
        let cells = p.cells(&d);
        assert_eq!(
            cells
                .iter()
                .map(|c| (c.index, c.current, c.windows.len()))
                .collect::<Vec<_>>(),
            vec![(0, false, 2), (1, true, 2)]
        );
        assert_eq!(cells[1].windows.last().map(|w| w.1.active), Some(true));
        p.mode = Mode::Activities;
        let a = p.cells(&d);
        assert_eq!((a.len(), a[0].index, a[0].current), (1, 0, true));
        assert_eq!(a[0].windows.len(), 2);

        // Two activities: a cell each, with the windows on each.
        let mut d = d;
        let mut w5 = WindowInfo {
            id: 5,
            desktop: Some(1),
            ..Default::default()
        };
        w5.activities = vec!["work".into()];
        d.apply(&Event::WindowAdded { window: w5 });
        let info = |id: &str| ActivityInfo {
            id: id.into(),
            name: id.into(),
            icon: String::new(),
        };
        p.activities = vec![info("home"), info("work")];
        p.activity = "home".into();
        let a = p.cells(&d);
        assert_eq!(
            a.iter()
                .map(|c| (c.index, c.current, c.windows.len()))
                .collect::<Vec<_>>(),
            vec![(0, true, 2), (1, false, 3)]
        );
        // The desktop pager shows the current activity's windows only.
        p.mode = Mode::Desktops;
        assert_eq!(p.cells(&d)[1].windows.len(), 2);
    }

    #[test]
    fn before_the_compositor_answers_the_configured_desktops_show() {
        let p = Pager {
            mode: Mode::Desktops,
            configured: 3,
            activities: Vec::new(),
            activity: String::new(),
            focus: None,
        };
        assert_eq!(p.cells(&Desktop::default()).len(), 3);
        assert!(p.shown(&Desktop::default()));
    }

    #[test]
    fn one_desktop_or_one_activity_hides_the_pager_as_plasma_does() {
        let mut p = Pager {
            mode: Mode::Desktops,
            configured: 1,
            activities: Vec::new(),
            activity: String::new(),
            focus: None,
        };
        assert!(p.hidden(&Desktop::default()), "one configured desktop");
        let mut d = Desktop::default();
        d.apply(&Event::DesktopsChanged {
            desktops: vec![DesktopInfo {
                index: 0,
                name: "One".into(),
            }],
            current: 0,
        });
        assert!(p.hidden(&d));
        assert_eq!(p.focus_items(&d), 0, "panel focus skips it");
        assert!(!p.hidden(&model()), "two desktops show");
        p.mode = Mode::Activities;
        assert!(p.hidden(&model()), "no activities known yet");
        let info = |id: &str| ActivityInfo {
            id: id.into(),
            name: id.into(),
            icon: String::new(),
        };
        p.activities = vec![info("home")];
        assert!(p.hidden(&model()));
        p.activities.push(info("work"));
        assert!(!p.hidden(&model()));
    }

    #[test]
    fn the_tooltip_lists_windows_as_plasma_does() {
        let names = |n: usize| (1..=n).map(|i| format!("W{i}")).collect::<Vec<_>>();
        assert_eq!(tooltip_text(&[], &[]), "");
        assert_eq!(tooltip_text(&names(1), &[]), "W1");
        assert_eq!(tooltip_text(&names(2), &[]), "2 Windows:\n• W1\n• W2");
        assert_eq!(
            tooltip_text(&names(5), &[]),
            "5 Windows:\n• W1\n• W2\n• W3\n• W4\n• W5",
            "five fit; a sixth line would say as much"
        );
        assert_eq!(
            tooltip_text(&names(7), &names(1)),
            "7 Windows:\n• W1\n• W2\n• W3\n• W4\n…and 3 other windows\n1 Minimized Window:\n• W1"
        );
        let d = model();
        let p = Pager {
            mode: Mode::Desktops,
            configured: 1,
            activities: Vec::new(),
            activity: String::new(),
            focus: None,
        };
        let cells = p.cells(&d);
        assert_eq!(cells[1].name, "Two");
        assert_eq!((cells[1].titles.len(), cells[1].minimized.len()), (2, 1));
    }
}

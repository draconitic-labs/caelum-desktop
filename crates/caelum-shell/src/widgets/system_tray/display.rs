//! `display`: Plasma's Display Configuration applet (`org.kde.kscreen`):
//! "Block sleep and screen locking", and each output's resolution,
//! refresh rate, scale and adaptive sync, sent to the compositor as
//! `Request::InhibitIdle` and `Request::ConfigureOutput`. Outputs come
//! from the shell's desktop model, so the item costs nothing until used.

use super::icon::Icon;
use super::{Category, ItemContext, ItemCx, ItemView, Status, TrayItem};
use crate::widget::Msg;
use caelum_ipc::{Mode, OutputInfo, Request, Vrr};
use std::any::Any;
use wisp::prelude::*;
use wisp::ui::widgets::Align;

pub fn new(_cx: &ItemContext) -> Box<dyn TrayItem> {
    Box::new(Display { inhibit: false })
}

pub struct Display {
    inhibit: bool,
}

enum DMsg {
    Inhibit(bool),
    Mode(String, Mode),
    Scale(String, f64),
    Vrr(String, Vrr),
}

/// Distinct resolutions, largest first.
pub fn resolutions(modes: &[Mode]) -> Vec<(u32, u32)> {
    let mut r: Vec<(u32, u32)> = modes.iter().map(|m| (m.width, m.height)).collect();
    r.sort_by_key(|&(w, h)| std::cmp::Reverse((w as u64 * h as u64, w)));
    r.dedup();
    r
}

/// The modes of one resolution, fastest first.
pub fn rates(modes: &[Mode], (w, h): (u32, u32)) -> Vec<Mode> {
    let mut r: Vec<Mode> = modes
        .iter()
        .filter(|m| m.width == w && m.height == h)
        .copied()
        .collect();
    r.sort_by_key(|m| std::cmp::Reverse(m.refresh_mhz));
    r.dedup_by_key(|m| m.refresh_mhz);
    r
}

/// The mode to use at another resolution: its preferred mode, else the
/// fastest.
pub fn mode_at(modes: &[Mode], res: (u32, u32)) -> Option<Mode> {
    let r = rates(modes, res);
    r.iter().find(|m| m.preferred).or(r.first()).copied()
}

/// The neighbour of `cur` in `list` one step `dir` away, if any.
fn step<T: PartialEq + Copy>(list: &[T], cur: T, dir: isize) -> Option<T> {
    let i = list.iter().position(|x| *x == cur)? as isize + dir;
    (0..list.len() as isize)
        .contains(&i)
        .then(|| list[i as usize])
}

/// Scale steps of 25 %, as Plasma's slider, from 50 % to 300 %.
pub fn scale_step(scale: f64, dir: f64) -> f64 {
    ((scale * 4.0).round() + dir).clamp(2.0, 12.0) / 4.0
}

impl Display {
    fn output(&self, o: &OutputInfo, v: &ItemView) -> Element<Msg> {
        let t = v.palette;
        let fg = crate::theme::color(t.text);
        let muted = crate::theme::color(t.text_inactive);
        let name = o.name.clone();
        let title = match (o.make.is_empty(), o.model.is_empty()) {
            (false, false) => format!("{} {}", o.make, o.model),
            (true, false) => o.model.clone(),
            _ => o.name.clone(),
        };
        let arrows = |label: String, left: Option<Msg>, right: Option<Msg>| -> Element<Msg> {
            row![
                button(icon(IconKind::ChevronLeft).size(14.0))
                    .ghost()
                    .padding(4.0)
                    .on_press_maybe(left),
                Element::new(text(label).color(fg).no_wrap()).width(Length::Px(120.0)),
                button(icon(IconKind::ChevronRight).size(14.0))
                    .ghost()
                    .padding(4.0)
                    .on_press_maybe(right),
            ]
            .gap(4.0)
            .align(Align::Center)
            .into()
        };
        let line = |label: &str, control: Element<Msg>| -> Element<Msg> {
            row![
                Element::new(text(label.to_owned()).color(muted)).fill_width(),
                control
            ]
            .gap(8.0)
            .align(Align::Center)
            .into()
        };
        let cur = (o.mode.width, o.mode.height);
        let res = resolutions(&o.modes);
        let pick_res = |dir| {
            step(&res, cur, dir)
                .and_then(|r| mode_at(&o.modes, r))
                .map(|m| v.msg(DMsg::Mode(name.clone(), m)))
        };
        let rr = rates(&o.modes, cur);
        let pick_rate = |dir| {
            let cur = rr
                .iter()
                .find(|m| m.refresh_mhz == o.mode.refresh_mhz)
                .copied()?;
            step(&rr, cur, dir).map(|m| v.msg(DMsg::Mode(name.clone(), m)))
        };
        let scale = |dir| {
            let s = scale_step(o.scale, dir);
            ((s - o.scale).abs() > 1e-6).then(|| v.msg(DMsg::Scale(name.clone(), s)))
        };
        let mut rows: Vec<Element<Msg>> = vec![
            row![
                Element::new(text(title).semibold().color(fg)).fill_width(),
                text(o.name.clone()).size(12.0).color(muted)
            ]
            .align(Align::Center)
            .into(),
            line(
                "Resolution",
                arrows(
                    format!("{} × {}", o.mode.width, o.mode.height),
                    pick_res(1),
                    pick_res(-1),
                ),
            ),
            line(
                "Refresh rate",
                arrows(
                    format!("{:.2} Hz", o.mode.refresh_mhz as f64 / 1000.0),
                    pick_rate(1),
                    pick_rate(-1),
                ),
            ),
            line(
                "Scale",
                arrows(format!("{:.0} %", o.scale * 100.0), scale(-1.0), scale(1.0)),
            ),
        ];
        if o.vrr_capable {
            let choice = |label: &str, value: Vrr| -> Element<Msg> {
                let b = button(text(label.to_owned()).size(12.0)).padding((8.0, 3.0));
                let b = if o.vrr == value { b } else { b.ghost() };
                b.on_press(v.msg(DMsg::Vrr(name.clone(), value))).into()
            };
            rows.push(line(
                "Adaptive sync",
                row![
                    choice("Automatic", Vrr::Auto),
                    choice("Always", Vrr::On),
                    choice("Never", Vrr::Off)
                ]
                .gap(2.0)
                .into(),
            ));
        }
        column(rows).gap(6.0).into()
    }
}

impl TrayItem for Display {
    fn title(&self) -> String {
        "Display Configuration".to_owned()
    }

    fn icon(&self) -> Icon {
        Icon::name("preferences-desktop-display-randr")
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn status(&self) -> Status {
        if self.inhibit {
            Status::Active
        } else {
            Status::Passive
        }
    }

    fn tooltip(&self) -> Option<super::Tooltip> {
        Some(super::Tooltip {
            title: self.title(),
            text: if self.inhibit {
                "Sleep and screen locking are blocked".to_owned()
            } else {
                String::new()
            },
        })
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        let Some(m) = msg.downcast_ref::<DMsg>() else {
            return;
        };
        let configure = |name: &str| Request::ConfigureOutput {
            name: name.to_owned(),
            enabled: None,
            mode: None,
            scale: None,
            position: None,
            vrr: None,
        };
        match m {
            DMsg::Inhibit(on) => {
                self.inhibit = *on;
                cx.request(Request::InhibitIdle { inhibit: *on });
            }
            DMsg::Mode(name, mode) => {
                let mut r = configure(name);
                if let Request::ConfigureOutput { mode: m, .. } = &mut r {
                    *m = Some(*mode);
                }
                cx.request(r);
            }
            DMsg::Scale(name, s) => {
                let mut r = configure(name);
                if let Request::ConfigureOutput { scale, .. } = &mut r {
                    *scale = Some(*s);
                }
                cx.request(r);
            }
            DMsg::Vrr(name, vrr) => {
                let mut r = configure(name);
                if let Request::ConfigureOutput { vrr: v, .. } = &mut r {
                    *v = Some(*vrr);
                }
                cx.request(r);
            }
        }
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        let muted = crate::theme::color(v.palette.text_inactive);
        let mut parts: Vec<Element<Msg>> = vec![
            switch(self.inhibit, "Block sleep and screen locking")
                .on_change({
                    let addr = v.addr();
                    move |on| addr.msg(DMsg::Inhibit(on))
                })
                .into(),
            hdivider().into(),
        ];
        let outputs: Vec<&OutputInfo> = v.desktop.outputs.iter().filter(|o| o.enabled).collect();
        if outputs.is_empty() {
            parts.push(
                Element::new(text("No displays reported by the compositor").color(muted))
                    .center()
                    .fill(),
            );
        } else {
            let sections: Vec<Element<Msg>> = outputs.iter().map(|o| self.output(o, v)).collect();
            parts.push(
                Element::new(scroll(
                    Element::new(column(sections).gap(16.0)).fill_width(),
                ))
                .fill(),
            );
        }
        Some(column(parts).gap(10.0).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(width: u32, height: u32, refresh_mhz: u32, preferred: bool) -> Mode {
        Mode {
            width,
            height,
            refresh_mhz,
            preferred,
        }
    }

    #[test]
    fn modes_group_by_resolution_and_rate() {
        let modes = [
            m(1920, 1080, 60_000, false),
            m(2560, 1440, 59_951, false),
            m(2560, 1440, 239_760, true),
            m(2560, 1440, 143_998, false),
            m(1920, 1080, 120_000, false),
        ];
        assert_eq!(resolutions(&modes), [(2560, 1440), (1920, 1080)]);
        let r: Vec<u32> = rates(&modes, (2560, 1440))
            .iter()
            .map(|m| m.refresh_mhz)
            .collect();
        assert_eq!(r, [239_760, 143_998, 59_951]);
        assert_eq!(mode_at(&modes, (2560, 1440)).unwrap().refresh_mhz, 239_760);
        assert_eq!(mode_at(&modes, (1920, 1080)).unwrap().refresh_mhz, 120_000);
        assert_eq!(step(&[1, 2, 3], 2, 1), Some(3));
        assert_eq!(step(&[1, 2, 3], 3, 1), None);
        assert_eq!(scale_step(1.0, 1.0), 1.25);
        assert_eq!(scale_step(1.1, -1.0), 0.75);
        assert_eq!(scale_step(3.0, 1.0), 3.0);
    }
}

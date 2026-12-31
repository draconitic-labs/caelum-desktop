//! `separator`: a thin rule across the panel between widget groups, as
//! Latte's separator draws it. One imported from Plasma's margins
//! separator (`org.kde.plasma.marginsseparator`) is a 1 px gap: Plasma
//! draws its line only in the panel's edit mode.

use crate::widget::{Context, Msg, ViewCx, Widget};
use wisp::prelude::*;

pub struct Separator {
    /// Plasma's margins separator: nothing drawn.
    invisible: bool,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct Options {
    plasma_plugin: String,
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    let o: Options = cx.options();
    Box::new(Separator {
        invisible: o.plasma_plugin == "org.kde.plasma.marginsseparator",
    })
}

impl Widget for Separator {
    fn view(&self, v: &ViewCx) -> Element<Msg> {
        if self.invisible {
            return if v.horizontal() {
                gap(1.0).fill_height()
            } else {
                gap(1.0).fill_width()
            };
        }
        let c = crate::theme::color(v.palette.text).with_alpha(0.2);
        // The rule spans the middle half of the panel's thickness.
        let inset = (v.thickness / 4.0).round();
        if v.horizontal() {
            Element::new(
                container(vdivider().color(c)).padding(Insets::new(inset, 4.0, inset, 4.0)),
            )
            .fill_height()
        } else {
            Element::new(
                container(hdivider().color(c)).padding(Insets::new(4.0, inset, 4.0, inset)),
            )
            .fill_width()
        }
    }
}

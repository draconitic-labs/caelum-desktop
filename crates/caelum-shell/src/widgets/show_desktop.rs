//! `show_desktop`: minimizes every window to show the desktop, and brings
//! them back on a second click (the compositor's show-desktop mode).
//!
//! Cost: nothing between clicks. The pressed look follows the
//! compositor's `show_desktop_changed` events, so a shortcut or a window
//! opening updates it too.

use crate::theme::color;
use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx};
use caelum_ipc::Request;
use std::any::Any;
use wisp::prelude::*;

struct Toggle;

pub struct ShowDesktop;

pub fn new(_cx: &Context) -> Box<dyn Widget> {
    Box::new(ShowDesktop)
}

impl Widget for ShowDesktop {
    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let size = crate::glyphs::panel_icon_size(v.thickness);
        // Plasma's Show Desktop defaults to the symbolic icon.
        let glyph = crate::glyphs::icon("user-desktop-symbolic", size, color(v.palette.text));
        let b = button(glyph).padding((6.0, 0.0)).on_press(v.msg(Toggle));
        let b = if v.desktop.show_desktop {
            b.secondary()
        } else {
            b.ghost()
        };
        b.fill_height()
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        if msg.is::<Toggle>() {
            cx.request(Request::ShowDesktop { show: None });
        }
    }
}

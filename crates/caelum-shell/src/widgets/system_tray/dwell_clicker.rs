//! `dwell_clicker`: clicks where the pointer rests, switched on and off
//! here and carried out by the compositor (`Request::SetDwellClick`).
//! Middle click switches it directly.

use super::icon::Icon;
use super::{Category, ItemContext, ItemCx, ItemView, Status, TrayItem};
use crate::widget::Msg;
use caelum_ipc::Request;
use std::any::Any;
use wisp::prelude::*;

pub fn new(_cx: &ItemContext) -> Box<dyn TrayItem> {
    Box::new(DwellClicker { on: false })
}

pub struct DwellClicker {
    on: bool,
}

struct Set(bool);

impl DwellClicker {
    fn set(&mut self, on: bool, cx: &mut ItemCx) {
        self.on = on;
        cx.request(Request::SetDwellClick { enabled: on });
    }
}

impl TrayItem for DwellClicker {
    fn title(&self) -> String {
        "Dwell Click".to_owned()
    }

    fn icon(&self) -> Icon {
        Icon::name("input-mouse-click-left")
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn status(&self) -> Status {
        if self.on {
            Status::Active
        } else {
            Status::Passive
        }
    }

    fn tooltip(&self) -> Option<super::Tooltip> {
        Some(super::Tooltip {
            title: self.title(),
            text: if self.on { "On" } else { "Off" }.to_owned(),
        })
    }

    fn secondary_activate(&mut self, cx: &mut ItemCx) {
        let on = !self.on;
        self.set(on, cx);
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        if let Some(Set(on)) = msg.downcast_ref::<Set>() {
            self.set(*on, cx);
        }
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        let addr = v.addr();
        let muted = crate::theme::color(v.palette.text_inactive);
        Some(
            column(vec![
                switch(self.on, "Click when the pointer stops")
                    .on_change(move |on| addr.msg(Set(on)))
                    .into(),
                text("Resting the pointer over something clicks it. Middle-click the icon to switch quickly.")
                    .color(muted)
                    .into(),
            ])
            .gap(10.0)
            .into(),
        )
    }

    fn popup_size(&self) -> Option<(f32, f32)> {
        Some((360.0, 120.0))
    }
}

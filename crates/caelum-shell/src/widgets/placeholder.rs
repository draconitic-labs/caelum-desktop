//! Stands in for a widget kind that is not written yet (or not known): the
//! kind's name in the panel, and a popup with its config entry, so the
//! layout, the order and the options can be checked.

use crate::widget::{Context, Msg, ViewCx, Widget, WidgetCx};
use std::any::Any;
use wisp::prelude::*;

pub struct Placeholder {
    label: String,
    options: String,
}

struct Toggle;

impl Placeholder {
    pub fn new(cx: &Context) -> Placeholder {
        Placeholder::labelled(cx, cx.widget.kind.clone())
    }

    /// For a kind the registry does not know.
    pub fn unknown(cx: &Context) -> Placeholder {
        Placeholder::labelled(cx, format!("{}?", cx.widget.kind))
    }

    fn labelled(cx: &Context, label: String) -> Placeholder {
        let mut options = cx.widget.options.clone();
        options.remove("plasma_config");
        Placeholder {
            label,
            options: toml::to_string(&options).unwrap_or_default(),
        }
    }
}

impl Widget for Placeholder {
    fn view(&self, v: &ViewCx) -> Element<Msg> {
        let label = text(self.label.clone()).color(crate::theme::color(v.palette.text_inactive));
        let b = button(label).padding((8.0, 6.0)).on_press(v.msg(Toggle));
        let b = if v.popup_open {
            b.secondary()
        } else {
            b.ghost()
        };
        Element::new(container(b).center()).fill_height()
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut WidgetCx) {
        if msg.is::<Toggle>() {
            cx.toggle_popup();
        }
    }

    fn popup(&self, v: &ViewCx) -> Option<Element<Msg>> {
        let muted = crate::theme::color(v.palette.text_inactive);
        let body = if self.options.is_empty() {
            "(no options)".to_owned()
        } else {
            self.options.clone()
        };
        Some(
            col![
                text(self.label.clone()).bold(),
                text("Not written yet. Its config:").color(muted),
                text(body).size(12.0)
            ]
            .gap(6.0)
            .into(),
        )
    }

    fn popup_size(&self) -> (f32, f32) {
        (360.0, 220.0)
    }
}

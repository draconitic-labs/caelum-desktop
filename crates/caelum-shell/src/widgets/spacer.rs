//! `spacer`: empty space. With `expand` (the default) it takes the panel's
//! spare length, shared equally with other expanding spacers; without, it
//! is `length` logical pixels.

use crate::widget::{Context, Msg, ViewCx, Widget};
use serde::Deserialize;
use wisp::prelude::*;

#[derive(Deserialize)]
#[serde(default)]
struct Options {
    expand: bool,
    length: f32,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            expand: true,
            length: 16.0,
        }
    }
}

pub struct Spacer {
    options: Options,
}

pub fn new(cx: &Context) -> Box<dyn Widget> {
    Box::new(Spacer {
        options: cx.options(),
    })
}

impl Widget for Spacer {
    fn view(&self, v: &ViewCx) -> Element<Msg> {
        match (self.options.expand, v.horizontal()) {
            (true, _) => spacer(),
            (false, true) => gap(self.options.length)
                .width(self.options.length)
                .fill_height(),
            (false, false) => gap(self.options.length)
                .height(self.options.length)
                .fill_width(),
        }
    }

    fn expands(&self) -> bool {
        self.options.expand
    }
}

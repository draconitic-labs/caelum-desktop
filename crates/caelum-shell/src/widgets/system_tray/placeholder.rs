//! Stands in for a tray item that is not written yet (or a kind the tray
//! does not know): its Plasma icon and title, behind the expander arrow
//! (`Passive`), with a popup saying so.

use super::{Category, Icon, ItemView, Status, TrayItem};
use crate::widget::Msg;
use wisp::prelude::*;

pub struct Placeholder {
    title: String,
    icon: &'static str,
    category: Category,
}

impl Placeholder {
    pub fn new(title: &str, icon: &'static str, category: Category) -> Placeholder {
        Placeholder {
            title: title.to_owned(),
            icon,
            category,
        }
    }

    /// For a kind the tray does not know.
    pub fn unknown(kind: &str) -> Placeholder {
        Placeholder::new(&format!("{kind}?"), "dialog-question", Category::Unknown)
    }
}

impl TrayItem for Placeholder {
    fn title(&self) -> String {
        self.title.clone()
    }

    fn icon(&self) -> Icon {
        Icon::name(self.icon)
    }

    fn category(&self) -> Category {
        self.category
    }

    fn status(&self) -> Status {
        Status::Passive
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        let muted = crate::theme::color(v.palette.text_inactive);
        Some(
            Element::new(
                container(
                    col![
                        text(self.title.clone()).bold(),
                        text("Not written yet.").color(muted)
                    ]
                    .gap(6.0),
                )
                .center(),
            )
            .fill(),
        )
    }
}

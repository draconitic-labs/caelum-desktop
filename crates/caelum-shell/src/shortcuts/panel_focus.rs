//! Meta+Alt+P (`cycle_panel_focus`, Plasma's "Move keyboard focus between
//! panels", `ShellCorona::slotCyclePanelFocus`): the first press gives the
//! first panel the keyboard with its first widget focused; each further
//! press moves to the next panel, and after the last one the keyboard goes
//! back to the window that had it.
//!
//! Caelum's panels take no keyboard (wisp sets a layer surface's keyboard
//! mode once, and an on-demand panel would take the keyboard on every
//! click), so the shell holds the keyboard with an invisible full-screen
//! surface meanwhile and draws a focus ring on the panel: Left/Right or
//! Up/Down and Tab move it, Enter or Space opens the focused widget's
//! popup (which then has the keyboard), Escape or a click ends it, and the
//! compositor returns the keyboard to the active window.
//!
//! Inside a widget with several items (`Widget::focus_items`: a pager's
//! desktops, the tray's icons) the keys move through the items, as Tab
//! moves through Plasma's `activeFocusOnTab` items, and Enter or Space
//! acts on the focused one as a click does.

use super::ShortcutsMsg;
use crate::popup::catcher_options;
use crate::widget::Msg;
use wisp::prelude::*;
use wisp::{Ctx, WindowId};

#[derive(Clone, Debug, PartialEq)]
pub enum FocusMsg {
    End,
    /// Open this slot's popup (the shell does it).
    Activate(usize),
    /// The ring moved.
    Moved,
    /// Act on this item of this slot (`Widget::focus_activate`).
    ActivateItem(usize, usize),
}

/// What the shell should do after a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusOp {
    /// Redraw the ring (the focused slot moved).
    Moved,
    /// Open the popup of this slot.
    Activate(usize),
    /// Act on this item of this slot.
    ActivateItem(usize, usize),
    End,
}

struct Focus {
    catcher: WindowId,
    panel: usize,
    /// The panel's slots, in order, and the focused one's place among them.
    slots: Vec<usize>,
    at: usize,
    /// The focused item inside the focused slot's widget.
    item: usize,
}

#[derive(Default)]
pub struct PanelFocus {
    focus: Option<Focus>,
}

impl PanelFocus {
    /// The focused slot, for the ring.
    pub fn slot(&self) -> Option<usize> {
        self.focus.as_ref().and_then(|f| f.slots.get(f.at).copied())
    }

    /// The focused item of `slot`'s widget, if the ring is in it.
    pub fn item(&self, slot: usize) -> Option<usize> {
        let f = self.focus.as_ref()?;
        (f.slots.get(f.at) == Some(&slot)).then_some(f.item)
    }

    pub fn window(&self) -> Option<WindowId> {
        self.focus.as_ref().map(|f| f.catcher)
    }

    /// Meta+Alt+P: focus the first panel (with widgets), the next one, or
    /// none after the last. `panels[i]` lists panel `i`'s shown slots.
    pub fn cycle(&mut self, panels: &[(Option<String>, Vec<usize>)], cx: &mut Ctx<Msg>) {
        let next = match &self.focus {
            None => 0,
            Some(f) => f.panel + 1,
        };
        self.end(cx);
        let Some((i, (output, slots))) = panels
            .iter()
            .enumerate()
            .skip(next)
            .find(|(_, (_, s))| !s.is_empty())
        else {
            return;
        };
        let mut opts = catcher_options(output.as_deref());
        if let SurfaceRole::Layer(l) = &mut opts.role {
            l.keyboard = KeyboardMode::Exclusive;
            l.namespace = "caelum-panel-focus".into();
        }
        let catcher = cx.open_window(opts);
        self.focus = Some(Focus {
            catcher,
            panel: i,
            slots: slots.clone(),
            at: 0,
            item: 0,
        });
    }

    pub fn end(&mut self, cx: &mut Ctx<Msg>) {
        if let Some(f) = self.focus.take() {
            cx.close_window(f.catcher);
        }
    }

    /// The compositor closed the surface.
    pub fn closed(&mut self, id: WindowId) {
        if self.window() == Some(id) {
            self.focus = None;
        }
    }

    /// A key on the focus surface; `items(slot)` is that slot's widget's
    /// `focus_items`.
    pub fn key(
        &mut self,
        window: WindowId,
        key: &KeyEvent,
        items: impl Fn(usize) -> usize,
    ) -> Option<FocusOp> {
        let f = self.focus.as_mut().filter(|f| f.catcher == window)?;
        let n = f.slots.len().max(1);
        let count = |f: &Focus| f.slots.get(f.at).map_or(1, |&s| items(s).max(1));
        f.item = f.item.min(count(f) - 1);
        let back = key.mods.shift;
        let forward = match &key.key {
            Key::Escape => return Some(FocusOp::End),
            Key::Right | Key::Down => true,
            Key::Tab => !back,
            Key::Left | Key::Up => false,
            Key::Enter | Key::Space => {
                let slot = *f.slots.get(f.at)?;
                return Some(if count(f) > 1 {
                    FocusOp::ActivateItem(slot, f.item)
                } else {
                    FocusOp::Activate(slot)
                });
            }
            _ => return None,
        };
        if forward {
            if f.item + 1 < count(f) {
                f.item += 1;
            } else {
                f.at = (f.at + 1) % n;
                f.item = 0;
            }
        } else if f.item > 0 {
            f.item -= 1;
        } else {
            f.at = (f.at + n - 1) % n;
            f.item = count(f) - 1;
        }
        Some(FocusOp::Moved)
    }

    /// The invisible surface: a click on it ends the focus.
    pub fn view(&self, window: WindowId) -> Option<Element<Msg>> {
        (self.window() == Some(window)).then(|| {
            button("")
                .ghost()
                .on_press(Msg::Shortcuts(ShortcutsMsg::Focus(FocusMsg::End)))
                .fill()
        })
    }
}

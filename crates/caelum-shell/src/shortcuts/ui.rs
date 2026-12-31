//! Two small wisp widgets for the shortcuts' overlays: [`Place`] puts
//! children at fixed rectangles, and [`Pointer`] reports the presses,
//! drags and releases its children leave unhandled, in its own
//! coordinates.

use crate::widget::Msg;
use wisp::event::{Event, MouseButton, PointerKind};
use wisp::prelude::*;
use wisp::ui::{Constraints, EventCx, LayoutCx, Widget as WispWidget};

/// Children at fixed rectangles (x, y, w, h) of its area; the area is
/// all the space it is given.
pub struct Place {
    children: Vec<Element<Msg>>,
    rects: Vec<[f32; 4]>,
}

impl Place {
    pub fn new(items: Vec<([f32; 4], Element<Msg>)>) -> Place {
        let (rects, children) = items.into_iter().unzip();
        Place { children, rects }
    }
}

impl WispWidget<Msg> for Place {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        for (c, r) in self.children.iter_mut().zip(&self.rects) {
            c.layout(
                cx,
                Constraints::tight(Size::new(r[2].max(0.0), r[3].max(0.0))),
            );
            c.set_pos(Point::new(r[0], r[1]));
        }
        bc.max
    }
    fn children(&self) -> &[Element<Msg>] {
        &self.children
    }
    fn children_mut(&mut self) -> &mut [Element<Msg>] {
        &mut self.children
    }
}

/// What happened to the pointer, at a position in the widget.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    Press(f32, f32),
    Drag(f32, f32),
    Release(f32, f32),
}

/// Reports left-button gestures its child did not handle.
pub struct Pointer {
    child: [Element<Msg>; 1],
    to_msg: fn(Gesture) -> Msg,
}

impl Pointer {
    pub fn new(child: impl Into<Element<Msg>>, to_msg: fn(Gesture) -> Msg) -> Pointer {
        Pointer {
            child: [child.into()],
            to_msg,
        }
    }
}

impl WispWidget<Msg> for Pointer {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        s
    }
    fn event(&mut self, cx: &mut EventCx<Msg>, ev: &Event, _size: Size) -> bool {
        let Event::Pointer(p) = ev else { return false };
        let (x, y) = (p.pos.x, p.pos.y);
        match p.kind {
            PointerKind::Down(MouseButton::Left) => {
                cx.capture_pointer();
                cx.emit((self.to_msg)(Gesture::Press(x, y)));
                true
            }
            PointerKind::Move if cx.has_capture() => {
                cx.emit((self.to_msg)(Gesture::Drag(x, y)));
                true
            }
            PointerKind::Up(MouseButton::Left) if cx.has_capture() => {
                cx.emit((self.to_msg)(Gesture::Release(x, y)));
                true
            }
            _ => false,
        }
    }
    fn children(&self) -> &[Element<Msg>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<Msg>] {
        &mut self.child
    }
}

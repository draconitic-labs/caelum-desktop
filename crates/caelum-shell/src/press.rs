//! The middle and right buttons over a panel item: wisp's button answers
//! the left one only and lets the others pass up to its ancestors, so this
//! wrapper takes them (Plasma's `MouseArea { acceptedButtons:
//! Qt.MiddleButton }` and an applet's context menu). [`Pressable`] is the
//! left button over a whole row.

use wisp::event::{Cursor, Event, Key, MouseButton, PointerKind};
use wisp::ui::access::{Access, AccessAction, Role};
use wisp::ui::{AccessCx, Constraints, Element, EventCx, LayoutCx, PaintCx, Widget};
use wisp::{Point, Radii, Rect, Size};

/// Content at its full size with a press anywhere on it sending `msg`. A
/// button sizes its content loosely, and one laid over it with `fill` has
/// no height in a scroll, where there is none to fill.
pub struct Pressable<M> {
    child: [Element<M>; 1],
    msg: M,
}

impl<M: Clone + 'static> Pressable<M> {
    /// Wraps `child`, taking its width and height.
    pub fn wrap(child: Element<M>, msg: M) -> Element<M> {
        let (w, h) = (child.width, child.height);
        Element::new(Pressable {
            child: [child],
            msg,
        })
        .width(w)
        .height(h)
    }
}

impl<M: Clone + 'static> Widget<M> for Pressable<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout_fill(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        s
    }
    fn paint(&self, cx: &mut PaintCx, size: Size) {
        let r = Rect::from_origin_size(Point::ZERO, size);
        let radius = Radii::all(cx.theme.radius);
        let alpha = match (cx.is_active(), cx.is_hovered()) {
            (true, _) => 0.14,
            (_, true) => 0.07,
            _ => 0.0,
        };
        cx.painter.fill(r, radius, cx.theme.text.with_alpha(alpha));
        if cx.is_focused() {
            cx.painter.border(r, radius, 2.0, cx.theme.focus);
        }
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, size: Size) -> bool {
        match ev {
            Event::Pointer(p) => match p.kind {
                PointerKind::Down(MouseButton::Left) => {
                    cx.capture_pointer();
                    cx.request_paint();
                    true
                }
                PointerKind::Up(MouseButton::Left) if cx.has_capture() => {
                    if Rect::from_origin_size(Point::ZERO, size).contains(p.pos) {
                        cx.emit(self.msg.clone());
                    }
                    cx.request_paint();
                    true
                }
                _ => false,
            },
            Event::Key(k) if k.key == Key::Enter || k.key == Key::Space => {
                cx.emit(self.msg.clone());
                true
            }
            Event::Access(AccessAction::Click) => {
                cx.emit(self.msg.clone());
                true
            }
            _ => false,
        }
    }
    fn access(&self, _cx: &AccessCx) -> Access {
        Access::new(Role::Button)
    }
    fn children(&self) -> &[Element<M>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
    fn focusable(&self) -> bool {
        true
    }
    fn cursor(&self) -> Option<Cursor> {
        Some(Cursor::Pointer)
    }
}

pub struct OtherButtons<M> {
    child: [Element<M>; 1],
    middle: Option<M>,
    right: Option<M>,
}

impl<M: Clone + 'static> OtherButtons<M> {
    /// Wraps `child`, taking its width and height.
    pub fn wrap(child: Element<M>, middle: Option<M>, right: Option<M>) -> Element<M> {
        let (w, h) = (child.width, child.height);
        Element::new(OtherButtons {
            child: [child],
            middle,
            right,
        })
        .width(w)
        .height(h)
    }
}

impl<M: Clone + 'static> Widget<M> for OtherButtons<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        s
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, _size: Size) -> bool {
        let Event::Pointer(p) = ev else { return false };
        let msg = match p.kind {
            PointerKind::Down(MouseButton::Middle) => self.middle.clone(),
            PointerKind::Down(MouseButton::Right) => self.right.clone(),
            _ => None,
        };
        match msg {
            Some(m) => {
                cx.emit(m);
                true
            }
            None => false,
        }
    }
    fn children(&self) -> &[Element<M>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

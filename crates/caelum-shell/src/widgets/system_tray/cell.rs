//! One tray cell: an icon-sized pointer target that tells the left, middle
//! and right buttons and the wheel apart (wisp's button knows only the
//! left one), with Plasma's hover and active highlights.

use wisp::event::{Event, MouseButton, PointerKind};
use wisp::ui::{Constraints, Element, EventCx, LayoutCx, PaintCx, Widget};
use wisp::{Color, Point, Radii, Rect, Size};

/// What a press on a cell means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    Left,
    Middle,
    Right,
}

type WheelFn<M> = Box<dyn Fn(f32, f32) -> M>;

pub struct Cell<M> {
    child: [Element<M>; 1],
    on_press: Option<Box<dyn Fn(Press) -> M>>,
    on_wheel: Option<WheelFn<M>>,
    active: bool,
    highlight: Color,
    radius: f32,
    plain: bool,
}

impl<M: 'static> Cell<M> {
    pub fn new(child: impl Into<Element<M>>) -> Cell<M> {
        Cell {
            child: [child.into()],
            on_press: None,
            on_wheel: None,
            active: false,
            highlight: Color::WHITE,
            radius: 4.0,
            plain: false,
        }
    }

    pub fn on_press(mut self, f: impl Fn(Press) -> M + 'static) -> Self {
        self.on_press = Some(Box::new(f));
        self
    }

    /// `f(dx, dy)` in logical pixels, as wisp reports the wheel.
    pub fn on_wheel(mut self, f: impl Fn(f32, f32) -> M + 'static) -> Self {
        self.on_wheel = Some(Box::new(f));
        self
    }

    /// Drawn highlighted (its popup is open).
    pub fn active(mut self, a: bool) -> Self {
        self.active = a;
        self
    }

    /// The highlight colour (the text colour; drawn translucent).
    pub fn highlight(mut self, c: Color, radius: f32) -> Self {
        self.highlight = c;
        self.radius = radius;
        self
    }

    /// No hover or active highlight (a clickable card body).
    pub fn plain(mut self) -> Self {
        self.plain = true;
        self
    }

    pub fn el(self) -> Element<M> {
        Element::new(self)
    }
}

fn inside(p: Point, s: Size) -> bool {
    p.x >= 0.0 && p.y >= 0.0 && p.x < s.w && p.y < s.h
}

/// Which button is down, kept in the widget's state between press and
/// release.
#[derive(Default)]
struct Held(Option<MouseButton>);

impl<M: 'static> Widget<M> for Cell<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let loose = Constraints {
            min: Size::ZERO,
            max: bc.max,
        };
        // A child that fills (a list row) takes the width; others centre.
        let s = self.child[0].layout_fill(cx, loose);
        let size = bc.constrain(s);
        self.child[0].set_pos(Point::new(
            ((size.w - s.w) / 2.0).round(),
            ((size.h - s.h) / 2.0).round(),
        ));
        size
    }

    fn paint(&self, cx: &mut PaintCx, size: Size) {
        if self.plain {
            return;
        }
        let alpha = if self.active {
            0.18
        } else if cx.is_hovered() {
            0.10
        } else {
            return;
        };
        let r = Rect::from_origin_size(Point::ZERO, size);
        cx.painter
            .fill(r, Radii::all(self.radius), self.highlight.with_alpha(alpha));
    }

    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, size: Size) -> bool {
        let Event::Pointer(p) = ev else { return false };
        match p.kind {
            PointerKind::Down(
                b @ (MouseButton::Left | MouseButton::Middle | MouseButton::Right),
            ) => {
                cx.state::<Held>().0 = Some(b);
                cx.capture_pointer();
                cx.request_paint();
                true
            }
            PointerKind::Up(b) if cx.state::<Held>().0 == Some(b) => {
                cx.state::<Held>().0 = None;
                if inside(p.pos, size)
                    && let Some(f) = &self.on_press
                {
                    let press = match b {
                        MouseButton::Middle => Press::Middle,
                        MouseButton::Right => Press::Right,
                        _ => Press::Left,
                    };
                    cx.emit(f(press));
                }
                cx.request_paint();
                true
            }
            PointerKind::Wheel { dx, dy } => match &self.on_wheel {
                Some(f) => {
                    cx.emit(f(dx, dy));
                    true
                }
                None => false,
            },
            PointerKind::Move | PointerKind::Leave => {
                cx.request_paint();
                false
            }
            _ => false,
        }
    }

    fn children(&self) -> &[Element<M>] {
        &self.child
    }

    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

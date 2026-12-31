//! Three small wisp widgets the launcher needs:
//!
//! - [`SearchField`]: a text input that keeps the keyboard focus while the
//!   popup is open (type to search at once, as in Kickoff) and turns the
//!   navigation keys into launcher messages.
//! - [`RowList`]: a virtual list (only the rows on screen are built) whose
//!   owner can scroll a row into view and reset the scroll for new content.
//! - [`OnRightClick`]: emits a message on a right click.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;
use wisp::event::{Cursor, Event, ImeState, Key, KeyEvent, MouseButton, PointerKind};
use wisp::geom::{Point, Radii, Rect, Size};
use wisp::ui::widgets::TextInput;
use wisp::ui::widgets::text_input::EditState;
use wisp::ui::{AccessCx, Constraints, Element, EventCx, LayoutCx, PaintCx, Widget};

/// A key the launcher handles itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Escape,
    Tab,
    BackTab,
    Menu,
}

const GRAB: u64 = 0x6772_6162;

pub struct SearchField<M> {
    input: TextInput<M>,
    on_nav: Box<dyn Fn(Nav) -> M>,
    /// How much text there is; Left/Right/Home/End belong to it then.
    text_len: usize,
    /// Set when text came from elsewhere (typed on the desktop, or the
    /// clipboard's): the caret goes after it.
    given: Rc<Cell<bool>>,
}

impl<M: 'static> SearchField<M> {
    pub fn new(
        input: TextInput<M>,
        text_len: usize,
        given: Rc<Cell<bool>>,
        on_nav: impl Fn(Nav) -> M + 'static,
    ) -> Self {
        SearchField {
            input,
            on_nav: Box::new(on_nav),
            text_len,
            given,
        }
    }

    fn nav(&self, k: &KeyEvent) -> Option<Nav> {
        let m = k.mods;
        Some(match k.key {
            Key::Up => Nav::Up,
            Key::Down => Nav::Down,
            Key::PageUp => Nav::PageUp,
            Key::PageDown => Nav::PageDown,
            Key::Enter => Nav::Enter,
            Key::Escape => Nav::Escape,
            Key::Tab if m.shift => Nav::BackTab,
            Key::Tab => Nav::Tab,
            Key::Menu => Nav::Menu,
            Key::F(10) if m.shift => Nav::Menu,
            Key::Left if self.text_len == 0 => Nav::Left,
            Key::Right if self.text_len == 0 => Nav::Right,
            Key::Home if self.text_len == 0 => Nav::Home,
            Key::End if self.text_len == 0 => Nav::End,
            _ => return None,
        })
    }
}

impl<M: 'static> Widget<M> for SearchField<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        // Here, where the text is the new one and no key has come since.
        if self.given.take() {
            let edit = cx.state::<EditState>();
            (edit.cursor, edit.anchor) = (self.text_len, self.text_len);
        }
        self.input.layout(cx, bc)
    }
    fn paint(&self, cx: &mut PaintCx, size: Size) {
        self.input.paint(cx, size);
        if !cx.is_focused() {
            // Take the focus right after the first frame, and back after a
            // click elsewhere in the popup.
            cx.request_timer(Duration::ZERO, GRAB);
        }
    }
    fn paint_over(&self, cx: &mut PaintCx, size: Size) {
        self.input.paint_over(cx, size);
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, size: Size) -> bool {
        match ev {
            Event::Timer(GRAB) => {
                cx.request_focus();
                cx.request_paint();
                true
            }
            Event::Key(k) => match self.nav(k) {
                Some(n) => {
                    cx.emit((self.on_nav)(n));
                    true
                }
                None => self.input.event(cx, ev, size),
            },
            _ => self.input.event(cx, ev, size),
        }
    }
    fn focusable(&self) -> bool {
        true
    }
    fn cursor(&self) -> Option<Cursor> {
        self.input.cursor()
    }
    fn access(&self, cx: &AccessCx) -> wisp::ui::access::Access {
        self.input.access(cx)
    }
    fn ime(&self, cx: &AccessCx) -> Option<ImeState> {
        self.input.ime(cx)
    }
}

/// Scroll state, kept by wisp across rebuilds.
#[derive(Default)]
struct ListState {
    offset: f32,
    content: f32,
    viewport: f32,
    epoch: u64,
    revealed: Option<(u64, usize)>,
}

pub struct RowList<M> {
    /// Each row's top, then the content height (`len + 1` entries).
    tops: Vec<f32>,
    build: Box<dyn Fn(usize) -> Element<M>>,
    rows: Vec<Element<M>>,
    epoch: u64,
    reveal: Option<(u64, usize)>,
    bar: wisp::Color,
}

impl<M> RowList<M> {
    /// `len` rows of `row_h` pixels, built by `build` when on screen.
    /// A new `epoch` (new content) scrolls back to the top; a new
    /// `reveal` `(serial, row)` scrolls that row into view once.
    pub fn new(
        len: usize,
        row_h: f32,
        epoch: u64,
        reveal: Option<(u64, usize)>,
        bar: wisp::Color,
        build: impl Fn(usize) -> Element<M> + 'static,
    ) -> Self {
        let row_h = row_h.max(1.0);
        RowList {
            tops: (0..=len).map(|i| i as f32 * row_h).collect(),
            build: Box::new(build),
            rows: Vec::new(),
            epoch,
            reveal,
            bar,
        }
    }

    /// Rows of these heights instead (a multiline match is taller).
    pub fn heights(mut self, heights: impl IntoIterator<Item = f32>) -> Self {
        let mut y = 0.0;
        self.tops = std::iter::once(0.0)
            .chain(heights.into_iter().map(|h| {
                y += h.max(1.0);
                y
            }))
            .collect();
        self
    }
}

impl<M> Widget<M> for RowList<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let tops = &self.tops;
        let len = tops.len() - 1;
        let content = tops[len];
        let h = if bc.max.h.is_finite() {
            bc.max.h
        } else {
            content
        };
        let w = if bc.max.w.is_finite() {
            bc.max.w
        } else {
            300.0
        };
        let size = bc.constrain(Size::new(w, h));
        let offset = {
            let st = cx.state::<ListState>();
            if st.epoch != self.epoch {
                st.epoch = self.epoch;
                st.offset = 0.0;
            }
            st.content = content;
            st.viewport = size.h;
            if self.reveal != st.revealed {
                st.revealed = self.reveal;
                if let Some((_, i)) = self.reveal.filter(|&(_, i)| i < len) {
                    let (top, bottom) = (tops[i], tops[i + 1]);
                    if top < st.offset {
                        st.offset = top;
                    } else if bottom > st.offset + size.h {
                        st.offset = bottom - size.h;
                    }
                }
            }
            st.offset = st.offset.clamp(0.0, (content - size.h).max(0.0));
            st.offset
        };
        // The rows from the one holding the top edge to the last that
        // starts above the bottom edge.
        let first = tops.partition_point(|&t| t <= offset).saturating_sub(1);
        let last = tops.partition_point(|&t| t < offset + size.h).min(len);
        self.rows.clear();
        let row_w = (size.w - 6.0).max(0.0);
        for i in first..last {
            let mut row = (self.build)(i);
            cx.adopt(&mut row, i);
            let h = self.tops[i + 1] - self.tops[i];
            row.layout_fill(cx, Constraints::tight(Size::new(row_w, h)));
            row.set_pos(Point::new(0.0, self.tops[i] - offset));
            self.rows.push(row);
        }
        size
    }
    fn paint_over(&self, cx: &mut PaintCx, size: Size) {
        let Some(st) = cx.state::<ListState>() else {
            return;
        };
        if st.content <= st.viewport + 0.5 || st.viewport <= 0.0 {
            return;
        }
        let h = (st.viewport * st.viewport / st.content).max(24.0);
        let y = (st.viewport - h) * st.offset / (st.content - st.viewport).max(1.0);
        let r = Rect::new(size.w - 4.0, y + 2.0, 3.0, (h - 4.0).max(8.0));
        cx.painter.fill(r, Radii::all(1.5), self.bar);
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, _size: Size) -> bool {
        let Event::Pointer(p) = ev else { return false };
        let PointerKind::Wheel { dy, .. } = p.kind else {
            return false;
        };
        let st = cx.state::<ListState>();
        let before = st.offset;
        st.offset = (st.offset + dy).clamp(0.0, (st.content - st.viewport).max(0.0));
        let moved = st.offset != before;
        if moved {
            cx.request_layout();
        }
        moved
    }
    fn access(&self, _cx: &AccessCx) -> wisp::ui::access::Access {
        wisp::ui::access::Access::new(wisp::ui::access::Role::List)
    }
    fn children(&self) -> &[Element<M>] {
        &self.rows
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.rows
    }
    fn clips(&self) -> bool {
        true
    }
}

pub struct OnRightClick<M> {
    child: [Element<M>; 1],
    msg: M,
}

impl<M: Clone + 'static> OnRightClick<M> {
    pub fn wrap(child: Element<M>, msg: M) -> Element<M> {
        let (w, h) = (child.width, child.height);
        Element::new(OnRightClick {
            child: [child],
            msg,
        })
        .width(w)
        .height(h)
    }
}

impl<M: Clone> Widget<M> for OnRightClick<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = self.child[0].layout(cx, bc);
        self.child[0].set_pos(Point::ZERO);
        s
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, _size: Size) -> bool {
        if let Event::Pointer(p) = ev
            && p.kind == PointerKind::Down(MouseButton::Right)
        {
            cx.emit(self.msg.clone());
            return true;
        }
        false
    }
    fn children(&self) -> &[Element<M>] {
        &self.child
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }
}

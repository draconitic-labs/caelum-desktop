//! The icons layer's widget: the whole grid in one widget, painted from
//! images made once (an icon with its shadow, a label with its shadow) and
//! kept while used. Pointer state lives in the widget (hover, a press, the
//! rubber band, a drag), so moving the pointer repaints only what changed
//! and sends the shell a message only when the selection or a cell does.

use super::IconsMsg;
use super::grid::{self, Grid, SPACING, TEXT_LINES};
use super::model::Entry;
use super::shadow::{self, ICON, LABEL, LabelLook};
use super::wrap;
use crate::widget::Msg;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use wisp::event::{Event, MouseButton, PointerKind};
use wisp::prelude::*;
use wisp::render::Renderer;
use wisp::text::{TextLayout, TextStyle};
use wisp::ui::{Constraints, EventCx, LayoutCx, PaintCx, Widget as WispWidget};

/// Pointer travel that turns a press into a drag or a rubber band
/// (Qt's default `startDragDistance`).
const DRAG_DISTANCE: f32 = 10.0;
/// The theme's `widgets/viewitem` centre opacities for hover, selected and
/// both, over its `ButtonFocus` colour.
const HOVER: f32 = 0.3;
const SELECTED: f32 = 0.8;
const BOTH: f32 = 1.0;
const FRAME_RADIUS: f32 = 3.0;

/// What the shell shows: rebuilt cheaply on every view (all `Rc`s).
pub struct Scene {
    pub entries: Arc<Vec<Entry>>,
    pub positions: Rc<BTreeMap<String, [u32; 2]>>,
    pub selected: Rc<HashSet<String>>,
    pub icon_size: u32,
    pub font_px: f32,
    pub highlight: Color,
    pub banner: Option<String>,
    /// The item being renamed and the text typed so far.
    pub renaming: Option<(String, String)>,
    /// Whether its field has taken the keyboard.
    pub grabbed: Rc<Cell<bool>>,
}

/// Images kept between frames.
#[derive(Default)]
pub struct Art {
    renderer: Renderer,
    labels: HashMap<LabelKey, Label>,
    used: HashSet<LabelKey>,
    /// Icon name → the theme's image and the image with its shadow.
    icons: HashMap<String, (Image, Image)>,
    /// Images made since the counter was last read (for measurements).
    pub made: Cell<u32>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct LabelKey {
    text: String,
    width: u32,
    scale: u32,
    font: u32,
}

#[derive(Clone)]
struct Label {
    image: Image,
    /// Logical height of the lines (without the shadow's padding).
    height: f32,
}

impl Art {
    fn label(
        &mut self,
        fonts: &mut wisp::text::Fonts,
        text: &str,
        box_w: f32,
        style: &TextStyle,
        line_h: f32,
        scale: f32,
    ) -> Label {
        let key = LabelKey {
            text: text.to_owned(),
            width: box_w.to_bits(),
            scale: scale.to_bits(),
            font: style.size.to_bits(),
        };
        if let Some(l) = self.labels.get(&key) {
            self.used.insert(key);
            return l.clone();
        }
        let lines = wrap::lines(text, box_w, TEXT_LINES as usize, &mut |s| {
            fonts.measure(s, style, None).w
        });
        let look = LabelLook {
            style,
            box_w,
            line_h,
            scale,
            opacity: 1.0,
        };
        let image = shadow::label_image(&mut self.renderer, fonts, &lines, &look);
        self.made.set(self.made.get() + 1);
        let label = Label {
            image,
            height: line_h * lines.len().max(1) as f32,
        };
        self.labels.insert(key.clone(), label.clone());
        self.used.insert(key);
        label
    }

    /// The icon with its shadow once the theme's image is loaded; `None`
    /// while it loads (the shell redraws when it is ready).
    fn icon(&mut self, name: &str, size: u32) -> Option<Image> {
        let base = match crate::icons::poll(name, size) {
            Poll::Ready(Some(img)) => img,
            Poll::Ready(None) => match crate::icons::poll("unknown", size) {
                Poll::Ready(Some(img)) => img,
                _ => return None,
            },
            Poll::Pending => return None,
        };
        if let Some((b, s)) = self.icons.get(name)
            && *b == base
        {
            return Some(s.clone());
        }
        let density = base.width() as f32 / size.max(1) as f32;
        let shadowed = shadow::icon_image(&base, density, 1.0);
        self.made.set(self.made.get() + 1);
        self.icons.insert(name.to_owned(), (base, shadowed.clone()));
        Some(shadowed)
    }

    /// Forgets labels the last layout did not use.
    fn sweep(&mut self) {
        let used = std::mem::take(&mut self.used);
        self.labels.retain(|k, _| used.contains(k));
    }
}

struct Placed {
    index: usize,
    cell: (u32, u32),
    icon: Option<Image>,
    label: Label,
}

/// The pointer's state, kept by wisp between frames.
#[derive(Default)]
struct PointerState {
    hover: Option<usize>,
    press: Option<Press>,
    at: Point,
}

struct Press {
    from: Point,
    hit: Option<usize>,
    ctrl: bool,
    shift: bool,
    moved: bool,
    band: Vec<String>,
}

impl PointerState {
    fn drag(&self) -> Option<Point> {
        let p = self.press.as_ref().filter(|p| p.moved && p.hit.is_some())?;
        Some(Point::new(self.at.x - p.from.x, self.at.y - p.from.y))
    }
    fn band(&self) -> Option<Rect> {
        let p = self.press.as_ref().filter(|p| p.moved && p.hit.is_none())?;
        Some(span(p.from, self.at))
    }
}

fn span(a: Point, b: Point) -> Rect {
    Rect::new(
        a.x.min(b.x),
        a.y.min(b.y),
        (a.x - b.x).abs(),
        (a.y - b.y).abs(),
    )
}

fn rect([x, y, w, h]: [f32; 4]) -> Rect {
    Rect::new(x, y, w, h)
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// Sends the pointer to the wallpaper: `x` and `y` in 0..1, and a click.
pub type PointerSink = Rc<dyn Fn(f64, f64, bool)>;

pub struct IconGrid {
    scene: Rc<Scene>,
    art: Rc<RefCell<Art>>,
    /// The size the grid was laid out at, for the shell's keyboard moves,
    /// drops and menus.
    size_out: Rc<Cell<Size>>,
    pointer: Option<PointerSink>,
    grid: Option<Grid>,
    items: Vec<Placed>,
    banner: Option<TextLayout>,
    editor: Vec<Element<Msg>>,
}

impl IconGrid {
    pub fn new(
        scene: Rc<Scene>,
        art: Rc<RefCell<Art>>,
        size_out: Rc<Cell<Size>>,
        pointer: Option<PointerSink>,
    ) -> IconGrid {
        let editor = match &scene.renaming {
            Some((name, text)) => vec![Element::new(Grab {
                grabbed: scene.grabbed.clone(),
                select: stem(text, scene.entries.iter().any(|e| e.name == *name && e.dir)),
                input: text_input(text.clone())
                    .on_input(|t| Msg::Icons(IconsMsg::RenameText(t)))
                    .on_submit(|| Msg::Icons(IconsMsg::RenameCommit)),
            })],
            None => Vec::new(),
        };
        IconGrid {
            scene,
            art,
            size_out,
            pointer,
            grid: None,
            items: Vec::new(),
            banner: None,
            editor,
        }
    }

    fn hit(&self, p: Point) -> Option<usize> {
        let g = self.grid.as_ref()?;
        self.items
            .iter()
            .position(|it| rect(g.frame_rect(it.cell, it.label.height)).contains(p))
    }

    fn name(&self, item: usize) -> String {
        self.scene.entries[self.items[item].index].name.clone()
    }

    fn selected(&self, item: usize) -> bool {
        self.scene
            .selected
            .contains(&self.scene.entries[self.items[item].index].name)
    }

    fn banded(&self, band: Rect) -> Vec<String> {
        let Some(g) = self.grid.as_ref() else {
            return Vec::new();
        };
        let mut names: Vec<String> = (0..self.items.len())
            .filter(|&i| {
                overlaps(
                    band,
                    rect(g.frame_rect(self.items[i].cell, self.items[i].label.height)),
                )
            })
            .map(|i| self.name(i))
            .collect();
        names.sort();
        names
    }

    fn forward(&self, p: Point, size: Size, click: bool) {
        if let Some(f) = &self.pointer
            && size.w > 0.0
            && size.h > 0.0
        {
            f(
                (p.x / size.w).clamp(0.0, 1.0) as f64,
                (p.y / size.h).clamp(0.0, 1.0) as f64,
                click,
            );
        }
    }
}

impl WispWidget<Msg> for IconGrid {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let size = bc.constrain(Size::new(
            if bc.max.w.is_finite() {
                bc.max.w
            } else {
                1920.0
            },
            if bc.max.h.is_finite() {
                bc.max.h
            } else {
                1080.0
            },
        ));
        self.size_out.set(size);
        let s = &*self.scene;
        let g = Grid::new(s.icon_size, size.w as u32, size.h as u32);
        self.grid = Some(g);
        let names: Vec<&str> = s.entries.iter().map(|e| e.name.as_str()).collect();
        let cells = grid::place(&g, &names, &s.positions);
        let style = TextStyle {
            size: s.font_px,
            line_height: 1.0,
            ..Default::default()
        };
        let line_h = cx.fonts.measure("Ag", &style, None).h.ceil();
        let mut art = self.art.borrow_mut();
        self.items.clear();
        for (index, (e, cell)) in s.entries.iter().zip(cells).enumerate() {
            let Some(cell) = cell else { continue };
            let label = art.label(
                cx.fonts,
                &e.label,
                g.label_width(),
                &style,
                line_h,
                cx.scale,
            );
            let icon = art.icon(&e.icon, s.icon_size);
            self.items.push(Placed {
                index,
                cell,
                icon,
                label,
            });
        }
        art.sweep();
        drop(art);
        self.banner = s.banner.as_deref().map(|b| {
            cx.fonts.layout(
                b,
                &TextStyle {
                    size: s.font_px,
                    ..Default::default()
                },
                Some(size.w * 0.6),
            )
        });
        if let (Some(editor), Some((name, _))) = (self.editor.first_mut(), &s.renaming) {
            let cell = self
                .items
                .iter()
                .find(|it| &s.entries[it.index].name == name)
                .map_or((0, 0), |it| it.cell);
            let [x, y, _, _] = g.label_rect(cell, line_h);
            let w = g.cell_w - 2.0 * SPACING;
            editor.layout(
                cx,
                Constraints {
                    min: Size::new(w, 0.0),
                    max: Size::new(w, size.h),
                },
            );
            editor.set_pos(Point::new(x - SPACING / 2.0, y - 4.0));
        }
        size
    }

    fn paint(&self, cx: &mut PaintCx, size: Size) {
        let Some(g) = self.grid.as_ref() else { return };
        let s = &*self.scene;
        let st = cx.state::<PointerState>();
        let hover = st.and_then(|p| p.hover);
        let drag = st.and_then(PointerState::drag);
        let band = st.and_then(PointerState::band);
        let renaming = s.renaming.as_ref().map(|(n, _)| n.as_str());
        let ipad = ICON.pad();
        let lpad = LABEL.pad();
        for (i, it) in self.items.iter().enumerate() {
            let e = &s.entries[it.index];
            let selected = s.selected.contains(&e.name);
            let d = drag.filter(|_| selected).unwrap_or(Point::ZERO);
            let hovered = hover == Some(i) && drag.is_none();
            let alpha = match (hovered, selected) {
                (true, true) => BOTH,
                (false, true) => SELECTED,
                (true, false) => HOVER,
                (false, false) => 0.0,
            };
            let [fx, fy, fw, fh] = g.frame_rect(it.cell, it.label.height);
            if alpha > 0.0 {
                cx.painter.fill(
                    Rect::new(fx + d.x, fy + d.y, fw, fh),
                    Radii::from(FRAME_RADIUS),
                    s.highlight.with_alpha(alpha),
                );
            }
            if let Some(img) = &it.icon {
                let [x, y, w, h] = g.icon_rect(it.cell);
                cx.painter.image(
                    img,
                    Rect::new(
                        x - ipad + d.x,
                        y - ipad + d.y,
                        w + 2.0 * ipad,
                        h + 2.0 * ipad,
                    ),
                    Radii::ZERO,
                    1.0,
                );
            }
            if renaming != Some(e.name.as_str()) {
                let [x, y, w, h] = g.label_rect(it.cell, it.label.height);
                cx.painter.image(
                    &it.label.image,
                    Rect::new(
                        x - lpad + d.x,
                        y - lpad + d.y,
                        w + 2.0 * lpad,
                        h + 2.0 * lpad,
                    ),
                    Radii::ZERO,
                    1.0,
                );
            }
        }
        if let Some(b) = band {
            cx.painter
                .fill(b, Radii::ZERO, s.highlight.with_alpha(0.25));
            cx.painter.border(b, Radii::ZERO, 1.0, s.highlight);
        }
        if let Some(t) = &self.banner {
            let pad = 10.0;
            let r = Rect::new(
                ((size.w - t.size.w) / 2.0 - pad).round(),
                16.0,
                t.size.w + 2.0 * pad,
                t.size.h + 2.0 * pad,
            );
            cx.painter
                .fill(r, Radii::from(6.0), Color::rgba(0, 0, 0, 170));
            cx.painter
                .text(t, Point::new(r.x + pad, r.y + pad), Color::WHITE);
        }
    }

    fn event(&mut self, cx: &mut EventCx<Msg>, ev: &Event, size: Size) -> bool {
        let Event::Pointer(p) = ev else { return false };
        let pos = p.pos;
        match p.kind {
            PointerKind::Move => {
                cx.state::<PointerState>().at = pos;
                self.forward(pos, size, false);
                let press = cx.state::<PointerState>().press.take();
                let Some(mut press) = press else {
                    let hover = self.hit(pos);
                    let st = cx.state::<PointerState>();
                    if st.hover != hover {
                        st.hover = hover;
                        cx.request_paint();
                    }
                    return true;
                };
                let (dx, dy) = (pos.x - press.from.x, pos.y - press.from.y);
                if !press.moved && dx * dx + dy * dy >= DRAG_DISTANCE * DRAG_DISTANCE {
                    press.moved = true;
                }
                if press.moved {
                    if press.hit.is_none() {
                        let band = self.banded(span(press.from, pos));
                        if band != press.band {
                            press.band = band.clone();
                            cx.emit(Msg::Icons(IconsMsg::Band(band, press.ctrl)));
                        }
                    }
                    cx.request_paint();
                }
                cx.state::<PointerState>().press = Some(press);
                true
            }
            PointerKind::Down(MouseButton::Left) => {
                cx.capture_pointer();
                self.forward(pos, size, true);
                if self.scene.renaming.is_some() {
                    cx.emit(Msg::Icons(IconsMsg::RenameCommit));
                }
                let hit = self.hit(pos);
                let (ctrl, shift) = (p.mods.ctrl, p.mods.shift);
                if let Some(i) = hit
                    && p.clicks >= 2
                    && !ctrl
                    && !shift
                {
                    cx.emit(Msg::Icons(IconsMsg::Open(self.name(i))));
                    return true;
                }
                // A press on a selected item keeps the selection until the
                // release, so several items can be dragged together.
                if !(hit.is_some_and(|i| self.selected(i)) && !ctrl && !shift) {
                    cx.emit(Msg::Icons(IconsMsg::Click {
                        name: hit.map(|i| self.name(i)),
                        ctrl,
                        shift,
                    }));
                }
                let st = cx.state::<PointerState>();
                st.at = pos;
                st.press = Some(Press {
                    from: pos,
                    hit,
                    ctrl,
                    shift,
                    moved: false,
                    band: Vec::new(),
                });
                true
            }
            PointerKind::Up(MouseButton::Left) => {
                let Some(press) = cx.state::<PointerState>().press.take() else {
                    return true;
                };
                // One tap opens, as on a phone.
                #[cfg(target_os = "wasi")]
                if let Some(i) = press.hit
                    && !press.moved
                    && crate::web::by_finger()
                {
                    cx.emit(Msg::Icons(IconsMsg::Open(self.name(i))));
                    return true;
                }
                cx.request_paint();
                match (press.hit, press.moved) {
                    (Some(i), true) => {
                        let g = self.grid.unwrap_or(Grid::new(self.scene.icon_size, 0, 0));
                        let by = (
                            ((pos.x - press.from.x) / g.cell_w).round() as i64,
                            ((pos.y - press.from.y) / g.cell_h).round() as i64,
                        );
                        let names = if self.selected(i) {
                            self.scene.selected.iter().cloned().collect()
                        } else {
                            vec![self.name(i)]
                        };
                        if by != (0, 0) {
                            cx.emit(Msg::Icons(IconsMsg::Drop(names, by)));
                        }
                    }
                    (Some(i), false) if !press.ctrl && !press.shift && self.selected(i) => {
                        cx.emit(Msg::Icons(IconsMsg::Click {
                            name: Some(self.name(i)),
                            ctrl: false,
                            shift: false,
                        }));
                    }
                    _ => {}
                }
                let hover = self.hit(pos);
                cx.state::<PointerState>().hover = hover;
                true
            }
            PointerKind::Down(MouseButton::Right) => {
                let hit = self.hit(pos);
                cx.emit(Msg::Icons(IconsMsg::Menu {
                    at: (pos.x, pos.y),
                    name: hit.map(|i| self.name(i)),
                }));
                true
            }
            PointerKind::Leave => {
                let st = cx.state::<PointerState>();
                if st.hover.take().is_some() {
                    cx.request_paint();
                }
                true
            }
            _ => false,
        }
    }

    fn children(&self) -> &[Element<Msg>] {
        &self.editor
    }

    fn children_mut(&mut self) -> &mut [Element<Msg>] {
        &mut self.editor
    }
}

const GRAB: u64 = 0x6772_6162;

/// The rename field, taking the keyboard focus right after its first frame
/// (wisp has no autofocus) and once only, so a click elsewhere keeps it.
struct Grab<M> {
    input: wisp::ui::widgets::TextInput<M>,
    /// How much of the text is selected when the field opens.
    select: usize,
    /// Not in the widget's state: that is the text field's, and a widget
    /// has only one.
    grabbed: Rc<Cell<bool>>,
}

/// The length of a file name's part before the extension, which Plasma
/// selects for a rename (all of a folder's name).
fn stem(name: &str, dir: bool) -> usize {
    match name.rfind('.') {
        Some(i) if i > 0 && !dir => name[..i].strip_suffix(".tar").map_or(i, str::len),
        _ => name.len(),
    }
}

impl<M: 'static> WispWidget<M> for Grab<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        self.input.layout(cx, bc)
    }
    fn paint(&self, cx: &mut PaintCx, size: Size) {
        self.input.paint(cx, size);
        if !self.grabbed.get() {
            cx.request_timer(Duration::ZERO, GRAB);
        }
    }
    fn paint_over(&self, cx: &mut PaintCx, size: Size) {
        self.input.paint_over(cx, size);
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, size: Size) -> bool {
        if let Event::Timer(GRAB) = ev {
            if !self.grabbed.replace(true) {
                let edit = cx.state::<wisp::ui::widgets::text_input::EditState>();
                (edit.anchor, edit.cursor) = (0, self.select);
                cx.request_focus();
                cx.request_paint();
            }
            return true;
        }
        self.input.event(cx, ev, size)
    }
    fn focusable(&self) -> bool {
        true
    }
    fn cursor(&self) -> Option<wisp::event::Cursor> {
        self.input.cursor()
    }
    fn access(&self, cx: &wisp::ui::AccessCx) -> wisp::ui::access::Access {
        self.input.access(cx)
    }
    fn ime(&self, cx: &wisp::ui::AccessCx) -> Option<wisp::event::ImeState> {
        self.input.ime(cx)
    }
}

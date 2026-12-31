//! Plasma's greeter as wisp widgets:
//! the full-screen [`Screen`] (the background picture, Breeze's geometry,
//! pointer events), labels with Qt's letter spacing and drop shadow, the
//! avatar, the password field and the buttons.

use std::sync::Arc;
use wisp::IRect;
use wisp::event::{Event, MouseButton, PointerKind};
use wisp::image::Image;
use wisp::prelude::*;
use wisp::render::{DisplayList, Painter, Pixmap, Renderer};
use wisp::text::{FamilyId, Font, Fonts, TextLayout, TextStyle};
use wisp::ui::access::{Access, Role};
use wisp::ui::{AccessCx, Constraints, EventCx, LayoutCx, PaintCx, Widget};

/// Kirigami's units (`units.cpp`, the defaults Plasma uses).
pub const GRID: f32 = 18.0;
pub const SMALL: f32 = 4.0;
pub const LARGE: f32 = 8.0;
/// QtQuick.Layouts' default spacing.
pub const LAYOUT_SPACING: f32 = 5.0;

/// Points to logical pixels at 96 dpi.
pub fn pt(p: f32) -> f32 {
    p * 96.0 / 72.0
}

/// The Complementary colour set the greeter draws with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colors {
    pub background: Color,
    pub text: Color,
    pub inactive: Color,
    pub negative: Color,
    pub accent: Color,
}

impl Default for Colors {
    /// BreezeDark's `[Colors:Complementary]` and Breeze's accent.
    fn default() -> Self {
        Colors {
            background: Color::rgb(32, 35, 38),
            text: Color::rgb(252, 252, 252),
            inactive: Color::rgb(161, 169, 177),
            negative: Color::rgb(218, 68, 83),
            accent: Color::rgb(61, 174, 233),
        }
    }
}

impl Colors {
    /// `kdeglobals [Colors:Complementary]`, BreezeDark's where unset. The
    /// focus colour is the set's `DecorationFocus`, as Kirigami's.
    pub fn complementary(globals: &caelum_config::kconfig::Cascade) -> Colors {
        let d = Colors::default();
        let get = |key: &str, or: Color| {
            globals
                .get(&["Colors:Complementary"], key)
                .and_then(caelum_config::Color::from_kde)
                .map_or(or, |c| Color::rgba(c.r, c.g, c.b, c.a))
        };
        Colors {
            background: get("BackgroundNormal", d.background),
            text: get("ForegroundNormal", d.text),
            inactive: get("ForegroundInactive", d.inactive),
            negative: get("ForegroundNegative", d.negative),
            accent: get("DecorationFocus", d.accent),
        }
    }

    /// The fader brightens over a light background
    /// (`WallpaperFader.qml`: any channel above one half).
    pub fn light(&self) -> bool {
        let b = self.background;
        b.r.max(b.g).max(b.b) > 127
    }
}

/// Where a child of [`Screen`] goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Clock,
    Avatar,
    Name,
    Note,
    Field,
    Unlock,
    Media,
    Actions,
}

/// One output's lock screen: the picture, then its children placed where
/// Breeze's `LockScreenUi` puts them. Pointer events nobody handles reach
/// it and become messages.
pub struct Screen<M> {
    backdrop: Option<Image>,
    fill: Color,
    children: Vec<Element<M>>,
    slots: Vec<Slot>,
    /// The failed-password shake, in logical pixels.
    shake: f32,
    pointer: Option<Box<dyn Fn(PointerKind, Point) -> M>>,
}

impl<M: 'static> Screen<M> {
    pub fn new(backdrop: Option<Image>, fill: Color) -> Self {
        Screen {
            backdrop,
            fill,
            children: Vec::new(),
            slots: Vec::new(),
            shake: 0.0,
            pointer: None,
        }
    }
    pub fn child(mut self, slot: Slot, e: impl Into<Element<M>>) -> Self {
        self.children.push(e.into());
        self.slots.push(slot);
        self
    }
    pub fn shake(mut self, dx: f32) -> Self {
        self.shake = dx;
        self
    }
    pub fn on_pointer(mut self, f: impl Fn(PointerKind, Point) -> M + 'static) -> Self {
        self.pointer = Some(Box::new(f));
        self
    }
}

/// Top-left corners for the slots of a `w × h` screen, given each child's
/// size (Breeze's `SessionManagementScreen` inside a `mainStack` of height
/// `h + 3 gu`). Pure, for tests.
pub fn place(w: f32, h: f32, sizes: &[(Slot, Size)], shake: f32) -> Vec<Point> {
    let size = |s: Slot| {
        sizes
            .iter()
            .find(|(k, _)| *k == s)
            .map_or(Size::ZERO, |p| p.1)
    };
    let mid = (h + 3.0 * GRID) / 2.0;
    let user_top = mid - 9.0 * GRID;
    let prompts = mid + LARGE;
    let note_h = size(Slot::Note).h;
    let row = prompts + note_h + LAYOUT_SPACING;
    let field_h = size(Slot::Field).h;
    let left = w / 2.0 - 8.0 * GRID + shake;
    let centred = |s: Size| (w - s.w) / 2.0 + shake;
    sizes
        .iter()
        .map(|&(slot, s)| match slot {
            // Half-way between the top and the user list.
            Slot::Clock => Point::new((w - s.w) / 2.0, (user_top / 2.0 - s.h / 2.0).max(0.0)),
            Slot::Avatar => Point::new(centred(s), user_top),
            Slot::Name => Point::new(centred(s), user_top + 7.0 * GRID + GRID),
            Slot::Note => Point::new(centred(s), prompts),
            Slot::Field => Point::new(left, row),
            Slot::Unlock => Point::new(
                w / 2.0 + 8.0 * GRID - s.w + shake,
                row + (field_h - s.h) / 2.0,
            ),
            Slot::Media => Point::new(left, row + field_h + LAYOUT_SPACING + SMALL),
            // After the inner column, which grows to its 10 gu maximum.
            Slot::Actions => Point::new(centred(s), row + 10.0 * GRID + LAYOUT_SPACING),
        })
        .collect()
}

impl<M: 'static> Widget<M> for Screen<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let size = bc.max;
        let mut sizes = Vec::with_capacity(self.children.len());
        for (c, &slot) in self.children.iter_mut().zip(&self.slots) {
            sizes.push((slot, c.layout(cx, Constraints::loose(size))));
        }
        for (c, p) in self
            .children
            .iter_mut()
            .zip(place(size.w, size.h, &sizes, self.shake))
        {
            c.set_pos(p);
        }
        size
    }
    fn paint(&self, cx: &mut PaintCx, size: Size) {
        let r = Rect::new(0.0, 0.0, size.w, size.h);
        match &self.backdrop {
            Some(img) => cx.painter.image(img, r, Radii::ZERO, 1.0),
            None => cx.painter.fill(r, Radii::ZERO, self.fill),
        }
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, _size: Size) -> bool {
        if let (Event::Pointer(pe), Some(f)) = (ev, &self.pointer) {
            cx.emit(f(pe.kind, pe.pos));
            return true;
        }
        false
    }
    fn children(&self) -> &[Element<M>] {
        &self.children
    }
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.children
    }
}

/// A line of text as a QtQuick `Label` draws it: absolute letter spacing,
/// italics, and optionally the clock's `DropShadow`.
pub struct Label {
    text: String,
    px: f32,
    weight: Weight,
    italic: bool,
    color: Color,
    spacing: f32,
    shadow: f32,
    max_w: Option<f32>,
    align: TextAlign,
    laid: Option<TextLayout>,
    shadow_img: Option<(Image, Rect)>,
}

#[derive(Default)]
struct LabelState {
    italic: Option<FamilyId>,
    shadow: Option<(String, u32, Image, Rect)>,
}

impl Label {
    pub fn new(text: impl Into<String>, px: f32, color: Color) -> Self {
        Label {
            text: text.into(),
            px,
            weight: Weight::Regular,
            italic: false,
            color,
            spacing: 0.0,
            shadow: 0.0,
            max_w: None,
            align: TextAlign::Center,
            laid: None,
            shadow_img: None,
        }
    }
    pub fn weight(mut self, w: Weight) -> Self {
        self.weight = w;
        self
    }
    pub fn italic(mut self) -> Self {
        self.italic = true;
        self
    }
    /// Qt's `font.letterSpacing`: pixels added after every character.
    pub fn spacing(mut self, px: f32) -> Self {
        self.spacing = px;
        self
    }
    /// The clock's drop shadow at this opacity.
    pub fn shadow(mut self, opacity: f32) -> Self {
        self.shadow = opacity;
        self
    }
    pub fn max_width(mut self, w: f32) -> Self {
        self.max_w = Some(w);
        self
    }
    pub fn left(mut self) -> Self {
        self.align = TextAlign::Start;
        self
    }
}

fn italic_family(fonts: &mut Fonts) -> Option<FamilyId> {
    // Noto Sans is the user's (and Plasma's default) UI font.
    let path = [
        "/usr/share/fonts/google-noto/NotoSans-Italic.ttf",
        "/usr/share/fonts/google-noto-vf/NotoSans-Italic[wght].ttf",
    ]
    .into_iter()
    .find(|p| std::path::Path::new(p).is_file())?;
    let font = Font::from_bytes(std::fs::read(path).ok()?, 0).ok()?;
    Some(fonts.add_family(font, None))
}

impl<M> Widget<M> for Label {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let mut family = FamilyId::SANS;
        if self.italic {
            let st = cx.state::<LabelState>();
            let known = st.italic;
            family = match known {
                Some(f) => f,
                None => {
                    let f = italic_family(cx.fonts).unwrap_or(FamilyId::SANS);
                    cx.state::<LabelState>().italic = Some(f);
                    f
                }
            };
        }
        let style = TextStyle {
            family,
            size: self.px,
            weight: self.weight,
            line_height: 1.0,
            align: self.align,
        };
        let mut laid = cx.fonts.layout(&self.text, &style, self.max_w);
        if self.spacing != 0.0 {
            for (i, g) in laid.glyphs.iter_mut().enumerate() {
                g.x += self.spacing * i as f32;
            }
            laid.size.w = (laid.size.w + self.spacing * laid.glyphs.len() as f32).max(0.0);
        }
        if self.shadow > 0.0 && !self.text.is_empty() {
            let scale = cx.scale;
            let key = (scale * 1000.0) as u32;
            let st = cx.state::<LabelState>();
            match &st.shadow {
                Some((t, k, img, r)) if *t == self.text && *k == key => {
                    self.shadow_img = Some((img.clone(), *r))
                }
                _ => {
                    let (img, r) = drop_shadow(cx.fonts, &laid, scale);
                    cx.state::<LabelState>().shadow =
                        Some((self.text.clone(), key, img.clone(), r));
                    self.shadow_img = Some((img, r));
                }
            }
        }
        let size = bc.constrain(laid.size);
        self.laid = Some(laid);
        size
    }
    fn paint(&self, cx: &mut PaintCx, _size: Size) {
        if let (Some((img, r)), true) = (&self.shadow_img, self.shadow > 0.0) {
            cx.painter.image(img, *r, Radii::ZERO, self.shadow.min(1.0));
        }
        if let Some(l) = &self.laid {
            cx.painter.text(l, Point::ZERO, self.color);
        }
    }
    fn access(&self, _cx: &AccessCx) -> Access {
        Access::new(Role::Label).name(self.text.clone())
    }
}

/// Qt5Compat `DropShadow { radius: 7; samples: 15; spread: 0.2;
/// verticalOffset: 0.8; color: Qt.rgba(0, 0, 0, 0.7) }` of a text: its
/// coverage, a Gaussian of deviation (7 + 1)/3.3333 over ±7 taps in each
/// direction, each pass divided by `1 − 0.2·0.98` and clamped. Returns
/// the image and where it goes relative to the text (logical pixels).
pub fn drop_shadow(fonts: &Fonts, laid: &TextLayout, scale: f32) -> (Image, Rect) {
    const RADIUS: f32 = 7.0;
    let pad = RADIUS;
    let (w, h) = (
        ((laid.size.w + 2.0 * pad) * scale).ceil() as i32,
        ((laid.size.h + 2.0 * pad) * scale).ceil() as i32,
    );
    let (w, h) = (w.max(1), h.max(1));
    let mut list = DisplayList::default();
    {
        let mut p = Painter::new(&mut list, scale, IRect::new(0, 0, w, h));
        p.text(laid, Point::new(pad, pad), Color::BLACK);
    }
    let mut pix = Pixmap::new(w, h);
    Renderer::default().render(
        &list,
        &mut pix.target(),
        &[IRect::new(0, 0, w, h)],
        fonts,
        Color::TRANSPARENT,
    );
    let mut a: Vec<f32> = pix.data.iter().map(|p| (p >> 24) as f32 / 255.0).collect();
    let sigma = (RADIUS + 1.0) / 3.3333 * scale;
    let r = (RADIUS * scale).round() as i32;
    let kernel: Vec<f32> = (-r..=r)
        .map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp())
        .collect();
    let sum: f32 = kernel.iter().sum();
    let thickness = 1.0 - 0.2 * 0.98;
    let (wu, hu) = (w as usize, h as usize);
    let pass = |src: &[f32], horizontal: bool| -> Vec<f32> {
        let mut out = vec![0f32; src.len()];
        for y in 0..hu {
            for x in 0..wu {
                let mut acc = 0.0;
                for (k, wk) in kernel.iter().enumerate() {
                    let d = k as i32 - r;
                    let (sx, sy) = if horizontal {
                        (x as i32 + d, y as i32)
                    } else {
                        (x as i32, y as i32 + d)
                    };
                    if sx >= 0 && sy >= 0 && (sx as usize) < wu && (sy as usize) < hu {
                        acc += src[sy as usize * wu + sx as usize] * wk;
                    }
                }
                out[y * wu + x] = (acc / sum / thickness).clamp(0.0, 1.0);
            }
        }
        out
    };
    a = pass(&a, true);
    a = pass(&a, false);
    let px = a
        .iter()
        .map(|v| (((v * 0.7 * 255.0) + 0.5) as u32) << 24)
        .collect();
    let img = Image::from_premul(w as u32, h as u32, px);
    (
        img,
        Rect::new(
            -pad,
            -pad + 0.8_f32.round(),
            w as f32 / scale,
            h as f32 / scale,
        ),
    )
}

/// Breeze's `UserDelegate` face: a translucent disc, the picture (here
/// the icon), and the ring the avatar shader draws at 0.47–0.49 of the size.
pub struct Avatar {
    pub icon: Option<Image>,
    pub size: f32,
    pub colors: Colors,
    pub alpha: f32,
}

impl<M> Widget<M> for Avatar {
    fn layout(&mut self, _cx: &mut LayoutCx, bc: Constraints) -> Size {
        bc.constrain(Size::new(self.size, self.size))
    }
    fn paint(&self, cx: &mut PaintCx, _size: Size) {
        let s = self.size;
        let disc = s - 2.0;
        cx.painter.fill(
            Rect::new(1.0, 1.0, disc, disc),
            Radii::all(disc / 2.0),
            self.colors.background.with_alpha(0.6 * self.alpha),
        );
        if let Some(img) = &self.icon {
            cx.painter
                .image(img, Rect::new(0.0, 0.0, s, s), Radii::ZERO, self.alpha);
        }
        let ring = 0.49 * s;
        cx.painter.border(
            Rect::new(s / 2.0 - ring, s / 2.0 - ring, 2.0 * ring, 2.0 * ring),
            Radii::all(ring),
            0.02 * s,
            self.colors.text.with_alpha(self.alpha),
        );
    }
    fn access(&self, _cx: &AccessCx) -> Access {
        Access::new(Role::Image)
    }
}

/// The password field: dots for the typed characters (the newest kept in
/// view), the placeholder when empty, a caret, the accent when focused.
pub struct Field {
    chars: usize,
    placeholder: String,
    caret: bool,
    size: Size,
    px: f32,
    colors: Colors,
    alpha: f32,
    laid: Option<TextLayout>,
}

impl Field {
    pub fn new(
        chars: usize,
        placeholder: impl Into<String>,
        size: Size,
        px: f32,
        colors: Colors,
        alpha: f32,
    ) -> Self {
        Field {
            chars,
            placeholder: placeholder.into(),
            caret: false,
            size,
            px,
            colors,
            alpha,
            laid: None,
        }
    }
    pub fn caret(mut self, on: bool) -> Self {
        self.caret = on;
        self
    }
}

const PADDING: f32 = 8.0;

impl<M> Widget<M> for Field {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let style = TextStyle {
            size: self.px,
            line_height: 1.0,
            ..TextStyle::default()
        };
        let room = self.size.w - 2.0 * PADDING;
        self.laid = Some(if self.chars == 0 {
            cx.fonts.layout(&self.placeholder, &style, None)
        } else {
            // Qt's password character, as many as fit, newest last.
            let one = cx.fonts.measure("●", &style, None).w.max(1.0);
            let n = self.chars.min((room / one).floor().max(1.0) as usize);
            cx.fonts.layout(&"●".repeat(n), &style, None)
        });
        bc.constrain(self.size)
    }
    fn paint(&self, cx: &mut PaintCx, size: Size) {
        let a = self.alpha;
        let r = Rect::new(0.0, 0.0, size.w, size.h);
        let c = &self.colors;
        cx.painter.fill(
            r,
            Radii::all(3.0),
            Color::rgb(20, 22, 24).with_alpha(0.85 * a),
        );
        let edge = if self.caret {
            c.accent.with_alpha(a)
        } else {
            c.text.with_alpha(0.25 * a)
        };
        cx.painter.border(r, Radii::all(3.0), 1.0, edge);
        if let Some(l) = &self.laid {
            let y = (size.h - l.size.h) / 2.0;
            let color = if self.chars == 0 { c.inactive } else { c.text };
            cx.painter
                .text(l, Point::new(PADDING, y), color.with_alpha(a));
            if self.caret {
                let x = PADDING + if self.chars == 0 { 0.0 } else { l.size.w + 1.0 };
                cx.painter.fill(
                    Rect::new(x.round(), y, 1.0, l.size.h),
                    Radii::ZERO,
                    c.text.with_alpha(a),
                );
            }
        }
    }
    fn access(&self, _cx: &AccessCx) -> Access {
        Access::new(Role::TextInput).name(if self.chars == 0 {
            self.placeholder.clone()
        } else {
            "●".repeat(self.chars.min(64))
        })
    }
}

/// A button the pointer can press: Plasma's square `Button` beside the
/// field (`go-next`) or a round `ActionButton` with a label under it.
pub struct Press<M> {
    icon: Option<Image>,
    icon_px: f32,
    label: Option<TextLayout>,
    label_text: String,
    name: String,
    round: bool,
    flat: bool,
    enabled: bool,
    size: Size,
    colors: Colors,
    alpha: f32,
    on_press: Option<M>,
}

impl<M: Clone> Press<M> {
    /// The square button beside the field.
    pub fn square(icon: Option<Image>, side: f32, colors: Colors, alpha: f32, msg: M) -> Self {
        Press {
            icon,
            icon_px: 16.0,
            label: None,
            label_text: String::new(),
            name: "Unlock".into(),
            round: false,
            flat: false,
            enabled: true,
            size: Size::new(side, side),
            colors,
            alpha,
            on_press: Some(msg),
        }
    }
    /// A flat `ToolButton` with a 22 px icon (the media controls).
    pub fn tool(
        icon: Option<Image>,
        name: &str,
        side: f32,
        colors: Colors,
        alpha: f32,
        enabled: bool,
        msg: M,
    ) -> Self {
        Press {
            icon,
            icon_px: 22.0,
            label: None,
            label_text: String::new(),
            name: name.into(),
            round: false,
            flat: true,
            enabled,
            size: Size::new(side, side),
            colors,
            alpha,
            on_press: Some(msg),
        }
    }
    /// Breeze's `ActionButton`: a 48 px icon in a hover circle, the label
    /// under it.
    pub fn action(
        icon: Option<Image>,
        label: impl Into<String>,
        colors: Colors,
        alpha: f32,
        msg: M,
    ) -> Self {
        let label_text = label.into();
        Press {
            icon,
            icon_px: 48.0,
            label: None,
            name: label_text.clone(),
            label_text,
            round: true,
            flat: false,
            enabled: true,
            size: Size::ZERO,
            colors,
            alpha,
            on_press: Some(msg),
        }
    }
}

impl<M: Clone> Widget<M> for Press<M> {
    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        if self.round {
            let style = TextStyle {
                size: pt(11.0),
                line_height: 1.0,
                align: TextAlign::Center,
                ..TextStyle::default()
            };
            let l = cx.fonts.layout(&self.label_text, &style, None);
            // `leftInset` = max(4·largeSpacing, ...) on each side of the
            // 56 px circle; content: icon, spacing 8, label.
            let w = (self.icon_px + 2.0 * SMALL + 8.0 * LARGE).max(l.size.w);
            self.size = Size::new(w, SMALL + self.icon_px + SMALL + SMALL + l.size.h);
            self.label = Some(l);
        }
        bc.constrain(self.size)
    }
    fn paint(&self, cx: &mut PaintCx, size: Size) {
        let hovered = self.enabled && (cx.is_hovered() || cx.is_active());
        let c = &self.colors;
        let a = self.alpha * if self.enabled { 1.0 } else { 0.4 };
        if self.flat {
            let r = Rect::new(0.0, 0.0, size.w, size.h);
            if hovered {
                cx.painter.fill(
                    r,
                    Radii::all(3.0),
                    c.text
                        .with_alpha(if cx.is_active() { 0.25 } else { 0.12 } * a),
                );
            }
            if let Some(img) = &self.icon {
                let p = self.icon_px;
                cx.painter.image(
                    img,
                    Rect::new((size.w - p) / 2.0, (size.h - p) / 2.0, p, p),
                    Radii::ZERO,
                    a,
                );
            }
        } else if self.round {
            let a = a * if hovered { 1.0 } else { 0.85 };
            let d = self.icon_px + 2.0 * SMALL;
            let x = (size.w - d) / 2.0;
            if hovered {
                let k = if cx.is_active() { 0.3 } else { 0.15 };
                cx.painter.fill(
                    Rect::new(x, 0.0, d, d),
                    Radii::all(d / 2.0),
                    c.text.with_alpha(k * a),
                );
            }
            if let Some(img) = &self.icon {
                cx.painter.image(
                    img,
                    Rect::new(x + SMALL, SMALL, self.icon_px, self.icon_px),
                    Radii::ZERO,
                    a,
                );
            }
            if let Some(l) = &self.label {
                cx.painter.text(
                    l,
                    Point::new((size.w - l.size.w) / 2.0, d + SMALL),
                    c.text.with_alpha(a),
                );
            }
        } else {
            let r = Rect::new(0.0, 0.0, size.w, size.h);
            let fill = if hovered {
                c.text.with_alpha(0.16 * a)
            } else {
                c.text.with_alpha(0.08 * a)
            };
            cx.painter.fill(r, Radii::all(3.0), fill);
            cx.painter.border(
                r,
                Radii::all(3.0),
                1.0,
                if hovered {
                    c.accent.with_alpha(a)
                } else {
                    c.text.with_alpha(0.25 * a)
                },
            );
            if let Some(img) = &self.icon {
                let p = self.icon_px;
                cx.painter.image(
                    img,
                    Rect::new((size.w - p) / 2.0, (size.h - p) / 2.0, p, p),
                    Radii::ZERO,
                    a,
                );
            }
        }
    }
    fn event(&mut self, cx: &mut EventCx<M>, ev: &Event, size: Size) -> bool {
        let Event::Pointer(pe) = ev else { return false };
        if !self.enabled {
            return false;
        }
        match pe.kind {
            PointerKind::Down(MouseButton::Left) => {
                cx.capture_pointer();
                cx.request_paint();
                true
            }
            PointerKind::Up(MouseButton::Left) => {
                let inside =
                    pe.pos.x >= 0.0 && pe.pos.y >= 0.0 && pe.pos.x < size.w && pe.pos.y < size.h;
                if inside && let Some(m) = self.on_press.clone() {
                    cx.emit(m);
                }
                cx.request_paint();
                true
            }
            _ => false,
        }
    }
    fn access(&self, _cx: &AccessCx) -> Access {
        Access::new(Role::Button).name(self.name.clone())
    }
}

/// A square picture (the media controls' album art).
pub struct Picture {
    pub image: Image,
    pub size: f32,
    pub alpha: f32,
}

impl<M> Widget<M> for Picture {
    fn layout(&mut self, _cx: &mut LayoutCx, bc: Constraints) -> Size {
        bc.constrain(Size::new(self.size, self.size))
    }
    fn paint(&self, cx: &mut PaintCx, _size: Size) {
        cx.painter.image(
            &self.image,
            Rect::new(0.0, 0.0, self.size, self.size),
            Radii::all(2.0),
            self.alpha,
        );
    }
    fn access(&self, _cx: &AccessCx) -> Access {
        Access::new(Role::Image).name("Album art")
    }
}

/// An icon the greeter loads once per size.
#[derive(Clone, Default)]
pub struct Icons {
    pub user: Option<Image>,
    pub next: Option<Image>,
    pub suspend: Option<Image>,
    pub hibernate: Option<Image>,
    pub switch_user: Option<Image>,
    pub previous: Option<Image>,
    pub play: Option<Image>,
    pub pause: Option<Image>,
    pub skip: Option<Image>,
}

impl Icons {
    /// The greeter's icons at device scale `scale`, tinted `color`.
    pub fn load(theme: &str, scale: f32, color: Color) -> Arc<Icons> {
        let get = |name: &str, px: f32| {
            crate::icons::load(theme, name, (px * scale).round() as u32, color)
        };
        Arc::new(Icons {
            user: get("user-identity", 7.0 * GRID),
            next: get("go-next", 16.0),
            suspend: get("system-suspend", 48.0),
            hibernate: get("system-suspend-hibernate", 48.0),
            switch_user: get("system-switch-user", 48.0),
            previous: get("media-skip-backward", 22.0),
            play: get("media-playback-start", 22.0),
            pause: get("media-playback-pause", 22.0),
            skip: get("media-skip-forward", 22.0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breeze_geometry_at_1080p() {
        let sizes = [
            (Slot::Clock, Size::new(400.0, 180.0)),
            (Slot::Avatar, Size::new(126.0, 126.0)),
            (Slot::Name, Size::new(80.0, 29.0)),
            (Slot::Note, Size::new(0.0, 22.0)),
            (Slot::Field, Size::new(251.0, 32.0)),
            (Slot::Unlock, Size::new(32.0, 32.0)),
            (Slot::Actions, Size::new(248.0, 80.0)),
        ];
        let p = place(1920.0, 1080.0, &sizes, 0.0);
        // mainStack is 1134 tall; its middle is 567; the user list's 162
        // px end there.
        assert_eq!(p[1], Point::new(897.0, 405.0), "avatar");
        assert_eq!(p[0], Point::new(760.0, 112.5), "clock centred at 405 / 2");
        assert_eq!(
            p[2].y,
            405.0 + 126.0 + 18.0,
            "name one grid unit under the face"
        );
        assert_eq!(p[3].y, 575.0, "prompts start largeSpacing under the middle");
        assert_eq!(p[4], Point::new(816.0, 602.0), "field");
        assert_eq!(
            p[5],
            Point::new(1072.0, 602.0),
            "unlock button ends at the field row's right edge"
        );
        assert_eq!(
            p[6].y,
            602.0 + 180.0 + 5.0,
            "actions after the 10 gu column"
        );
        let shaken = place(1920.0, 1080.0, &sizes, 15.0);
        assert_eq!(shaken[0], p[0], "the clock does not shake");
        assert_eq!(shaken[4].x, p[4].x + 15.0);
    }
}

//! KWin's output locator (`plugins/outputlocator`) and its on-screen
//! message (`OSD::show`, `onscreennotification.cpp`).
//!
//! The locator: `org.kde.KWin.Effect.OutputLocator1.show` (System
//! Settings' Display page, "Identify"; `kscreenctl`) puts a label on the
//! centre of every screen for 2.5 s; another `show` meanwhile restarts the
//! time, `hide` ends it. No animation. The label is KWin's
//! `OutputLabel.qml`: the screen's number in a coloured badge (its place
//! in the screens' priority order), then its name (2× the font) over its
//! mode and scale, in a frame of 2 px.
//!
//! The message: the prompt of an interactive selection (a colour pick, a
//! screenshot of a window or a screen, force-closing a window), centred
//! at two thirds of the work area's height on the pointer's screen. It is
//! a Plasma OSD window, so `fadingpopups` fades it in (150 ms, linear)
//! and out (600 ms, OutQuart; a screenshot hides it at once, as KWin's
//! `SkipsCloseAnimation`), both scaled by the animation speed. The pointer
//! over it fades it out over 250 ms (InOutCubic, unscaled: a
//! `QPropertyAnimation`) and back as it leaves.

use std::cell::RefCell;
use std::time::Duration;

use caelum_config::{Color, Theme};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::output::Output;
use smithay::reexports::calloop::RegistrationToken;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Logical, Point, Rectangle, Scale, Size};

use super::fx::{Curve, Timeline};
use crate::render::{CaelumElement, Scene};
use crate::shell::decoration::{Text, paint, upload};
use crate::state::State;

/// `m_showTimer.start(2500ms)`.
const LOCATOR_MS: u64 = 2500;
/// `fadingpopups`: `animationTime(150)`, and four times that out.
const FADE_IN_MS: u32 = 150;
const FADE_OUT_MS: u32 = 600;
/// The pointer's fade (`m_animation->setDuration(250)`).
const HOVER_MS: u32 = 250;
/// Kirigami's `smallSpacing` and `largeSpacing`.
const SMALL: f32 = 4.0;
const LARGE: f32 = 8.0;
/// `Kirigami.Units.iconSizes.medium`.
const ICON: i32 = 32;
/// The dialog's frame: the shell's card (its OSD's padding).
const PAD: f32 = 12.0;
/// `OutputLabel.qml`'s `border.width`.
const BORDER: f32 = 2.0;

/// The prompts KWin shows while the user picks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// `ColorPickerEffect::showInfoMessage`.
    Color,
    /// `CaptureInteractive`, kind 0.
    ShotWindow,
    /// `CaptureInteractive`, kind 1.
    ShotScreen,
    /// `KillWindow::start`.
    Kill,
}

impl Prompt {
    pub fn text(self) -> &'static str {
        match self {
            Prompt::Color => {
                "Select a position for color picking with left click or enter.\nEscape or right click to cancel."
            }
            Prompt::ShotWindow => {
                "Select window to screen shot with left click or enter.\nEscape or right click to cancel."
            }
            Prompt::ShotScreen => {
                "Create screen shot with left click or enter.\nEscape or right click to cancel."
            }
            Prompt::Kill => {
                "Select window to force close with left click or enter.\nEscape or right click to cancel."
            }
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Prompt::Color => "color-picker",
            Prompt::ShotWindow | Prompt::ShotScreen => "spectacle",
            Prompt::Kill => "window-close",
        }
    }
}

/// One screen's label, laid out when shown.
#[derive(Clone, Debug, PartialEq)]
struct Label {
    /// Global logical, centred on its screen.
    rect: Rectangle<i32, Logical>,
    /// Its place in the priority order, from 1.
    number: u32,
    name: String,
    mode: String,
    look: LabelLook,
}

/// Where `OutputLabel.qml` puts its parts (label pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
struct LabelLook {
    /// The text column's height (`textColumn.implicitHeight`).
    column: f32,
    /// The name's and the mode's laid-out sizes.
    name: (f32, f32),
    mode: (f32, f32),
    /// The number's pixel size (`Text.Fit`).
    number_px: f32,
}

/// The message on screen, or fading out.
struct Message {
    prompt: Prompt,
    /// Global logical (KWin places an OSD when it maps).
    rect: Rectangle<i32, Logical>,
    output: Output,
    /// Fading in; once hidden, fading out from `from`.
    fade: Timeline,
    from: f64,
    /// The pointer's fade, and whether the pointer is over it.
    hover: Option<Timeline>,
    inside: bool,
}

impl Message {
    /// `fadingpopups`' opacity times the window's own (the pointer's).
    fn opacity(&self, closing: bool) -> f64 {
        if closing {
            return self.from * (1.0 - self.fade.value());
        }
        let hover = self.hover.as_ref().map_or(1.0, |h| 1.0 - h.value());
        self.fade.value() * hover
    }
}

#[derive(Default)]
struct Cache {
    text: Text,
    labels: Vec<(LabelKey, MemoryRenderBuffer)>,
    message: Option<(MessageKey, MemoryRenderBuffer)>,
}

#[derive(Clone, PartialEq)]
struct LabelKey {
    label: Label,
    scale: i32,
    colors: [u32; 4],
}

#[derive(Clone, PartialEq)]
struct MessageKey {
    prompt: Prompt,
    size: (i32, i32),
    scale: i32,
    colors: [u32; 2],
}

/// The locator's labels and the message (part of `wm::fx::Fx`).
#[derive(Default)]
pub struct Osd {
    labels: Vec<Label>,
    timer: Option<RegistrationToken>,
    message: Option<Message>,
    closing: Option<Message>,
    cache: RefCell<Cache>,
}

impl Osd {
    pub fn tick(&mut self, at: Duration, cap: u32) {
        for m in self.message.iter_mut().chain(self.closing.as_mut()) {
            m.fade.tick(at, cap);
            if let Some(h) = &mut m.hover {
                h.tick(at, cap);
            }
        }
    }

    fn moving(&self) -> bool {
        self.closing.is_some()
            || self
                .message
                .as_ref()
                .is_some_and(|m| !m.fade.done() || m.hover.as_ref().is_some_and(|h| !h.done()))
    }
}

fn rgba(c: Color) -> u32 {
    u32::from_be_bytes([c.r, c.g, c.b, c.a])
}

fn w8(c: Color, alpha: f32) -> wisp::Color {
    wisp::Color::rgba(c.r, c.g, c.b, (c.a as f32 * alpha).round() as u8)
}

/// The default font's pixel size.
fn font_px(theme: &Theme) -> f32 {
    theme.font_size * 96.0 / 72.0
}

fn style(px: f32, align: wisp::text::TextAlign) -> wisp::text::TextStyle {
    wisp::text::TextStyle {
        size: px,
        line_height: 1.0,
        align,
        ..Default::default()
    }
}

/// `outputName`: "Built-in Screen" for a laptop's panel, else the maker,
/// the model and the connector, a line each. (KWin adds the serial number
/// when another screen has the same maker and model; Caelum's outputs
/// carry none.)
fn output_name(connector: &str, make: &str, model: &str) -> String {
    if crate::protocols::external_brightness::internal(connector) {
        return "Built-in Screen".into();
    }
    let known = |s: &str| !s.is_empty() && s != "Unknown";
    [make, model]
        .into_iter()
        .filter(|s| known(s))
        .chain([connector])
        .collect::<Vec<_>>()
        .join("\n")
}

/// The mode label: the pixel size, then the scale unless 100 %.
fn mode_text(pixels: Size<i32, smithay::utils::Physical>, scale: f64) -> String {
    let mut s = format!("{}x{}", pixels.w, pixels.h);
    if scale != 1.0 {
        s += &format!("@{}%", (scale * 100.0).round());
    }
    s
}

/// `badgeColor`: highlight, visited link, neutral, positive, negative,
/// link, by number.
fn badge(theme: &Theme, number: u32) -> Color {
    let colors = [
        theme.selection,
        theme.visited_link,
        theme.neutral,
        theme.positive,
        theme.negative,
        theme.link,
    ];
    match number {
        0 => theme.selection,
        n => colors[(n as usize - 1) % colors.len()],
    }
}

/// Lays out a label (`OutputLabel.qml`): its size and its parts.
fn label_look(
    fonts: &mut wisp::text::Fonts,
    theme: &Theme,
    number: u32,
    name: &str,
    mode: &str,
) -> ((f32, f32), LabelLook) {
    use wisp::text::TextAlign::Center;
    let px = font_px(theme);
    let n = fonts.measure(name, &style(px * 2.0, Center), None);
    let m = fonts.measure(mode, &style(px, Center), None);
    // `Column { spacing: smallSpacing; padding: largeSpacing * 2 }`.
    let pad = LARGE * 2.0;
    let column = pad + n.h + SMALL + m.h + pad;
    let column_w = n.w.max(m.w) + 2.0 * pad;
    // The badge fills `column − border` wide, `column` high, less the
    // border on three sides; the number fits it less `smallSpacing`.
    let cell = column - 2.0 * BORDER;
    let room = cell - 2.0 * SMALL;
    let probe = 100.0;
    let d = fonts.measure(&number.to_string(), &style(probe, Center), None);
    let fit = |extent: f32| {
        if extent > 0.0 {
            room * probe / extent
        } else {
            f32::INFINITY
        }
    };
    let number_px = cell.min(fit(d.w)).min(fit(d.h)).max(px);
    let size = (column - BORDER + column_w, column);
    let look = LabelLook {
        column,
        name: (n.w, n.h),
        mode: (m.w, m.h),
        number_px,
    };
    (size, look)
}

/// `placeOnScreenDisplay`: centred across `area`, its centre two thirds
/// down.
fn place_message(
    area: Rectangle<i32, Logical>,
    size: Size<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let x = area.loc.x + (area.size.w - size.w) / 2;
    let y = area.loc.y + 2 * area.size.h / 3 - size.h / 2;
    Rectangle::new((x, y).into(), size)
}

/// The message's size: the icon, `smallSpacing`, the text, in the frame.
fn message_size(
    fonts: &mut wisp::text::Fonts,
    theme: &Theme,
    prompt: Prompt,
) -> (Size<i32, Logical>, (f32, f32)) {
    let t = fonts.measure(
        prompt.text(),
        &style(font_px(theme), wisp::text::TextAlign::Start),
        None,
    );
    let w = PAD + ICON as f32 + SMALL + t.w + PAD;
    let h = t.h.max(ICON as f32) + 2.0 * PAD;
    (Size::from((w.ceil() as i32, h.ceil() as i32)), (t.w, t.h))
}

impl State {
    /// `OutputLocator1.show` (`true`) or `.hide`.
    pub fn osd_locate(&mut self, show: bool) {
        let running = self.wm.fx.osd.timer.take();
        if let Some(t) = running {
            self.loop_handle.remove(t);
        }
        if !show {
            self.wm.fx.osd.labels.clear();
            self.queue_redraw_all();
            return;
        }
        if running.is_none() {
            self.osd_labels();
        }
        let timer = Timer::from_duration(Duration::from_millis(LOCATOR_MS));
        let token = self.loop_handle.insert_source(timer, |_, _, state| {
            state.wm.fx.osd.timer = None;
            state.wm.fx.osd.labels.clear();
            state.queue_redraw_all();
            TimeoutAction::Drop
        });
        match token {
            Ok(t) => self.wm.fx.osd.timer = Some(t),
            Err(e) => tracing::warn!("output locator timer: {e}"),
        }
    }

    /// One label per screen, numbered in the priority order.
    fn osd_labels(&mut self) {
        let order = self.output_order();
        let theme = self.config.theme.clone();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let text = self.wm.fx.osd.cache.borrow().text.clone();
        let mut t = text.family(&theme.font);
        let mut labels = Vec::new();
        for o in &outputs {
            let Some(geo) = self.space.output_geometry(o) else {
                continue;
            };
            let number = order
                .iter()
                .position(|x| x == o)
                .map_or(0, |i| i as u32 + 1);
            let p = o.physical_properties();
            let name = output_name(&o.name(), &p.make, &p.model);
            let pixels = o
                .current_mode()
                .map(|m| o.current_transform().transform_size(m.size))
                .unwrap_or_default();
            let mode = mode_text(pixels, o.current_scale().fractional_scale());
            let (size, look) = label_look(&mut t.fonts, &theme, number, &name, &mode);
            let size = Size::from((size.0.ceil() as i32, size.1.ceil() as i32));
            let centre = geo.loc + Point::from((geo.size.w / 2, geo.size.h / 2));
            let rect = Rectangle::new(centre - Point::from((size.w / 2, size.h / 2)), size);
            labels.push(Label {
                rect,
                number,
                name,
                mode,
                look,
            });
        }
        drop(t);
        self.wm.fx.osd.labels = labels;
        self.queue_redraw_all();
    }

    /// `OSD::show` with a prompt, on the pointer's screen.
    pub fn osd_message(&mut self, prompt: Prompt) {
        let Some(output) = self.output_at(self.pointer.current_location()) else {
            return;
        };
        let theme = self.config.theme.clone();
        let size = {
            let cache = self.wm.fx.osd.cache.borrow();
            let mut t = cache.text.family(&theme.font);
            message_size(&mut t.fonts, &theme, prompt).0
        };
        let rect = place_message(self.work_area(&output), size);
        let fade_in = self.fx_ms(FADE_IN_MS);
        let osd = &mut self.wm.fx.osd;
        match &mut osd.message {
            // Already shown: the text changes in place.
            Some(m) => {
                m.prompt = prompt;
                m.rect = rect;
            }
            None => {
                osd.message = Some(Message {
                    prompt,
                    rect,
                    output: output.clone(),
                    fade: Timeline::new(fade_in, Curve::Linear),
                    from: 1.0,
                    hover: None,
                    inside: false,
                });
            }
        }
        // The pointer counts from its next motion (KWin's input spy).
        self.queue_redraw_all();
    }

    /// `OSD::hide`: faded out unless `at_once` (`SkipsCloseAnimation`).
    pub fn osd_message_hide(&mut self, at_once: bool) {
        let Some(mut m) = self.wm.fx.osd.message.take() else {
            return;
        };
        if !at_once {
            m.from = m.opacity(false);
            m.fade = Timeline::new(self.fx_ms(FADE_OUT_MS), Curve::OutQuart);
            self.wm.fx.osd.closing = Some(m);
        }
        self.queue_redraw_all();
    }

    /// Hook (`pointer_motion_to`): the pointer over the message fades it.
    pub fn osd_pointer(&mut self, pos: Point<f64, Logical>) {
        let Some(m) = &mut self.wm.fx.osd.message else {
            return;
        };
        let inside = m.rect.to_f64().contains(pos);
        if inside == m.inside {
            return;
        }
        m.inside = inside;
        match &mut m.hover {
            Some(h) => h.set_backward(!inside),
            None => m.hover = Some(Timeline::new(HOVER_MS, Curve::InOutCubic)),
        }
        let output = m.output.clone();
        self.queue_redraw(&output);
    }

    /// Hook (`wm_fx_frame`): whether the message still moves. A finished
    /// fade-out goes, with one more frame.
    pub fn wm_osd_frame(&mut self) -> bool {
        let osd = &mut self.wm.fx.osd;
        let gone = osd
            .closing
            .as_ref()
            .filter(|c| c.fade.done())
            .map(|c| c.output.clone());
        if let Some(output) = gone {
            osd.closing = None;
            self.queue_redraw(&output);
        }
        self.wm.fx.osd.moving()
    }
}

/// Pushes a memory buffer at global logical `at`, at `alpha`.
fn push_mem(
    renderer: &mut GlesRenderer,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
    buf: &MemoryRenderBuffer,
    at: Point<i32, Logical>,
    alpha: f32,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) {
    let loc = (at - out_geo.loc)
        .to_f64()
        .to_physical_precise_round::<f64, i32>(scale)
        .to_f64();
    let alpha = (alpha < 1.0).then_some(alpha);
    match MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        loc,
        buf,
        alpha,
        None,
        None,
        Kind::Unspecified,
    ) {
        Ok(e) => out.push(e.into()),
        Err(e) => tracing::warn!("osd texture: {e:?}"),
    }
}

/// The labels and the message on `output`, top first.
pub fn push_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    output: &Output,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<CaelumElement<GlesRenderer>>,
) {
    let osd = &scene.wm.fx.osd;
    if osd.labels.is_empty() && osd.message.is_none() && osd.closing.is_none() {
        return;
    }
    let theme = &scene.config.theme;
    let bs = scale.x.ceil().max(1.0) as i32;
    for l in osd.labels.iter().filter(|l| l.rect.overlaps(out_geo)) {
        let buf = label_raster(&osd.cache, l, theme, bs);
        push_mem(renderer, out, &buf, l.rect.loc, 1.0, out_geo, scale);
    }
    let shown = osd.message.iter().map(|m| (m, false));
    for (m, closing) in shown.chain(osd.closing.iter().map(|m| (m, true))) {
        if m.output != *output {
            continue;
        }
        let alpha = m.opacity(closing) as f32;
        if alpha <= 0.0 {
            continue;
        }
        let icon = scene
            .wm
            .deco
            .borrow_mut()
            .icon_or(
                m.prompt.icon(),
                "dialog-information",
                &theme.icon_theme,
                ICON,
                bs,
            )
            .cloned();
        if let Some(icon) = icon {
            let y = (m.rect.size.h - ICON) / 2;
            let at = m.rect.loc + Point::from((PAD as i32, y));
            push_mem(renderer, out, &icon, at, alpha, out_geo, scale);
        }
        let card = message_raster(&osd.cache, m, theme, bs);
        push_mem(renderer, out, &card, m.rect.loc, alpha, out_geo, scale);
    }
}

fn label_raster(cache: &RefCell<Cache>, l: &Label, theme: &Theme, bs: i32) -> MemoryRenderBuffer {
    let mut cache = cache.borrow_mut();
    let badge = badge(theme, l.number);
    let key = LabelKey {
        label: l.clone(),
        scale: bs,
        colors: [
            rgba(theme.window),
            rgba(theme.text),
            rgba(badge),
            rgba(theme.selection_text),
        ],
    };
    if let Some((_, buf)) = cache.labels.iter().find(|(k, _)| *k == key) {
        return buf.clone();
    }
    use wisp::text::TextAlign::Center;
    let cache = &mut *cache;
    let mut t = cache.text.family(&theme.font);
    let t = &mut *t;
    let fonts = &mut t.fonts;
    let px = font_px(theme);
    let look = l.look;
    let (w, h) = (l.rect.size.w, l.rect.size.h);
    let number = fonts.layout(&l.number.to_string(), &style(look.number_px, Center), None);
    let name = fonts.layout(&l.name, &style(px * 2.0, Center), None);
    let mode = fonts.layout(&l.mode, &style(px, Center), None);
    let cell = look.column - 2.0 * BORDER;
    let column_x = look.column - BORDER;
    let column_w = w as f32 - column_x;
    let pad = LARGE * 2.0;
    let (bg, fg, sel) = (theme.window, theme.text, theme.selection_text);
    let px_buf = paint(
        &mut t.painter,
        fonts,
        w,
        h,
        bs,
        wisp::Color::rgba(0, 0, 0, 0),
        |p| {
            let r = wisp::Rect::new(0.0, 0.0, w as f32, h as f32);
            p.fill(r, wisp::Radii::all(0.0), w8(bg, 1.0));
            p.border(r, wisp::Radii::all(0.0), BORDER, w8(fg, 1.0));
            let c = wisp::Rect::new(BORDER, BORDER, cell, cell);
            p.fill(c, wisp::Radii::all(0.0), w8(badge, 1.0));
            let at = wisp::Point::new(
                BORDER + (cell - number.size.w) / 2.0,
                BORDER + (cell - number.size.h) / 2.0,
            );
            p.text(&number, at, w8(sel, 1.0));
            let at = wisp::Point::new(column_x + (column_w - look.name.0) / 2.0, pad);
            p.text(&name, at, w8(fg, 1.0));
            let at = wisp::Point::new(
                column_x + (column_w - look.mode.0) / 2.0,
                pad + look.name.1 + SMALL,
            );
            p.text(&mode, at, w8(fg, 1.0));
        },
    );
    let buf = upload(&px_buf, w * bs, h * bs, bs, true);
    // One label a screen: keep as many.
    cache.labels.retain(|(k, _)| k.scale == bs);
    cache.labels.truncate(8);
    cache.labels.push((key, buf.clone()));
    buf
}

/// The dialog: the shell's card, the text after the icon's place.
fn message_raster(
    cache: &RefCell<Cache>,
    m: &Message,
    theme: &Theme,
    bs: i32,
) -> MemoryRenderBuffer {
    let mut cache = cache.borrow_mut();
    let (w, h) = (m.rect.size.w, m.rect.size.h);
    let key = MessageKey {
        prompt: m.prompt,
        size: (w, h),
        scale: bs,
        colors: [rgba(theme.window), rgba(theme.text)],
    };
    if let Some((k, buf)) = &cache.message
        && *k == key
    {
        return buf.clone();
    }
    let cache = &mut *cache;
    let mut t = cache.text.family(&theme.font);
    let t = &mut *t;
    let fonts = &mut t.fonts;
    let text = fonts.layout(
        m.prompt.text(),
        &style(font_px(theme), wisp::text::TextAlign::Start),
        None,
    );
    let (bg, fg) = (theme.window, theme.text);
    let radius = theme.corner_radius;
    let px = paint(
        &mut t.painter,
        fonts,
        w,
        h,
        bs,
        wisp::Color::rgba(0, 0, 0, 0),
        |p| {
            let r = wisp::Rect::new(0.0, 0.0, w as f32, h as f32);
            p.fill(r, wisp::Radii::all(radius), w8(bg, 1.0));
            p.border(r, wisp::Radii::all(radius), 1.0, w8(fg, 0.15));
            let at = wisp::Point::new(PAD + ICON as f32 + SMALL, (h as f32 - text.size.h) / 2.0);
            p.text(&text, at, w8(fg, 1.0));
        },
    );
    let buf = upload(&px, w * bs, h * bs, bs, false);
    cache.message = Some((key, buf.clone()));
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_as_kwin_output_name() {
        assert_eq!(output_name("eDP-1", "BOE", "0x0BCA"), "Built-in Screen");
        assert_eq!(
            output_name("DP-3", "Dell Inc.", "DELL U2720Q"),
            "Dell Inc.\nDELL U2720Q\nDP-3"
        );
        assert_eq!(output_name("HDMI-A-1", "Unknown", "Unknown"), "HDMI-A-1");
        assert_eq!(output_name("winit", "Smithay", ""), "Smithay\nwinit");
    }

    #[test]
    fn mode_shows_the_scale_unless_whole() {
        assert_eq!(mode_text((3840, 2160).into(), 1.0), "3840x2160");
        assert_eq!(mode_text((3840, 2160).into(), 1.5), "3840x2160@150%");
        assert_eq!(mode_text((1080, 1920).into(), 1.25), "1080x1920@125%");
    }

    #[test]
    fn badges_cycle_through_six_colours() {
        let t = Theme::default();
        assert_eq!(badge(&t, 1), t.selection);
        assert_eq!(badge(&t, 2), t.visited_link);
        assert_eq!(badge(&t, 3), t.neutral);
        assert_eq!(badge(&t, 4), t.positive);
        assert_eq!(badge(&t, 5), t.negative);
        assert_eq!(badge(&t, 6), t.link);
        assert_eq!(badge(&t, 7), t.selection);
        assert_eq!(badge(&t, 0), t.selection);
    }

    #[test]
    fn message_sits_two_thirds_down_the_work_area() {
        let area = Rectangle::new((0, 0).into(), (1920, 1036).into());
        let r = place_message(area, (500, 70).into());
        assert_eq!(r.loc, Point::from((710, 690 - 35)));
        let right = Rectangle::new((1920, 44).into(), (2560, 1396).into());
        let r = place_message(right, (400, 60).into());
        assert_eq!(r.loc, Point::from((1920 + 1080, 44 + 930 - 30)));
    }

    #[test]
    fn opacity_is_fade_times_hover() {
        let mut m = Message {
            prompt: Prompt::Color,
            rect: Rectangle::default(),
            output: Output::new(
                "t".into(),
                smithay::output::PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: smithay::output::Subpixel::Unknown,
                    make: "x".into(),
                    model: "y".into(),
                },
            ),
            fade: Timeline::new(150, Curve::Linear),
            from: 1.0,
            hover: None,
            inside: false,
        };
        assert_eq!(m.opacity(false), 0.0);
        m.fade.finish();
        assert_eq!(m.opacity(false), 1.0);
        let mut h = Timeline::new(250, Curve::InOutCubic);
        h.finish();
        m.hover = Some(h);
        assert_eq!(m.opacity(false), 0.0, "the pointer over it hides it");
        m.from = 0.8;
        m.fade = Timeline::new(600, Curve::OutQuart);
        assert_eq!(m.opacity(true), 0.8);
        m.fade.finish();
        assert_eq!(m.opacity(true), 0.0);
    }
}

//! The window-effect engine: a port of KWin 6.8.4's `AnimationEffect`,
//! `TimeLine` and `AnimationClock`. The effects themselves are in `wm/effects.rs`.
//!
//! - Time runs as KWin's does: whole milliseconds, advanced once per frame
//!   by the frame's target vblank, at most 16 ms a frame (M3, M4). A 200 ms
//!   effect at the user's 239.76 Hz takes 50 frames, as on Plasma.
//! - Each animation is one attribute moving `from → to` on a time line;
//!   a window's animations fold into one [`Visual`] exactly as KWin's
//!   `paintWindow` folds them, and the visual is one affine map per axis
//!   (M6), so an effect is drawn in the normal single pass.
//! - A closed window or popup (a [`Ghost`]) and the previous frame of a
//!   cross-fade are drawn from the client textures it last showed, held by
//!   handle: nothing is copied (M5).
//! - Brightness and saturation use a texture program only while they are
//!   not 1 (M7).
//!
//! The switcher's highlight fade (`wm/switcher.rs`) still uses [`Tween`].

use std::cell::RefCell;
use std::time::{Duration, Instant};

use smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement;
use smithay::backend::renderer::element::solid::{SolidColorBuffer, SolidColorRenderElement};
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, WaylandSurfaceTexture, render_elements_from_surface_tree,
};
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::element::utils::{CropRenderElement, RescaleRenderElement};
use smithay::backend::renderer::element::{
    AsRenderElements, Element, Id, Kind, RenderElement, UnderlyingStorage,
};
use smithay::backend::renderer::gles::{
    GlesError, GlesFrame, GlesRenderer, GlesTexProgram, GlesTexture, Uniform, UniformName,
    UniformType,
};
use smithay::backend::renderer::utils::{
    CommitCounter, DamageSet, OpaqueRegions, RendererSurfaceStateUserData,
};
use smithay::backend::renderer::{Color32F, ContextId, Renderer};
use smithay::desktop::{PopupManager, Window, WindowSurface};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::compositor::{TraversalAction, with_surface_tree_downward};
use smithay::wayland::seat::WaylandFocus;

use super::WmData;
use super::corners::{self, Clip, Part};
use crate::render::{CaelumElement, Scene};
use crate::shell::decoration;

/// An easing curve: the `QEasingCurve` types KWin's default effects use
/// (Qt's `easing.cpp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Curve {
    Linear,
    InCubic,
    OutCubic,
    InOutCubic,
    OutQuart,
    InOutSine,
    /// Linear over the first half, then still: a linear animation of half
    /// the duration, held (`login.js`'s fade to black).
    FirstHalf,
    /// Still, then linear over the second half: a linear animation of half
    /// the duration with a delay of the other half.
    SecondHalf,
}

impl Curve {
    /// Progress `t` in [0, 1] eased, also in [0, 1].
    pub fn ease(self, t: f64) -> f64 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Curve::Linear => t,
            Curve::InCubic => t * t * t,
            Curve::OutCubic => {
                let u = t - 1.0;
                u * u * u + 1.0
            }
            Curve::InOutCubic => {
                let u = 2.0 * t;
                if u < 1.0 {
                    0.5 * u * u * u
                } else {
                    let v = u - 2.0;
                    0.5 * (v * v * v + 2.0)
                }
            }
            Curve::OutQuart => {
                let u = t - 1.0;
                1.0 - u * u * u * u
            }
            Curve::InOutSine => -0.5 * ((std::f64::consts::PI * t).cos() - 1.0),
            Curve::FirstHalf => (2.0 * t).min(1.0),
            Curve::SecondHalf => (2.0 * t - 1.0).max(0.0),
        }
    }
}

/// A value moving from `from` to `to` over `duration` from `start` (wall
/// time; the switcher's highlight).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tween {
    pub from: f64,
    pub to: f64,
    pub start: Instant,
    pub duration: Duration,
    pub curve: Curve,
}

impl Tween {
    pub fn new(from: f64, to: f64, start: Instant, duration: Duration, curve: Curve) -> Tween {
        Tween {
            from,
            to,
            start,
            duration,
            curve,
        }
    }

    /// Linear progress in [0, 1] at `now`.
    pub fn progress(&self, now: Instant) -> f64 {
        if self.duration.is_zero() {
            return 1.0;
        }
        (now.saturating_duration_since(self.start).as_secs_f64() / self.duration.as_secs_f64())
            .min(1.0)
    }

    pub fn value(&self, now: Instant) -> f64 {
        self.from + (self.to - self.from) * self.curve.ease(self.progress(now))
    }

    pub fn done(&self, now: Instant) -> bool {
        self.progress(now) >= 1.0
    }

    /// KWin's `AnimationEffect::retarget`: continue from the current value
    /// towards `to`, restarting the time line with `duration`.
    pub fn retarget(&mut self, now: Instant, to: f64, duration: Duration) {
        self.from = self.value(now);
        self.to = to;
        self.start = now;
        self.duration = duration;
    }
}

/// KWin's `Effect::animationTime`: a default duration scaled by Plasma's
/// animation speed, at least 1 ms (factor 0 ends every effect on its
/// second frame).
pub fn animation_time(factor: f64, ms: u32) -> u32 {
    ((ms as f64 * factor.max(0.0)) as u32).max(1)
}

/// KWin's zoom effect's magnification (`zoom.cpp`): a step sets the
/// target and the zoom moves to it in a straight line, the whole way
/// taking `animationTime(150 ms × ZoomFactor)` (`prePaintScreen`).
#[derive(Clone, Debug)]
pub struct Zoom {
    current: f64,
    source: f64,
    target: f64,
    ms: u32,
    clock: Clock,
}

impl Default for Zoom {
    fn default() -> Zoom {
        Zoom {
            current: 1.0,
            source: 1.0,
            target: 1.0,
            ms: 1,
            clock: Clock::default(),
        }
    }
}

impl Zoom {
    pub fn current(&self) -> f64 {
        self.current
    }

    pub fn target(&self) -> f64 {
        self.target
    }

    /// `setTargetZoom` (clamped to 1..=100) from where the zoom is, over
    /// `ms` for the whole way.
    pub fn set_target(&mut self, target: f64, ms: u32) {
        self.source = self.current;
        self.target = target.clamp(1.0, 100.0);
        self.ms = ms.max(1);
        self.clock = Clock::default();
    }

    /// The effect unloaded: back to 1 at once.
    pub fn stop(&mut self) {
        *self = Zoom::default();
    }

    pub fn moving(&self) -> bool {
        self.current != self.target
    }

    pub fn tick(&mut self, at: Duration, cap: u32) {
        let dt = self.clock.tick(at, cap);
        if !self.moving() {
            return;
        }
        let step = (self.target - self.source).abs() * dt as f64 / self.ms as f64;
        self.current = if self.target > self.current {
            (self.current + step).min(self.target)
        } else {
            (self.current - step).max(self.target)
        };
    }
}

/// The most a frame advances a time line: KWin's `AnimationClock` caps the
/// step at one frame of the output's refresh, but never below 60 Hz's.
pub fn max_step(refresh_mhz: i32) -> u32 {
    1_000_000 / (refresh_mhz.clamp(1, 60_000) as u32)
}

/// KWin's `AnimationClock`: the whole milliseconds between presentations,
/// 0 on the first tick, at most `cap` (M3, M4).
#[derive(Clone, Copy, Debug, Default)]
pub struct Clock {
    last: Option<Duration>,
}

impl Clock {
    pub fn tick(&mut self, at: Duration, cap: u32) -> u32 {
        let mut delta = 0;
        if let Some(last) = self.last {
            if at < last {
                return 0;
            }
            delta = (at - last).as_millis() as u64;
            // Not a whole millisecond yet: counted with the next frame.
            if delta == 0 {
                return 0;
            }
        }
        self.last = Some(at);
        delta.min(cap as u64) as u32
    }
}

/// KWin's `TimeLine` driven by its `AnimationClock`.
#[derive(Clone, Debug)]
pub struct Timeline {
    duration: u32,
    elapsed: u32,
    clock: Clock,
    backward: bool,
    done: bool,
    curve: Curve,
}

impl Timeline {
    pub fn new(duration: u32, curve: Curve) -> Timeline {
        Timeline {
            duration: duration.max(1),
            elapsed: 0,
            clock: Clock::default(),
            backward: false,
            done: false,
            curve,
        }
    }

    /// One frame presented at `at` (monotonic): the first tick counts 0,
    /// later ones the whole milliseconds since the previous, at most `cap`
    /// (M3, M4).
    pub fn tick(&mut self, at: Duration, cap: u32) {
        let step = self.clock.tick(at, cap);
        if self.done {
            return;
        }
        self.elapsed = (self.elapsed + step).min(self.duration);
        self.done = self.elapsed >= self.duration;
    }

    /// Linear progress in [0, 1], reversed when running backward.
    pub fn progress(&self) -> f64 {
        let t = self.elapsed as f64 / self.duration as f64;
        if self.backward { 1.0 - t } else { t }
    }

    pub fn value(&self) -> f64 {
        self.curve.ease(self.progress())
    }

    pub fn done(&self) -> bool {
        self.done
    }

    pub fn backward(&self) -> bool {
        self.backward
    }

    /// `TimeLine::setDirection` (Strict source, Relaxed target redirect, as
    /// `AnimationEffect` sets them): the value does not jump (M1) and a
    /// finished time line runs again the other way.
    pub fn set_backward(&mut self, backward: bool) {
        if self.backward == backward {
            return;
        }
        self.backward = backward;
        self.elapsed = self.duration - self.elapsed;
        self.done = false;
    }

    /// A fresh time line set running backward (KWin's `setDirection` on an
    /// unstarted `TimeLine`, relaxed at the source): from the end value.
    pub fn new_backward(duration: u32, curve: Curve) -> Timeline {
        Timeline {
            backward: true,
            ..Timeline::new(duration, curve)
        }
    }

    /// Jumps to the end (KWin's `complete`).
    pub fn finish(&mut self) {
        self.elapsed = self.duration;
        self.done = true;
    }

    /// `TimeLine::reset` and `setDuration`.
    pub fn restart(&mut self, duration: u32) {
        self.duration = duration.max(1);
        self.elapsed = 0;
        self.clock = Clock::default();
        self.done = false;
    }
}

/// The animated attributes (KWin's `AnimationEffect::Attribute`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attr {
    Opacity,
    Brightness,
    Saturation,
    /// Scale about the frame's centre.
    Scale,
    Translation,
    /// The frame's size, about its centre.
    Size,
    /// The previous frame drawn on top, fading out (`CrossFadePrevious`).
    CrossFade,
    /// `slidingpopups`' paint: `from[0]` is the slide's length; the edge
    /// and the frame's length across it are read at each paint (the
    /// surface's kept slide, else this edge), as KWin's `paintWindow`
    /// reads its `AnimationData` and `expandedGeometry`.
    Slide(super::effects::Edge),
    /// `magiclamp`'s progress (`at(0)`, 1 at the point), drawn bent by
    /// `wm::lamp`; nothing in the visual.
    Lamp,
}

/// Which effect started an animation (the ids a KWin script keeps).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    Lamp,
    ScaleIn,
    ScaleOut,
    Minimize,
    Unminimize,
    Maximize,
    CrossFade,
    FadeIn,
    FadeOut,
    SlideIn,
    SlideOut,
    Aperture,
    DialogParent,
    DimScreen,
    Logout,
    /// `sessionquit`: a desktop surface held while the session quits.
    Quit,
    /// `login`: the splash fading out.
    Login,
    /// `frozenapp`: an unresponsive window greyed out.
    Frozen,
    /// `blendchanges`: the old look fading into the new.
    Blend,
}

/// One attribute animating (KWin's `AniData`).
#[derive(Clone, Debug)]
pub struct Anim {
    pub tag: Tag,
    pub attr: Attr,
    pub from: [f64; 2],
    pub to: [f64; 2],
    pub timeline: Timeline,
    /// `set()` rather than `animate()`: held at the target when done.
    pub keep: bool,
}

impl Anim {
    pub fn new(tag: Tag, attr: Attr, from: [f64; 2], to: [f64; 2], timeline: Timeline) -> Anim {
        Anim {
            tag,
            attr,
            from,
            to,
            timeline,
            keep: false,
        }
    }

    /// `AnimationEffect::interpolated`.
    fn at(&self, i: usize) -> f64 {
        self.from[i] + self.timeline.value() * (self.to[i] - self.from[i])
    }

    /// `AniData::isActive`: done at the source always ends it; done at the
    /// target ends it unless it was `set()`.
    fn active(&self) -> bool {
        !self.timeline.done() || (!self.timeline.backward() && self.keep)
    }
}

/// What an animation is drawn on.
#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    Window(Window),
    /// An xdg popup or a layer surface.
    Surface(WlSurface),
}

/// How a window is drawn: KWin's `WindowPaintData` after the effects ran.
/// The frame maps by `p ↦ frame.loc + t + s·(p − frame.loc)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Visual {
    pub opacity: f64,
    pub sx: f64,
    pub sy: f64,
    pub tx: f64,
    pub ty: f64,
    pub brightness: f64,
    pub saturation: f64,
    /// Progress of a cross-fade from the previous frame.
    pub crossfade: Option<f64>,
    /// The visible bell's colours turned over (`wm::visible_bell`).
    pub invert: bool,
}

impl Visual {
    pub const IDENTITY: Visual = Visual {
        opacity: 1.0,
        sx: 1.0,
        sy: 1.0,
        tx: 0.0,
        ty: 0.0,
        brightness: 1.0,
        saturation: 1.0,
        crossfade: None,
        invert: false,
    };

    pub fn is_identity(&self) -> bool {
        *self == Visual::IDENTITY
    }

    fn tinted(&self) -> bool {
        self.brightness != 1.0 || self.saturation != 1.0 || self.invert
    }

    /// Where `frame` is drawn.
    pub fn rect(&self, frame: Rectangle<f64, Logical>) -> Rectangle<f64, Logical> {
        Rectangle::new(
            frame.loc + Point::from((self.tx, self.ty)),
            Size::from((frame.size.w * self.sx, frame.size.h * self.sy)),
        )
    }
}

/// KWin's `geometryCompensation` for the default (centred) anchor.
fn centred(f: f64) -> f64 {
    0.5 * (1.0 - f)
}

/// `AnimationEffect::paintWindow`: the animations of a window whose frame
/// has `size`, folded into one visual (M6).
pub fn fold(anims: &[Anim], size: Size<f64, Logical>) -> Visual {
    fold_with(anims, size, None)
}

/// [`fold`] for a surface whose kept slide comes from `slide` now.
fn fold_with(
    anims: &[Anim],
    size: Size<f64, Logical>,
    slide: Option<super::effects::Edge>,
) -> Visual {
    let mut v = Visual::IDENTITY;
    let (w, h) = (size.w, size.h);
    for a in anims {
        match a.attr {
            Attr::Opacity => v.opacity *= a.at(0),
            Attr::Brightness => v.brightness *= a.at(0),
            Attr::Saturation => v.saturation *= a.at(0),
            Attr::Scale => {
                let (fx, fy) = (a.at(0), a.at(1));
                v.tx += centred(fx) * w;
                v.sx *= fx;
                v.ty += centred(fy) * h;
                v.sy *= fy;
            }
            Attr::Size => {
                if w > 0.0 && h > 0.0 {
                    let (fx, fy) = (a.at(0) / w, a.at(1) / h);
                    v.tx += centred(fx) * w;
                    v.sx *= fx;
                    v.ty += centred(fy) * h;
                    v.sy *= fy;
                }
            }
            Attr::Translation => {
                v.tx += a.at(0);
                v.ty += a.at(1);
            }
            Attr::CrossFade => v.crossfade = Some(a.timeline.value()),
            Attr::Lamp => {}
            // `interpolate(min(across, slideLength), 0, t)` outward, and
            // the opacity times `t` when the frame is longer than the slide.
            Attr::Slide(start) => {
                let edge = slide.unwrap_or(start);
                let (len, across) = (a.from[0], edge.across(size));
                let t = a.timeline.value();
                let d = len.min(across) * (1.0 - t);
                let [ox, oy] = edge.out();
                v.tx += ox * d;
                v.ty += oy * d;
                if len < across {
                    v.opacity *= t;
                }
            }
        }
    }
    v
}

/// One surface's last texture, held by handle (M5), relative to the root
/// surface's origin.
#[derive(Clone, Debug)]
pub struct Held {
    id: Id,
    texture: GlesTexture,
    ctx: ContextId<GlesTexture>,
    loc: Point<i32, Logical>,
    src: Rectangle<f64, Logical>,
    size: Size<i32, Logical>,
    scale: i32,
    transform: Transform,
}

/// A window's last frame, by texture handles.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Top first, as Smithay draws a surface tree.
    pub surfaces: Vec<Held>,
    /// The root surface's origin (global logical).
    pub root: Point<f64, Logical>,
    /// The frame, title bar included (global logical).
    pub frame: Rectangle<f64, Logical>,
    /// The radius of the bottom corners its surfaces were clipped to
    /// (`wm::corners`, logical; 0 when square), and whether the top ones
    /// had it too.
    pub radius: i32,
    pub top: bool,
    /// The client's own shadow (`protocols/shadow.rs`), drawn under it.
    pub shadow: Option<crate::protocols::shadow::Kept>,
}

impl Snapshot {
    /// The snapshot of a window whose bottom corners were rounded with
    /// `radius` (`decoration::bottom_radius`), and the top ones if `top`
    /// (`decoration::top_rounded`).
    pub fn rounded(mut self, radius: i32, top: bool) -> Snapshot {
        self.radius = radius;
        self.top = top;
        self
    }

    /// The snapshot with the client shadow it showed.
    pub fn shadowed(mut self, shadow: Option<crate::protocols::shadow::Kept>) -> Snapshot {
        self.shadow = shadow;
        self
    }

    /// The snapshot on textures of its own, for a hold while clients draw
    /// again (`blendchanges`): Smithay uploads a same-size shm buffer into
    /// the surface's texture in place, and a client reuses its dmabufs, so
    /// shared textures would show the new look. A texture that cannot be
    /// copied stays shared.
    pub fn owned(mut self, renderer: &mut GlesRenderer) -> Snapshot {
        for h in &mut self.surfaces {
            match copy_texture(renderer, &h.texture) {
                Ok(t) => h.texture = t,
                Err(e) => tracing::debug!("holding a surface's look: {e}"),
            }
        }
        self
    }
}

/// `texture` copied texel for texel onto a new texture (same layout: an
/// offscreen target keeps the image's top in its first row, as an upload
/// does).
fn copy_texture(
    renderer: &mut GlesRenderer,
    texture: &GlesTexture,
) -> Result<GlesTexture, GlesError> {
    use smithay::backend::allocator::Fourcc;
    use smithay::backend::renderer::{Bind, Frame, Offscreen, Texture};
    // `GlesFrame`'s own `render_texture_from_to` (no custom program).
    let size = texture.size();
    let mut copy: GlesTexture = match texture.format() {
        Some(f) => renderer.create_buffer(f, size),
        None => Err(GlesError::UnknownPixelFormat),
    }
    .or_else(|_| renderer.create_buffer(Fourcc::Abgr8888, size))?;
    let full = Rectangle::from_size(Size::<i32, Physical>::from((size.w, size.h)));
    let mut fb = renderer.bind(&mut copy)?;
    let mut frame = renderer.render(&mut fb, full.size, Transform::Normal)?;
    frame.clear(Color32F::TRANSPARENT, &[full])?;
    frame.render_texture_from_to(
        texture,
        Rectangle::from_size(size.to_f64()),
        full,
        &[full],
        &[],
        Transform::Normal,
        1.0,
        None,
        &[],
    )?;
    // Only this context samples the copy, after this draw: no wait.
    let _ = frame.finish()?;
    drop(fb);
    Ok(copy)
}

/// The textures `surface`'s tree shows now (the same walk as Smithay's
/// `render_elements_from_surface_tree`).
pub fn snapshot(
    surface: &WlSurface,
    ctx: &ContextId<GlesTexture>,
    root: Point<f64, Logical>,
    frame: Rectangle<f64, Logical>,
) -> Snapshot {
    let mut surfaces = Vec::new();
    with_surface_tree_downward(
        surface,
        Point::<i32, Logical>::from((0, 0)),
        |_, states, loc| {
            let view = states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .and_then(|d| d.lock().unwrap().view());
            match view {
                Some(view) => TraversalAction::DoChildren(*loc + view.offset),
                None => TraversalAction::SkipChildren,
            }
        },
        |_, states, loc| {
            let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else {
                return;
            };
            let data = data.lock().unwrap();
            if let (Some(view), Some(texture)) = (data.view(), data.texture(ctx.clone())) {
                surfaces.push(Held {
                    id: Id::new(),
                    texture: texture.clone(),
                    ctx: ctx.clone(),
                    loc: *loc + view.offset,
                    src: view.src,
                    size: view.dst,
                    scale: data.buffer_scale(),
                    transform: data.buffer_transform(),
                });
            }
        },
        |_, _, _| true,
    );
    Snapshot {
        surfaces,
        root,
        frame,
        radius: 0,
        top: false,
        shadow: None,
    }
}

/// Where a ghost is stacked.
#[derive(Clone, Debug)]
pub enum Place {
    /// Below the first still-drawn window of these (the windows above it
    /// when it closed, lowest first).
    Below(Vec<Window>),
    /// Just above this window (a popup's parent).
    Above(Window),
    /// Above every window.
    Top,
    /// Below every window, in desktop order (0: the desktop's `Bottom`
    /// layer above 1: the wallpaper's `Background`).
    Bottom(u8),
}

/// A closed window or popup still animating (KWin's `Deleted` window).
#[derive(Debug)]
pub struct Ghost {
    pub key: Key,
    pub snap: Snapshot,
    /// The window for its title bar, and whether it was active.
    pub deco: Option<(Window, bool)>,
    pub place: Place,
    pub anims: Vec<Anim>,
    /// Drawn only inside this (global logical), if set.
    pub clip: Option<Rectangle<f64, Logical>>,
}

/// The previous frame of a window being maximized (`CrossFadePrevious`).
#[derive(Debug)]
pub struct Previous {
    pub window: Window,
    pub snap: Snapshot,
    /// The new frame has not landed yet (KWin's maximized state changes
    /// when the client acknowledges).
    pub waiting: bool,
    /// The old title bar, frame coordinates (its buffers are shared).
    pub deco: Vec<decoration::Piece>,
    /// Buffers for its solid pieces (stable ids between frames).
    pub solids: RefCell<Vec<SolidColorBuffer>>,
}

/// All running effects (part of `Wm`).
#[derive(Default)]
pub struct Fx {
    anims: Vec<(Key, Vec<Anim>)>,
    pub ghosts: Vec<Ghost>,
    pub previous: Vec<Previous>,
    /// Layer surfaces' old look while `blendchanges` fades it out.
    pub held_layers: Vec<(WlSurface, Snapshot)>,
    /// The overview while it closes.
    pub overview_out: Option<super::overview::Overview>,
    /// The virtual desktop switch in motion.
    pub slide: Option<super::slide::Slide>,
    /// The active authentication agent the screen is dimmed for.
    pub agent: Option<Window>,
    /// `kscreen`: the screens fading around DPMS.
    pub screen: Option<super::kscreen::ScreenFade>,
    /// `sessionquit`: the session is going down (reboot, power off); the
    /// desktop is held when its surfaces go.
    pub quitting: bool,
    /// Pings in flight and unresponsive clients (`frozenapp`).
    pub pings: super::ping::Pings,
    /// Notification popups on springs (`slidingnotifications`).
    pub notes: Vec<super::notify::Note>,
    /// The magnified cursor (`shakecursor`).
    pub shake: super::shake::Shake,
    /// Applications starting (`startupfeedback`).
    pub startups: super::startup::Startups,
    /// Outputs turning (`screentransform`).
    pub turns: Vec<super::turn::Turn>,
    /// The output locator's labels and the on-screen message (`wm::osd`).
    pub osd: super::osd::Osd,
    /// `blendchanges` shows the old look (before its fade starts).
    pub blending: bool,
    /// The magnification (`zoom`).
    pub zoom: Zoom,
    /// Windows in a magic lamp (`wm::lamp`).
    pub lamps: super::lamp::Lamps,
    /// The visible bell (`wm::visible_bell`).
    pub bell: super::visible_bell::VisibleBell,
    /// The renderer's context, to read surface textures between frames.
    ctx: RefCell<Option<ContextId<GlesTexture>>>,
    program: RefCell<Option<Option<TintPrograms>>>,
}

impl Fx {
    /// Starts `anims` on `key` (KWin's `animate`; one call of a script).
    pub fn animate(&mut self, key: Key, anims: Vec<Anim>) {
        match self.anims.iter_mut().find(|(k, _)| *k == key) {
            Some((_, list)) => list.extend(anims),
            None => self.anims.push((key, anims)),
        }
    }

    fn list(&self, key: &Key) -> &[Anim] {
        self.anims
            .iter()
            .find(|(k, _)| k == key)
            .map_or(&[], |(_, l)| l.as_slice())
    }

    fn list_mut(&mut self, key: &Key) -> Option<&mut Vec<Anim>> {
        self.anims
            .iter_mut()
            .find(|(k, _)| k == key)
            .map(|(_, l)| l)
    }

    /// Whether an animation of `tag` runs on `key`.
    pub fn has(&self, key: &Key, tag: Tag) -> bool {
        self.list(key).iter().any(|a| a.tag == tag)
    }

    /// KWin's `redirect`: runs `tag`'s animations the other way from where
    /// they are; false if there are none.
    pub fn redirect(&mut self, key: &Key, tag: Tag, backward: bool) -> bool {
        let Some(list) = self.list_mut(key) else {
            return false;
        };
        let mut any = false;
        for a in list.iter_mut().filter(|a| a.tag == tag) {
            a.timeline.set_backward(backward);
            any = true;
        }
        any
    }

    /// `TimeLine::toggleDirection` on `tag`'s animations on `key`; false
    /// if there is none.
    pub fn toggle(&mut self, key: &Key, tag: Tag) -> bool {
        let Some(list) = self.list_mut(key) else {
            return false;
        };
        let mut any = false;
        for a in list.iter_mut().filter(|a| a.tag == tag) {
            let back = a.timeline.backward();
            a.timeline.set_backward(!back);
            any = true;
        }
        any
    }

    /// KWin's `retarget`: continues from the current value to `to` over
    /// `ms`; false if there is no such animation.
    pub fn retarget(&mut self, key: &Key, tag: Tag, to: [f64; 2], ms: u32) -> bool {
        let Some(list) = self.list_mut(key) else {
            return false;
        };
        let mut any = false;
        for a in list.iter_mut().filter(|a| a.tag == tag) {
            a.from = [a.at(0), a.at(1)];
            a.to = to;
            a.timeline.restart(ms);
            any = true;
        }
        any
    }

    /// KWin's `complete`: `tag`'s animations on `key` jump to their end.
    pub fn complete(&mut self, key: &Key, tag: Tag) {
        if let Some(list) = self.list_mut(key) {
            for a in list.iter_mut().filter(|a| a.tag == tag) {
                a.timeline.finish();
            }
        }
    }

    /// Every key with a `tag` animation.
    pub fn keys_with(&self, tag: Tag) -> Vec<Key> {
        self.anims
            .iter()
            .filter(|(_, l)| l.iter().any(|a| a.tag == tag))
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn cancel(&mut self, key: &Key, tag: Tag) {
        if let Some(list) = self.list_mut(key) {
            list.retain(|a| a.tag != tag);
        }
        self.anims.retain(|(_, l)| !l.is_empty());
    }

    /// Drops everything running on `key` (it is gone without a ghost).
    pub fn forget(&mut self, key: &Key) {
        self.anims.retain(|(k, _)| k != key);
        match key {
            Key::Window(w) => self.previous.retain(|p| p.window != *w),
            Key::Surface(s) => self.held_layers.retain(|(x, _)| x != s),
        }
    }

    /// Moves `key`'s animations onto a ghost (KWin keeps a closed window's
    /// animations on its `Deleted`).
    pub fn take(&mut self, key: &Key) -> Vec<Anim> {
        match self.anims.iter().position(|(k, _)| k == key) {
            Some(i) => self.anims.swap_remove(i).1,
            None => Vec::new(),
        }
    }

    pub fn visual(&self, key: &Key, size: Size<f64, Logical>) -> Visual {
        let list = self.list(key);
        let slide = if list.iter().any(|a| matches!(a.attr, Attr::Slide(_))) {
            match key {
                Key::Window(w) => w.wl_surface().and_then(|s| super::effects::slide_edge(&s)),
                Key::Surface(s) => super::effects::slide_edge(s),
            }
        } else {
            None
        };
        let mut v = fold_with(list, size, slide);
        self.apply_note(key, &mut v);
        v
    }

    /// A notification's springs on top of `v`.
    fn apply_note(&self, key: &Key, v: &mut Visual) {
        if let Some(n) = self.notes.iter().find(|n| n.key() == key) {
            n.apply(v);
        }
    }

    /// Whether `key` has anything running.
    pub fn touches(&self, key: &Key) -> bool {
        self.anims.iter().any(|(k, _)| k == key) || self.notes.iter().any(|n| n.key() == key)
    }

    pub fn is_empty(&self) -> bool {
        self.anims.is_empty()
            && self.ghosts.is_empty()
            && self.overview_out.is_none()
            && self.slide.is_none()
            && self.notes.is_empty()
    }

    /// One frame presented at `at`.
    pub fn tick(&mut self, at: Duration, cap: u32) {
        let lists = self
            .anims
            .iter_mut()
            .map(|(_, l)| l)
            .chain(self.ghosts.iter_mut().map(|g| &mut g.anims));
        for list in lists {
            for a in list.iter_mut() {
                a.timeline.tick(at, cap);
            }
        }
        for n in &mut self.notes {
            n.tick(at, cap);
        }
        self.zoom.tick(at, cap);
    }

    /// After a frame (KWin's `postPaintScreen`): drops what has ended;
    /// whether anything still runs.
    pub fn prune(&mut self) -> bool {
        for (_, list) in &mut self.anims {
            list.retain(Anim::active);
        }
        self.anims.retain(|(_, l)| !l.is_empty());
        for g in &mut self.ghosts {
            g.anims.retain(Anim::active);
            if g.anims.is_empty()
                && let Some((w, _)) = &g.deco
            {
                keep(w, None);
            }
        }
        self.notes.retain(super::notify::Note::alive);
        let notes = &self.notes;
        self.ghosts
            .retain(|g| !g.anims.is_empty() || notes.iter().any(|n| *n.key() == g.key));
        let fading: Vec<&Key> = self
            .anims
            .iter()
            .filter(|(_, l)| l.iter().any(|a| a.attr == Attr::CrossFade))
            .map(|(k, _)| k)
            .collect();
        self.previous.retain(|p| {
            p.waiting
                || fading
                    .iter()
                    .any(|k| matches!(k, Key::Window(w) if *w == p.window))
        });
        self.held_layers.retain(|(s, _)| {
            fading
                .iter()
                .any(|k| matches!(k, Key::Surface(x) if x == s))
        });
        if self.overview_out.as_ref().is_some_and(|o| o.closed()) {
            self.overview_out = None;
        }
        let anims = &self.anims;
        self.lamps.borrow_mut().retain(|k| {
            anims.iter().any(|(key, l)| {
                matches!(key, Key::Window(w) if *w == k.window)
                    && l.iter().any(|a| a.attr == Attr::Lamp)
            })
        });
        if self.slide.as_ref().is_some_and(|s| !s.moving()) {
            self.slide = None;
        }
        // Faded in: over. Faded out: black until the screens come back.
        if self.screen.as_ref().is_some_and(|f| !f.out && !f.moving()) {
            self.screen = None;
        }
        // Held `set()` animations draw the same every frame: no redraw.
        self.anims
            .iter()
            .any(|(_, l)| l.iter().any(|a| !a.timeline.done()))
            || !self.ghosts.is_empty()
            || self.overview_out.is_some()
            || self.slide.is_some()
            || self.screen.as_ref().is_some_and(|f| f.moving())
            || self.notes.iter().any(|n| n.moving())
            || self.zoom.moving()
    }

    /// The renderer context seen in the last frame.
    pub fn context(&self) -> Option<ContextId<GlesTexture>> {
        self.ctx.borrow().clone()
    }

    /// Notes the renderer's context (once), which snapshots for ghosts
    /// need (`render::scene_elements`, every frame).
    pub fn note_context(&self, renderer: &GlesRenderer) {
        let mut ctx = self.ctx.borrow_mut();
        if ctx.is_none() {
            *ctx = Some(renderer.context_id());
        }
    }

    /// The tint program for `v`, when it has a tint and the program
    /// compiled (once per renderer).
    fn tint(&self, renderer: &mut GlesRenderer, v: &Visual) -> Option<Tint> {
        if !v.tinted() {
            return None;
        }
        let mut cache = self.program.borrow_mut();
        let programs = cache.get_or_insert_with(|| compile_tints(renderer));
        programs.clone().map(|programs| Tint {
            programs,
            brightness: v.brightness as f32,
            saturation: v.saturation as f32,
            invert: if v.invert { 1.0 } else { 0.0 },
        })
    }
}

/// Compiles the tint programs (once per renderer; the caller keeps them).
pub fn compile_tints(renderer: &mut GlesRenderer) -> Option<TintPrograms> {
    let uniforms = [
        UniformName::new("brightness", UniformType::_1f),
        UniformName::new("saturation", UniformType::_1f),
        UniformName::new("invert", UniformType::_1f),
    ];
    let plain = renderer
        .compile_custom_texture_shader(TINT_FRAG, &uniforms)
        .inspect_err(|e| tracing::warn!("effect tint: {e}; drawing untinted"))
        .ok()?;
    Some(TintPrograms {
        plain,
        converting: compile_converting_tint(renderer),
    })
}

/// KWin's brightness and saturation (`ShaderTrait::AdjustSaturation`,
/// `Modulate`), in linear light with BT.709 luma.
const TINT_FRAG: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform float brightness;
uniform float saturation;
uniform float invert;

void main() {
    vec4 color = texture2D(tex, v_coords);
#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0);
#endif
    if (color.a > 0.0) {
        vec3 c = pow(clamp(color.rgb / color.a, 0.0, 1.0), vec3(2.2));
        float y = dot(c, vec3(0.2126, 0.7152, 0.0722));
        c = clamp(brightness * mix(vec3(y), c, saturation), 0.0, 1.0);
        vec3 e = pow(c, vec3(1.0 / 2.2));
        // The visible bell's `invert.frag`: turned over in gamma 2.2.
        e = mix(e, vec3(1.0) - e, invert);
        color.rgb = e * color.a;
    }
    color = color * alpha;

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

/// The tint programs: for an output in sRGB, and spliced into the colour
/// conversion (`color::SHADER`) for one that converts.
#[derive(Clone)]
pub struct TintPrograms {
    plain: GlesTexProgram,
    converting: Option<GlesTexProgram>,
}

#[derive(Clone)]
struct Tint {
    programs: TintPrograms,
    brightness: f32,
    saturation: f32,
    invert: f32,
}

/// KWin's order under colour management (`opengl/base.frag`): decode and
/// map to the output's light, then saturation with the output's luma, then
/// brightness, then tone-map and encode.
fn compile_converting_tint(renderer: &mut GlesRenderer) -> Option<GlesTexProgram> {
    let Some(src) = converting_tint_source() else {
        tracing::warn!("effect tint: the colour shader changed shape; tints stay unconverted");
        return None;
    };
    let names: Vec<_> = crate::color::uniform_names()
        .into_iter()
        .chain([
            UniformName::new("brightness", UniformType::_1f),
            UniformName::new("saturation", UniformType::_1f),
            UniformName::new("luma", UniformType::_3f),
            UniformName::new("invert", UniformType::_1f),
        ])
        .collect();
    renderer
        .compile_custom_texture_shader(src, &names)
        .inspect_err(|e| tracing::warn!("effect tint with colour conversion: {e}"))
        .ok()
}

fn converting_tint_source() -> Option<String> {
    const NITS: &str =
        "    vec3 nits = cm_matrix * decode(rgb, cm_src_tf, cm_src_params) + cm_offset;\n";
    let src = crate::color::SHADER;
    if !src.contains(NITS) || !src.contains("void main()") {
        return None;
    }
    let tint = "    nits = brightness * mix(vec3(dot(nits, luma)), nits, saturation);\n";
    // The visible bell's inversion, in the source's encoding.
    let invert = "    rgb = mix(rgb, vec3(1.0) - clamp(rgb, 0.0, 1.0), invert);\n";
    Some(
        src.replacen(
            "void main()",
            "uniform float brightness;\nuniform float saturation;\nuniform vec3 luma;\nuniform float invert;\n\nvoid main()",
            1,
        )
        .replacen(NITS, &format!("{invert}{NITS}{tint}"), 1),
    )
}

/// The element an effect draws: a texture element mapped by the visual's
/// affine map, optionally tinted.
pub struct FxElement {
    inner: FxInner,
    tint: Option<Tint>,
    /// A window surface's rounded bottom corners (`wm::corners`).
    round: Option<Round>,
}

/// Where a window surface's corners are clipped, and what a pixel an arc
/// crosses is drawn from.
#[derive(Clone, Debug)]
struct Round {
    clip: Clip,
    pixel: Pixel,
}

#[derive(Clone, Debug)]
enum Pixel {
    Texture(GlesTexture, Transform),
    Solid(Color32F),
}

/// The clip of a window surface element `e` (not yet mapped) whose frame
/// is `frame` with bottom radius `radius` (output pixels; the top corners'
/// too if `top`), if it reaches a corner.
fn round_of(
    e: &WaylandSurfaceRenderElement<GlesRenderer>,
    scale: Scale<f64>,
    frame: Rectangle<i32, Physical>,
    radius: i32,
    top: bool,
) -> Option<Round> {
    let geo = e.geometry(scale);
    if !corners::meets_corners(geo, frame, radius, top) {
        return None;
    }
    let pixel = match e.texture() {
        WaylandSurfaceTexture::Texture(t) => Pixel::Texture(t.clone(), e.transform()),
        WaylandSurfaceTexture::SolidColor(c) => Pixel::Solid(*c),
    };
    Some(Round {
        clip: Clip {
            geo,
            frame,
            radius,
            top,
        },
        pixel,
    })
}

/// Gives the element `push_mapped` just pushed its clip.
fn set_round(out: &mut Elements, round: Option<Round>) {
    if let Some(CaelumElement::Fx(f)) = out.last_mut() {
        f.round = round;
    }
}

enum FxInner {
    Surface(RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>),
    Held(RescaleRenderElement<TextureRenderElement<GlesTexture>>),
    /// Clipped (a sliding popup, `damagedLogicalArea`).
    SurfaceCrop(CropRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>),
    HeldCrop(CropRenderElement<RescaleRenderElement<TextureRenderElement<GlesTexture>>>),
    Memory(RescaleRenderElement<MemoryRenderBufferRenderElement<GlesRenderer>>),
    Solid(RescaleRenderElement<SolidColorRenderElement>),
    /// A whole output turning (`screentransform`, `wm::turn`).
    Turn(super::turn::Turned),
    /// A window in a magic lamp (`wm::lamp`).
    Lamp(super::lamp::Lamped),
}

macro_rules! each {
    ($s:expr, $e:ident => $body:expr) => {
        match &$s.inner {
            FxInner::Surface($e) => $body,
            FxInner::Held($e) => $body,
            FxInner::SurfaceCrop($e) => $body,
            FxInner::HeldCrop($e) => $body,
            FxInner::Memory($e) => $body,
            FxInner::Solid($e) => $body,
            FxInner::Turn($e) => $body,
            FxInner::Lamp($e) => $body,
        }
    };
}

impl Element for FxElement {
    fn id(&self) -> &Id {
        each!(self, e => e.id())
    }

    fn current_commit(&self) -> CommitCounter {
        each!(self, e => e.current_commit())
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        each!(self, e => e.src())
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        each!(self, e => e.geometry(scale))
    }

    fn transform(&self) -> Transform {
        each!(self, e => e.transform())
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        each!(self, e => e.damage_since(scale, commit))
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let opaque = each!(self, e => e.opaque_regions(scale));
        match &self.round {
            Some(r) => r.clip.opaque(self.geometry(scale), opaque),
            None => opaque,
        }
    }

    fn alpha(&self) -> f32 {
        each!(self, e => e.alpha())
    }

    fn kind(&self) -> Kind {
        each!(self, e => e.kind())
    }
}

/// Clips the effect elements `out[start..]` to `clip` (output physical);
/// what falls outside goes.
fn crop_from(out: &mut Elements, start: usize, clip: Rectangle<i32, Physical>, scale: Scale<f64>) {
    let tail: Vec<_> = out.drain(start..).collect();
    for e in tail {
        let CaelumElement::Fx(FxElement { inner, tint, .. }) = e else {
            out.push(e);
            continue;
        };
        let inner = match inner {
            FxInner::Surface(e) => {
                CropRenderElement::from_element(e, scale, clip).map(FxInner::SurfaceCrop)
            }
            FxInner::Held(e) => {
                CropRenderElement::from_element(e, scale, clip).map(FxInner::HeldCrop)
            }
            other => Some(other),
        };
        // Only popups and layer surfaces are cropped: none has rounded
        // corners (a crop would also move the clip's frame).
        if let Some(inner) = inner {
            out.push(CaelumElement::Fx(FxElement {
                inner,
                tint,
                round: None,
            }));
        }
    }
}

fn phys_rect(
    r: Rectangle<f64, Logical>,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) -> Rectangle<i32, Physical> {
    let a = phys(r.loc, out_geo, scale);
    let b = phys(r.loc + r.size.to_point(), out_geo, scale);
    Rectangle::new(a, (b - a).to_size())
}

/// Whether a layer surface has an effect running (`render.rs` then draws
/// it with [`layer_elements`]).
pub fn layer_animates(scene: &Scene, surface: &WlSurface) -> bool {
    scene.wm.fx.touches(&Key::Surface(surface.clone()))
}

/// A layer surface with its effect (frame `geo`, global logical), top
/// first: its popups as they are, then the surface tree mapped by its
/// visual, clipped to its own place while it slides.
pub fn layer_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    surface: &WlSurface,
    geo: Rectangle<i32, Logical>,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Elements,
) {
    for (popup, offset) in PopupManager::popups_for_surface(surface) {
        let alpha = surface_opacity(scene, popup.wl_surface());
        if alpha <= 0.0 {
            continue;
        }
        let loc = phys(
            (geo.loc + offset - popup.geometry().loc).to_f64(),
            out_geo,
            scale,
        );
        out.extend(
            render_elements_from_surface_tree::<_, WaylandSurfaceRenderElement<GlesRenderer>>(
                renderer,
                popup.wl_surface(),
                loc,
                scale,
                alpha,
                Kind::Unspecified,
            )
            .into_iter()
            .map(CaelumElement::from),
        );
    }
    layer_surface_elements(renderer, scene, surface, geo, out_geo, scale, out);
}

/// A layer surface's own tree (no popups) mapped by its visual (frame
/// `geo`, global logical), clipped to its own place while it slides.
pub fn layer_surface_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    surface: &WlSurface,
    geo: Rectangle<i32, Logical>,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Elements,
) {
    let fx = &scene.wm.fx;
    let key = Key::Surface(surface.clone());
    let frame = geo.to_f64();
    let v = fx.visual(&key, frame.size);
    if v.opacity <= 0.0 {
        return;
    }
    let shown = v.rect(frame);
    let origin = phys(shown.loc, out_geo, scale);
    let tint = fx.tint(renderer, &v);
    let start = out.len();
    // `blendchanges`: the old look over the new.
    let held = v
        .crossfade
        .zip(fx.held_layers.iter().find(|(s, _)| s == surface));
    if let Some((p, (_, snap))) = held {
        held_elements(
            snap,
            shown,
            v.opacity * (1.0 - p),
            &tint,
            out_geo,
            scale,
            out,
        );
        if p <= 0.0 {
            return;
        }
    }
    let elems: Vec<WaylandSurfaceRenderElement<GlesRenderer>> = render_elements_from_surface_tree(
        renderer,
        surface,
        origin,
        scale,
        v.opacity as f32,
        Kind::Unspecified,
    );
    let s = Scale::from((v.sx, v.sy));
    for e in elems {
        push_mapped(out, CaelumElement::from(e), origin, s, &tint);
    }
    if fx.list(&key).iter().any(|a| a.tag == Tag::SlideIn) {
        crop_from(
            out,
            start,
            slide_crop(surface, frame, out_geo.to_f64(), out_geo, scale),
            scale,
        );
    }
}

/// The part of a surface of frame `frame` on `screen` shown while it
/// slides, on the output at `out_geo` (output physical;
/// `effects::slide_clip`).
fn slide_crop(
    surface: &WlSurface,
    frame: Rectangle<f64, Logical>,
    screen: Rectangle<f64, Logical>,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) -> Rectangle<i32, Physical> {
    let line = super::effects::slide_line(surface, frame, screen);
    let clip = super::effects::slide_clip(frame, screen, line);
    phys_rect(clip, out_geo, scale)
}

/// Whether `blendchanges` holds the old look of layer surface `surface`.
pub fn layer_blends(scene: &Scene, surface: &WlSurface) -> bool {
    scene.wm.fx.held_layers.iter().any(|(s, _)| s == surface)
}

/// A panel or the desktop while `blendchanges` holds its old look (root
/// at `loc`, output-local physical): the old look at the blend's progress
/// over the new, which shows only once the blend starts (as a window's).
pub fn layer_blend_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    surface: &WlSurface,
    loc: Point<i32, Physical>,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Elements,
) {
    let fx = &scene.wm.fx;
    let Some((_, snap)) = fx.held_layers.iter().find(|(s, _)| s == surface) else {
        return;
    };
    let key = Key::Surface(surface.clone());
    let p = fx.visual(&key, snap.frame.size).crossfade.unwrap_or(1.0);
    let at = loc.to_f64().to_logical(scale) + out_geo.loc.to_f64();
    held_elements(
        snap,
        Rectangle::new(at, snap.frame.size),
        1.0 - p,
        &None,
        out_geo,
        scale,
        out,
    );
    if p > 0.0 {
        out.extend(
            render_elements_from_surface_tree::<_, WaylandSurfaceRenderElement<GlesRenderer>>(
                renderer,
                surface,
                loc,
                scale,
                1.0,
                Kind::Unspecified,
            )
            .into_iter()
            .map(CaelumElement::from),
        );
    }
}

/// Draws an [`FxElement`] with the GLES renderer (`ThumbDraw::draw_fx`).
pub fn draw_gles(
    e: &FxElement,
    frame: &mut GlesFrame<'_, '_>,
    src: Rectangle<f64, Buffer>,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    opaque_regions: &[Rectangle<i32, Physical>],
) -> Result<(), GlesError> {
    if let Some(t) = &e.tint {
        frame.override_default_tex_program(
            t.programs.plain.clone(),
            vec![
                Uniform::new("brightness", t.brightness),
                Uniform::new("saturation", t.saturation),
                Uniform::new("invert", t.invert),
            ],
        );
    }
    let r = draw_clipped(e, frame, src, dst, damage, opaque_regions, None);
    if e.tint.is_some() {
        frame.clear_tex_program_override();
    }
    r
}

/// Draws `e`'s element over `damage` with the frame's texture program, its
/// window's rounded corners clipped when it has them: pixels an arc
/// crosses with the element's alpha times KWin's coverage. `solid`: a fill
/// drawn in place of the element (a converted solid colour).
fn draw_clipped(
    e: &FxElement,
    frame: &mut GlesFrame<'_, '_>,
    src: Rectangle<f64, Buffer>,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    opaque_regions: &[Rectangle<i32, Physical>],
    solid: Option<Color32F>,
) -> Result<(), GlesError> {
    let draw = |frame: &mut GlesFrame<'_, '_>,
                px: &[Rectangle<i32, Physical>],
                opaque: &[Rectangle<i32, Physical>],
                coverage: f32| {
        if let Some(col) = solid {
            return frame.draw_solid(dst, px, col * coverage);
        }
        if coverage >= 1.0 {
            return each!(e, inner => RenderElement::<GlesRenderer>::draw(
                inner, frame, src, dst, px, opaque
            ));
        }
        let alpha = Element::alpha(e) * coverage;
        match e.round.as_ref().map(|r| &r.pixel) {
            Some(Pixel::Texture(t, transform)) => {
                frame.render_texture_from_to(t, src, dst, px, &[], *transform, alpha, None, &[])
            }
            Some(Pixel::Solid(col)) => frame.draw_solid(dst, px, *col * alpha),
            None => Ok(()),
        }
    };
    let Some(round) = &e.round else {
        return draw(frame, damage, opaque_regions, 1.0);
    };
    let clipped = round.clip.draw(dst, damage, |part| match part {
        Part::Plain(px) => draw(frame, px, opaque_regions, 1.0),
        Part::Covered(px) => draw(frame, px, &[], 1.0),
        Part::Partial(px, c) => draw(frame, &[px], &[], c),
    })?;
    if !clipped {
        draw(frame, damage, opaque_regions, 1.0)?;
    }
    Ok(())
}

/// An effect's element on an output that converts colour (`color::Managed`):
/// solid fills convert on the CPU, textures through the conversion program,
/// with the tint spliced in when there is one.
pub fn draw_converted(
    e: &FxElement,
    c: &crate::color::Conversion,
    frame: &mut GlesFrame<'_, '_>,
    src: Rectangle<f64, Buffer>,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    opaque_regions: &[Rectangle<i32, Physical>],
) -> Result<(), GlesError> {
    let solid = match &e.inner {
        FxInner::Solid(r) => Some(r.element().color()),
        FxInner::Surface(r) => match r.element().texture() {
            WaylandSurfaceTexture::SolidColor(col) => Some(*col * r.element().alpha()),
            WaylandSurfaceTexture::Texture(_) => None,
        },
        _ => None,
    };
    if let Some(col) = solid {
        let col = c.params.convert_color(col);
        return draw_clipped(e, frame, src, dst, damage, opaque_regions, Some(col));
    }
    match e
        .tint
        .as_ref()
        .and_then(|t| Some((t, t.programs.converting.as_ref()?)))
    {
        Some((t, program)) => {
            let [lr, lg, lb] = c.params.luma().map(|v| v as f32);
            let mut uniforms = c.uniforms().to_vec();
            uniforms.extend([
                Uniform::new("brightness", t.brightness),
                Uniform::new("saturation", t.saturation),
                Uniform::new("luma", (lr, lg, lb)),
                Uniform::new("invert", t.invert),
            ]);
            frame.override_default_tex_program(program.clone(), uniforms);
        }
        // Untinted, or the spliced program failed: convert, untinted.
        None => frame.override_default_tex_program(c.program().clone(), c.uniforms().to_vec()),
    }
    let r = draw_clipped(e, frame, src, dst, damage, opaque_regions, None);
    frame.clear_tex_program_override();
    r
}

/// A texture drawn as it is, untinted and unclipped (a blurred background,
/// `protocols/blur.rs`).
pub fn plain(e: TextureRenderElement<GlesTexture>) -> CaelumElement<GlesRenderer> {
    CaelumElement::Fx(FxElement {
        inner: FxInner::Held(RescaleRenderElement::from_element(e, Point::default(), 1.0)),
        tint: None,
        round: None,
    })
}

/// A window bent by the magic lamp (`wm::lamp`), drawn as it is (its
/// tints are in its texture).
pub fn lamped(l: super::lamp::Lamped) -> CaelumElement<GlesRenderer> {
    CaelumElement::Fx(FxElement {
        inner: FxInner::Lamp(l),
        tint: None,
        round: None,
    })
}

/// A turning output's frame (`wm::turn`), drawn as it is.
pub fn turned(t: super::turn::Turned) -> CaelumElement<GlesRenderer> {
    CaelumElement::Fx(FxElement {
        inner: FxInner::Turn(t),
        tint: None,
        round: None,
    })
}

impl<R: super::thumb::ThumbDraw> RenderElement<R> for FxElement {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        R::draw_fx(self, frame, src, dst, damage, opaque_regions)
    }

    /// A transformed element is never scanned out.
    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

type Elements = Vec<CaelumElement<GlesRenderer>>;

fn phys(
    p: Point<f64, Logical>,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
) -> Point<i32, Physical> {
    (p - out_geo.loc.to_f64()).to_physical_precise_round(scale)
}

/// The rescale taking `frame` to `shown`, about `shown`'s corner.
fn stretch(frame: Rectangle<f64, Logical>, shown: Rectangle<f64, Logical>) -> Scale<f64> {
    let f = |a: f64, b: f64| if a > 0.0 { b / a } else { 1.0 };
    Scale::from((f(frame.size.w, shown.size.w), f(frame.size.h, shown.size.h)))
}

/// `e` scaled by `s` about `origin` (the shaken cursor's arrow).
pub(crate) fn push_scaled(
    out: &mut Elements,
    e: CaelumElement<GlesRenderer>,
    origin: Point<i32, Physical>,
    s: Scale<f64>,
) {
    push_mapped(out, e, origin, s, &None);
}

fn push_mapped(
    out: &mut Elements,
    e: CaelumElement<GlesRenderer>,
    origin: Point<i32, Physical>,
    s: Scale<f64>,
    tint: &Option<Tint>,
) {
    let inner = match e {
        CaelumElement::Surface(e) => {
            FxInner::Surface(RescaleRenderElement::from_element(e, origin, s))
        }
        CaelumElement::Memory(e) => {
            FxInner::Memory(RescaleRenderElement::from_element(e, origin, s))
        }
        CaelumElement::Solid(e) => FxInner::Solid(RescaleRenderElement::from_element(e, origin, s)),
        other => {
            out.push(other);
            return;
        }
    };
    out.push(CaelumElement::Fx(FxElement {
        inner,
        tint: tint.clone(),
        round: None,
    }));
}

/// A snapshot drawn into `shown` with `alpha`.
fn held_elements(
    snap: &Snapshot,
    shown: Rectangle<f64, Logical>,
    alpha: f64,
    tint: &Option<Tint>,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Elements,
) {
    let origin = phys(shown.loc, out_geo, scale);
    let s = stretch(snap.frame, shown);
    let root = shown.loc + (snap.root - snap.frame.loc);
    // The corners as they were clipped, mapped with the frame.
    let radius = (snap.radius as f64 * scale.x).round() as i32;
    let frame_px = Rectangle::new(origin, snap.frame.size.to_physical_precise_round(scale));
    for h in &snap.surfaces {
        let loc = phys(root + h.loc.to_f64(), out_geo, scale);
        let e = TextureRenderElement::from_static_texture(
            h.id.clone(),
            h.ctx.clone(),
            loc.to_f64(),
            h.texture.clone(),
            h.scale,
            h.transform,
            Some(alpha as f32),
            Some(h.src),
            Some(h.size),
            None,
            Kind::Unspecified,
        );
        let geo = e.geometry(scale);
        let round = corners::meets_corners(geo, frame_px, radius, snap.top).then(|| Round {
            clip: Clip {
                geo,
                frame: frame_px,
                radius,
                top: snap.top,
            },
            pixel: Pixel::Texture(h.texture.clone(), h.transform),
        });
        out.push(CaelumElement::Fx(FxElement {
            inner: FxInner::Held(RescaleRenderElement::from_element(e, origin, s)),
            tint: tint.clone(),
            round,
        }));
    }
}

/// `w`'s surface tree (no popups) with its root at `loc`.
fn surface_elements(
    renderer: &mut GlesRenderer,
    w: &Window,
    loc: Point<i32, Physical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Vec<WaylandSurfaceRenderElement<GlesRenderer>> {
    match w.underlying_surface() {
        WindowSurface::Wayland(t) => render_elements_from_surface_tree(
            renderer,
            t.wl_surface(),
            loc,
            scale,
            alpha,
            Kind::Unspecified,
        ),
        WindowSurface::X11(x) => {
            AsRenderElements::<GlesRenderer>::render_elements(x, renderer, loc, scale, alpha)
        }
    }
}

/// `w`'s frame (title bar included) for its window geometry `geo`.
pub fn frame_of(
    scene: &Scene,
    w: &Window,
    geo: Rectangle<i32, Logical>,
) -> Rectangle<f64, Logical> {
    let th = decoration::titlebar_height(scene.config, w);
    Rectangle::new(
        geo.loc - Point::from((0, th)),
        geo.size + Size::from((0, th)),
    )
    .to_f64()
}

/// What a closed window's title bar shows, kept while its ghost does: the
/// surfaces and role state a live window takes it from are gone or reset.
#[derive(Clone, Debug)]
pub struct Kept {
    pub size: Size<i32, Logical>,
    pub ssd: bool,
    /// Only a shadow (`decoration::shadow_only`).
    pub shadow: bool,
    pub title: String,
    pub app_id: String,
}

#[derive(Default)]
struct KeptCell(RefCell<Option<Kept>>);

/// What was kept for the closed window `w` (`None`: it is not closed).
pub fn kept(w: &Window) -> Option<Kept> {
    w.user_data()
        .get::<KeptCell>()
        .and_then(|k| k.0.borrow().clone())
}

/// `w`'s client size (window geometry), or what it was when it closed.
pub fn client_size(w: &Window) -> Size<i32, Logical> {
    kept(w).map_or_else(|| w.geometry().size, |k| k.size)
}

/// Keeps what `w`'s title bar shows (`None` forgets it).
pub fn keep(w: &Window, kept: Option<Kept>) {
    w.user_data().insert_if_missing(KeptCell::default);
    if let Some(k) = w.user_data().get::<KeptCell>() {
        *k.0.borrow_mut() = kept;
    }
}

/// The opacity an effect gives `surface` now (1 without one): a popup of a
/// layer surface, drawn outside the window stack.
pub fn surface_opacity(scene: &Scene, surface: &WlSurface) -> f32 {
    let fx = &scene.wm.fx;
    let key = Key::Surface(surface.clone());
    if !fx.touches(&key) {
        return 1.0;
    }
    fx.visual(&key, Size::from((1.0, 1.0))).opacity as f32
}

/// Whether `w` or one of its popups is animating.
pub fn animates(scene: &Scene, w: &Window) -> bool {
    let fx = &scene.wm.fx;
    if fx.bell.shows(w) {
        return true;
    }
    if fx.anims.is_empty() {
        return false;
    }
    fx.touches(&Key::Window(w.clone()))
        || fx.previous.iter().any(|p| p.window == *w)
        || w.wl_surface().is_some_and(|s| {
            PopupManager::popups_for_surface(&s)
                .any(|(p, _)| fx.touches(&Key::Surface(p.wl_surface().clone())))
        })
}

/// A live window drawn with its effects, top first: its popups (each with
/// its own), the previous frame of a cross-fade, its surfaces, its title bar.
#[allow(clippy::too_many_arguments)]
pub fn window_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    w: &Window,
    geo: Rectangle<i32, Logical>,
    extra_alpha: f64,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Elements,
) {
    let fx = &scene.wm.fx;
    fx.note_context(renderer);
    let frame = frame_of(scene, w, geo);
    let mut v = fx.visual(&Key::Window(w.clone()), frame.size);
    v.opacity *= extra_alpha;
    let flash = super::visible_bell::flash(scene.config, &fx.bell, w);
    v.invert = flash == Some(super::visible_bell::Flash::Invert);
    let root = geo.loc.to_f64() - w.geometry().loc.to_f64();

    // Popups, untransformed by the window's own effects (KWin draws them
    // as windows of their own).
    if let Some(surface) = w.wl_surface() {
        for (popup, offset) in PopupManager::popups_for_surface(&surface) {
            let pgeo = popup.geometry();
            let pframe = Rectangle::new(geo.loc.to_f64() + offset.to_f64(), pgeo.size.to_f64());
            let pv = fx.visual(&Key::Surface(popup.wl_surface().clone()), pframe.size);
            if pv.opacity <= 0.0 {
                continue;
            }
            let shown = pv.rect(pframe);
            let origin = phys(shown.loc, out_geo, scale);
            let loc = phys(shown.loc - pgeo.loc.to_f64(), out_geo, scale);
            let tint = fx.tint(renderer, &pv);
            let elems: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                render_elements_from_surface_tree(
                    renderer,
                    popup.wl_surface(),
                    loc,
                    scale,
                    pv.opacity as f32,
                    Kind::Unspecified,
                );
            let s = Scale::from((pv.sx, pv.sy));
            for e in elems {
                push_mapped(out, CaelumElement::Surface(e), origin, s, &tint);
            }
            // Its client shadow (`protocols/shadow.rs`).
            let alpha = pv.opacity as f32;
            for e in crate::protocols::shadow::popup_shadow(renderer, &popup, loc, scale, alpha) {
                push_mapped(out, e, origin, s, &tint);
            }
        }
    }

    if v.opacity <= 0.0 {
        return;
    }
    let start = out.len();
    let shown = v.rect(frame);
    let origin = phys(shown.loc, out_geo, scale);
    let s = Scale::from((v.sx, v.sy));
    let tint = fx.tint(renderer, &v);
    let previous = v.crossfade.zip(fx.previous.iter().find(|x| x.window == *w));
    if let Some((p, prev)) = previous {
        let alpha = v.opacity * (1.0 - p);
        let mut solids = prev.solids.borrow_mut();
        let deco = decoration::elements_of(
            renderer,
            &prev.deco,
            &mut solids,
            origin,
            scale,
            alpha as f32,
        );
        for e in deco {
            push_mapped(out, e, origin, stretch(prev.snap.frame, shown), &tint);
        }
        held_elements(&prev.snap, shown, alpha, &tint, out_geo, scale, out);
    }
    // KWin draws the new frame under the previous one only once it shows.
    if previous.is_none_or(|(p, _)| p > 0.0) {
        let loc = phys(shown.loc + (root - frame.loc), out_geo, scale);
        // Rounded bottom corners (`wm::corners`), mapped with the frame:
        // the surfaces are the toplevel's tree, no popups.
        let radius = (decoration::bottom_radius(scene.config, w) as f64 * scale.x).round() as i32;
        let top = decoration::top_rounded(scene.config, w);
        let frame_px = Rectangle::new(origin, frame.size.to_physical_precise_round(scale));
        for e in surface_elements(renderer, w, loc, scale, v.opacity as f32) {
            let round = round_of(&e, scale, frame_px, radius, top);
            push_mapped(out, CaelumElement::Surface(e), origin, s, &tint);
            set_round(out, round);
        }
        deco_elements(
            renderer, scene, w, None, origin, s, v.opacity, &tint, scale, out,
        );
        // The client's own shadow when Caelum draws no decoration
        // (`protocols/shadow.rs`).
        if !decoration::decorated(scene.config, w) {
            let alpha = v.opacity as f32;
            for e in crate::protocols::shadow::toplevel_shadow(renderer, w, loc, scale, alpha) {
                push_mapped(out, e, origin, s, &tint);
            }
        }
    }
    // A window with a slide (`slidingpopups`), clipped by its screen's
    // edge (KWin's `w->screen()`: the output under its frame's centre).
    if let Some(surface) = w.wl_surface()
        && fx
            .list(&Key::Window(w.clone()))
            .iter()
            .any(|a| a.tag == Tag::SlideIn)
    {
        let centre = frame.loc + Point::from((frame.size.w / 2.0, frame.size.h / 2.0));
        let screen = scene
            .space
            .output_under(centre)
            .next()
            .and_then(|o| scene.space.output_geometry(o))
            .unwrap_or(out_geo)
            .to_f64();
        crop_from(
            out,
            start,
            slide_crop(&surface, frame, screen, out_geo, scale),
            scale,
        );
    }
    // The visible bell's fill: the frame, in the colour.
    if let Some(super::visible_bell::Flash::Fill(col)) = flash {
        out.truncate(start);
        let px = phys_rect(shown, out_geo, scale);
        let buf = SolidColorBuffer::new(px.size.to_logical(1), col);
        out.push(CaelumElement::Solid(SolidColorRenderElement::from_buffer(
            &buf,
            px.loc,
            1.0,
            v.opacity as f32,
            Kind::Unspecified,
        )));
    }
    // `magiclamp`: drawn offscreen and bent.
    let lamp = fx
        .list(&Key::Window(w.clone()))
        .iter()
        .find(|a| a.attr == Attr::Lamp)
        .map(|a| a.at(0));
    if let Some(p) = lamp {
        super::lamp::push(
            renderer,
            &fx.lamps,
            w,
            frame,
            scene.pointer,
            p,
            start,
            out_geo,
            scale,
            out,
        );
    }
}

/// The title bar of `w` drawn at `origin` and mapped by `s`.
#[allow(clippy::too_many_arguments)]
fn deco_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    w: &Window,
    active: Option<bool>,
    origin: Point<i32, Physical>,
    s: Scale<f64>,
    alpha: f64,
    tint: &Option<Tint>,
    scale: Scale<f64>,
    out: &mut Elements,
) {
    if !decoration::decorated(scene.config, w) {
        return;
    }
    let active = active.unwrap_or(scene.active_window == Some(w));
    for e in decoration::elements_faded(
        renderer,
        scene.config,
        scene.wm,
        w,
        origin,
        scale,
        active,
        alpha as f32,
    ) {
        push_mapped(out, e, origin, s, tint);
    }
}

/// A ghost drawn with its effects.
pub fn ghost_elements(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    g: &Ghost,
    out_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    out: &mut Elements,
) {
    let mut v = fold(&g.anims, g.snap.frame.size);
    scene.wm.fx.apply_note(&g.key, &mut v);
    if v.opacity <= 0.0 {
        return;
    }
    let shown = v.rect(g.snap.frame);
    if !shown.overlaps(out_geo.to_f64()) {
        return;
    }
    let tint = scene.wm.fx.tint(renderer, &v);
    let start = out.len();
    held_elements(&g.snap, shown, v.opacity, &tint, out_geo, scale, out);
    if let Some(clip) = g.clip {
        crop_from(out, start, phys_rect(clip, out_geo, scale), scale);
    }
    if let Some((w, active)) = &g.deco {
        let origin = phys(shown.loc, out_geo, scale);
        let s = stretch(g.snap.frame, shown);
        deco_elements(
            renderer,
            scene,
            w,
            Some(*active),
            origin,
            s,
            v.opacity,
            &tint,
            scale,
            out,
        );
    }
    // The client's own shadow (`protocols/shadow.rs`), under the rest.
    if let Some(k) = &g.snap.shadow {
        let origin = phys(shown.loc, out_geo, scale);
        let s = stretch(g.snap.frame, shown);
        let at = phys(shown.loc + (k.frame.loc - g.snap.frame.loc), out_geo, scale);
        for e in crate::protocols::shadow::kept_elements(renderer, k, at, scale, v.opacity as f32) {
            push_mapped(out, e, origin, s, &tint);
        }
    }
}

/// The opacity `w` is drawn with: the switcher's highlight (1 when none)
/// times an X11 window's `_NET_WM_WINDOW_OPACITY`, which KWin applies to
/// the whole window, title bar included (`Window::opacity`).
pub fn alpha(scene: &Scene, w: &Window, now: Instant) -> f32 {
    let own = w.x11_surface().map_or(1.0, |x| x.opacity());
    (scene
        .wm
        .switcher_view
        .highlight_alpha(w, now)
        .unwrap_or(1.0)
        * own) as f32
}

/// Whether an effect draws `w` although it is not in the space.
fn shows_hidden(scene: &Scene, w: &Window, now: Instant) -> bool {
    scene.wm.switcher_view.highlight_shows(w, now) || scene.wm.fx.touches(&Key::Window(w.clone()))
}

/// One thing to draw in the window stack.
pub enum Drawn {
    Window(Window, Rectangle<i32, Logical>),
    Ghost(usize),
}

impl Drawn {
    fn window(&self) -> Option<&Window> {
        match self {
            Drawn::Window(w, _) => Some(w),
            Drawn::Ghost(_) => None,
        }
    }
}

/// The windows to draw on an output of size `output`, top first: the
/// space's, hidden windows an effect shows (each just below the nearest
/// drawn window above it in the stack), and ghosts where their windows
/// were. A desktop slide moves each window with its desktop.
pub fn draw_order(scene: &Scene, now: Instant, output: Size<i32, Logical>) -> Vec<Drawn> {
    let moved =
        |w: &Window, geo: Rectangle<i32, Logical>| match super::slide::offset(scene, w, output) {
            Some(o) => Rectangle::new(geo.loc + o, geo.size),
            None => geo,
        };
    let mut out: Vec<Drawn> = scene
        .space
        .elements()
        .rev()
        .filter_map(|w| {
            Some(Drawn::Window(
                w.clone(),
                moved(w, scene.space.element_geometry(w)?),
            ))
        })
        .collect();
    let position = |out: &[Drawn], w: &Window| out.iter().position(|d| d.window() == Some(w));
    // Below the unmanaged windows on top (override-redirect).
    let top = |out: &[Drawn]| {
        out.iter()
            .position(|d| d.window().is_none_or(|w| scene.wm.stack.contains(w)))
            .unwrap_or(out.len())
    };
    let extra: Vec<&Window> = scene
        .wm
        .hidden
        .iter()
        .filter(|w| shows_hidden(scene, w, now) || super::slide::shown_hidden(scene, w))
        .collect();
    for h in extra {
        let Some(loc) = WmData::get(h).saved_loc.get() else {
            continue;
        };
        let geo = moved(h, Rectangle::new(loc, h.geometry().size));
        let above = scene.wm.stack.iter().position(|w| w == h).and_then(|i| {
            scene.wm.stack[i + 1..]
                .iter()
                .find_map(|above| position(&out, above))
        });
        let at = match above {
            Some(p) => p + 1,
            None => top(&out),
        };
        out.insert(at, Drawn::Window(h.clone(), geo));
    }
    let mut bottom = Vec::new();
    for (i, g) in scene.wm.fx.ghosts.iter().enumerate() {
        let at = match &g.place {
            Place::Below(above) => match above.iter().find_map(|a| position(&out, a)) {
                Some(p) => p + 1,
                None => top(&out),
            },
            Place::Above(parent) => match position(&out, parent) {
                Some(p) => p,
                None => continue,
            },
            Place::Top => 0,
            Place::Bottom(rank) => {
                bottom.push((*rank, i));
                continue;
            }
        };
        out.insert(at, Drawn::Ghost(i));
    }
    // The held desktop under every window, wallpaper lowest.
    bottom.sort_unstable();
    out.extend(bottom.into_iter().map(|(_, i)| Drawn::Ghost(i)));
    out
}

impl crate::state::State {
    /// After a frame: drops finished effects; whether one is still moving
    /// (the output then draws again).
    pub fn wm_fx_frame(&mut self) -> bool {
        let now = Instant::now();
        self.wm.switcher_view.prune(now, &self.wm.stack);
        self.fx_note_expire();
        let fx = self.wm.fx.prune();
        let overview = self.wm.overview.as_ref().is_some_and(|o| o.moving());
        let shake = self.wm.fx.shake.moving(now);
        self.wm.fx.shake.settle(now);
        let bouncing = self.wm.fx.startups.active();
        // A finished turn's output shows the plain frame once more (KWin
        // drops it in `prePaintScreen` and paints as usual).
        let done: Vec<_> = self
            .wm
            .fx
            .turns
            .iter()
            .filter(|t| !t.moving())
            .map(|t| t.output().clone())
            .collect();
        self.wm.fx.turns.retain(|t| t.moving());
        for o in &done {
            self.queue_redraw(o);
        }
        let turning = !self.wm.fx.turns.is_empty();
        let osd = self.wm_osd_frame();
        self.wm.switcher_view.animating(now)
            || fx
            || overview
            || shake
            || bouncing
            || turning
            || osd
    }

    /// A frame of `refresh_mhz` is about to be drawn for `target`.
    pub fn wm_fx_tick(&mut self, target: Duration, refresh_mhz: i32) {
        let cap = max_step(refresh_mhz);
        self.wm.fx.tick(target, cap);
        let open = self.wm.overview.as_mut();
        for ov in open.into_iter().chain(self.wm.fx.overview_out.as_mut()) {
            ov.motion.tick(target, cap);
            ov.dim.tick(target, cap);
        }
        if let Some(slide) = &mut self.wm.fx.slide {
            slide.tick(target, cap);
        }
        if let Some(fade) = &mut self.wm.fx.screen {
            fade.timeline.tick(target, cap);
        }
        self.wm.fx.startups.tick(target, cap);
        for t in &mut self.wm.fx.turns {
            t.timeline.tick(target, cap);
        }
        self.wm.fx.osd.tick(target, cap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hold keeps its look when the client uploads into the same
    /// texture (Smithay's same-size shm path), and the copy is texel for
    /// texel (orientation included).
    #[test]
    fn owned_snapshot_survives_an_upload_in_place() {
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::renderer::{ExportMem, ImportMem};
        let Some((mut r, _gbm)) = crate::color::tests::gl() else {
            eprintln!("no render node: skipped");
            return;
        };
        let (w, h) = (3, 2);
        // Rows top to bottom, each texel distinct (RGBA in memory).
        let old: Vec<u8> = (0..w * h)
            .flat_map(|i| [10 * i as u8, 200 - 20 * i as u8, 40 + 30 * i as u8, 255])
            .collect();
        let new = vec![7u8; old.len()];
        let size = Size::<i32, Buffer>::from((w, h));
        let full = Rectangle::from_size(size);
        let texture = r
            .import_memory(&old, Fourcc::Abgr8888, size, false)
            .unwrap();
        let read = |r: &mut GlesRenderer, t: &GlesTexture| {
            let m = r.copy_texture(t, full, Fourcc::Abgr8888).unwrap();
            r.map_texture(&m).unwrap().to_vec()
        };
        let before = read(&mut r, &texture);
        let ctx = r.context_id();
        let held = |t: &GlesTexture| Held {
            id: Id::new(),
            texture: t.clone(),
            ctx: ctx.clone(),
            loc: (0, 0).into(),
            src: Rectangle::from_size((w as f64, h as f64).into()),
            size: (w, h).into(),
            scale: 1,
            transform: Transform::Normal,
        };
        let snap = |t: &GlesTexture| Snapshot {
            surfaces: vec![held(t)],
            root: (0.0, 0.0).into(),
            frame: Rectangle::from_size((w as f64, h as f64).into()),
            radius: 0,
            top: false,
            shadow: None,
        };
        let shared = snap(&texture);
        let owned = snap(&texture).owned(&mut r);
        assert_eq!(read(&mut r, &owned.surfaces[0].texture), before);
        r.update_memory(&texture, &new, full).unwrap();
        assert_eq!(read(&mut r, &shared.surfaces[0].texture), new);
        assert_eq!(read(&mut r, &owned.surfaces[0].texture), before);
    }

    #[test]
    fn converting_tint_follows_kwin_order() {
        let src = converting_tint_source().expect("anchors present");
        // Decode and map to the output first, tint in its light, then
        // tone-map and encode (base.frag's order).
        let nits = src.find("vec3 nits =").unwrap();
        let tint = src.find("nits = brightness * mix(").unwrap();
        let encode = src.find("rgb = encode(tonemap(nits)").unwrap();
        assert!(nits < tint && tint < encode);
        for n in ["brightness", "saturation", "luma", "cm_matrix"] {
            assert!(src.contains(&format!(" {n};")), "{n} declared");
        }
    }

    #[test]
    fn luma_of_srgb_output_is_rec709() {
        let d = crate::color::Description::srgb();
        let p = crate::color::Params::new(&d, &d, crate::color::Intent::Perceptual);
        let [r, g, b] = p.luma();
        assert!(
            (r - 0.2126).abs() < 1e-3 && (g - 0.7152).abs() < 1e-3 && (b - 0.0722).abs() < 1e-3
        );
    }

    #[test]
    fn tween_runs_and_retargets_from_its_current_value() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut t = Tween::new(1.0, 0.0, t0, ms(150), Curve::Linear);
        assert_eq!(t.value(t0), 1.0);
        assert!((t.value(t0 + ms(75)) - 0.5).abs() < 1e-9);
        assert!(t.done(t0 + ms(150)) && t.value(t0 + ms(400)) == 0.0);
        t.retarget(t0 + ms(75), 1.0, ms(150));
        assert!((t.value(t0 + ms(75)) - 0.5).abs() < 1e-9);
        assert!((t.value(t0 + ms(150)) - 0.75).abs() < 1e-9);
        assert!(Tween::new(0.0, 1.0, t0, Duration::ZERO, Curve::Linear).done(t0));
    }

    /// The user's 239.76 Hz: 4 whole ms a frame, so 200 ms take 50
    /// frames after the first.
    #[test]
    fn timeline_counts_whole_milliseconds_per_frame() {
        let period = Duration::from_nanos(4_170_838);
        let mut t = Timeline::new(200, Curve::Linear);
        let mut at = Duration::from_secs(100);
        t.tick(at, max_step(239_760));
        assert_eq!(t.elapsed, 0);
        let mut frames = 0;
        while !t.done() {
            at += period;
            t.tick(at, max_step(239_760));
            frames += 1;
        }
        assert_eq!(frames, 50);
        // A stall advances one capped step, never the wall time.
        let mut t = Timeline::new(200, Curve::Linear);
        t.tick(at, 16);
        t.tick(at + Duration::from_secs(1), 16);
        assert_eq!(t.elapsed, 16);
        assert_eq!(max_step(60_000), 16);
        assert_eq!(max_step(30_000), 33);
    }

    #[test]
    fn redirect_keeps_the_value_and_runs_back() {
        let mut t = Timeline::new(250, Curve::InCubic);
        let at = Duration::from_secs(1);
        t.tick(at, 16);
        t.tick(at + Duration::from_millis(16), 16);
        let v = t.value();
        // M1: no jump at the switch; then the value runs back down the
        // same curve (M2: InCubic backward is OutCubic from the far end).
        t.set_backward(true);
        assert!((t.value() - v).abs() < 1e-12);
        t.tick(at + Duration::from_millis(24), 16);
        assert!((t.value() - Curve::InCubic.ease(8.0 / 250.0)).abs() < 1e-12);
        // A finished time line redirected runs the whole way back.
        let mut t = Timeline::new(10, Curve::Linear);
        t.tick(at, 16);
        t.tick(at + Duration::from_millis(16), 16);
        assert!(t.done() && t.value() == 1.0);
        t.set_backward(true);
        assert!(!t.done() && t.value() == 1.0);
    }

    #[test]
    fn curves_match_qt() {
        for c in [
            Curve::Linear,
            Curve::InCubic,
            Curve::OutCubic,
            Curve::InOutCubic,
            Curve::OutQuart,
            Curve::InOutSine,
        ] {
            assert!(c.ease(0.0).abs() < 1e-12 && (c.ease(1.0) - 1.0).abs() < 1e-12);
        }
        assert!((Curve::OutCubic.ease(0.5) - 0.875).abs() < 1e-12);
        assert!((Curve::InOutCubic.ease(0.25) - 0.0625).abs() < 1e-12);
        assert!((Curve::InOutSine.ease(0.5) - 0.5).abs() < 1e-12);
        // InOutCubic is symmetric.
        for i in 0..=20 {
            let t = i as f64 / 20.0;
            let c = Curve::InOutCubic;
            assert!((c.ease(1.0 - t) - (1.0 - c.ease(t))).abs() < 1e-12);
        }
    }

    /// KWin's scale-in at its start: 0.8 of the frame about its centre.
    #[test]
    fn fold_scales_about_the_centre() {
        let tl = Timeline::new(200, Curve::OutCubic);
        let anims = [
            Anim::new(Tag::ScaleIn, Attr::Scale, [0.8; 2], [1.0; 2], tl.clone()),
            Anim::new(Tag::ScaleIn, Attr::Opacity, [0.0; 2], [1.0; 2], tl),
        ];
        let frame = Rectangle::<f64, Logical>::new((100.0, 50.0).into(), (400.0, 300.0).into());
        let v = fold(&anims, frame.size);
        assert_eq!(v.opacity, 0.0);
        let r = v.rect(frame);
        assert!((r.size.w - 320.0).abs() < 1e-9 && (r.size.h - 240.0).abs() < 1e-9);
        assert!((r.loc.x + r.size.w / 2.0 - 300.0).abs() < 1e-9);
        assert!((r.loc.y + r.size.h / 2.0 - 200.0).abs() < 1e-9);
    }

    /// slidingpopups reads the edge at each paint: the same time line, a
    /// new edge, the rest of the way from there; it fades only when the
    /// slide is shorter than the window across that edge.
    #[test]
    fn slide_reads_its_edge_at_each_paint() {
        use super::super::effects::Edge;
        let tl = Timeline::new(200, Curve::OutCubic);
        let size = Size::<f64, Logical>::from((400.0, 200.0));
        let anims = [Anim::new(
            Tag::SlideIn,
            Attr::Slide(Edge::Top),
            [144.0; 2],
            [0.0; 2],
            tl.clone(),
        )];
        let v = fold_with(&anims, size, None);
        assert_eq!((v.tx, v.ty, v.opacity), (0.0, -144.0, 0.0));
        let v = fold_with(&anims, size, Some(Edge::Left));
        assert_eq!((v.tx, v.ty, v.opacity), (-144.0, 0.0, 0.0));
        let long = [Anim::new(
            Tag::SlideIn,
            Attr::Slide(Edge::Top),
            [300.0; 2],
            [0.0; 2],
            tl.clone(),
        )];
        let v = fold_with(&long, size, Some(Edge::Bottom));
        assert_eq!((v.tx, v.ty, v.opacity), (0.0, 200.0, 1.0));
        let v = fold_with(&long, size, Some(Edge::Right));
        assert_eq!((v.tx, v.ty, v.opacity), (300.0, 0.0, 0.0));
        let mut done = tl;
        done.finish();
        let settled = [Anim::new(
            Tag::SlideIn,
            Attr::Slide(Edge::Top),
            [144.0; 2],
            [0.0; 2],
            done,
        )];
        let v = fold_with(&settled, size, Some(Edge::Left));
        assert_eq!((v.tx, v.ty, v.opacity), (0.0, 0.0, 1.0));
    }

    /// maximize.js at its start: the old frame, from the new one.
    #[test]
    fn fold_size_and_translation_start_at_the_old_frame() {
        let old = Rectangle::<f64, Logical>::new((200.0, 100.0).into(), (800.0, 600.0).into());
        let new = Rectangle::<f64, Logical>::new((0.0, 0.0).into(), (2560.0, 1400.0).into());
        let tl = Timeline::new(250, Curve::OutCubic);
        let anims = [
            Anim::new(
                Tag::Maximize,
                Attr::Size,
                [old.size.w, old.size.h],
                [new.size.w, new.size.h],
                tl.clone(),
            ),
            Anim::new(
                Tag::Maximize,
                Attr::Translation,
                [
                    old.loc.x - new.loc.x - (new.size.w / 2.0 - old.size.w / 2.0),
                    old.loc.y - new.loc.y - (new.size.h / 2.0 - old.size.h / 2.0),
                ],
                [0.0, 0.0],
                tl,
            ),
        ];
        let r = fold(&anims, new.size).rect(new);
        assert!((r.loc.x - old.loc.x).abs() < 1e-9 && (r.loc.y - old.loc.y).abs() < 1e-9);
        assert!((r.size.w - old.size.w).abs() < 1e-9 && (r.size.h - old.size.h).abs() < 1e-9);
    }

    #[test]
    fn animation_time_follows_plasmas_speed() {
        assert_eq!(animation_time(1.0, 200), 200);
        assert_eq!(animation_time(0.5, 250), 125);
        assert_eq!(animation_time(0.0, 250), 1);
    }
}

//! KWin 6.8.4's default-on window effects, ported onto `wm::fx`: the same triggers, attributes,
//! durations and curves as the scripts in `src/plugins/*/contents/code`.
//!
//! Durations go through `animation_time`, so Plasma's animation speed
//! (`windows.animation_factor`) scales them as it scales KWin's. Each
//! effect runs while Plasma has it on (`effects`, kwinrc `[Plugins]`),
//! with its `[Effect-<id>]` settings, read at each start (§6.12).

use smithay::desktop::{PopupKind, Window, find_popup_root_surface, get_popup_toplevel_coords};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Scale, Size};
use smithay::wayland::compositor::{BufferAssignment, SurfaceAttributes, with_states};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;

use std::cell::{Cell, RefCell};

use smithay::desktop::{LayerSurface, WindowSurfaceType, layer_map_for_output};
use smithay::output::Output;
use smithay::wayland::shell::wlr_layer::Anchor;

use super::WmData;
use super::fx::{
    Anim, Attr, Curve, Ghost, Key, Place, Previous, Tag, Timeline, animation_time, snapshot,
};
use crate::protocols::kde_effects::{Slide, SlideLocation, slide_object, slide_of};
use crate::shell::decoration;
use crate::state::State;

/// `scale`: open and close (`Duration` 0 means 200).
const SCALE_MS: u32 = 200;
/// `squash`: minimize and restore.
const SQUASH_MS: u32 = 250;
/// `maximize` (and `fullscreen`).
const MAXIMIZE_MS: u32 = 250;
/// `fadingpopups`: in 150 ms, out four times that.
const POPUP_IN_MS: u32 = 150;
/// `windowaperture`: "show desktop".
const APERTURE_MS: u32 = 250;
/// `slidingpopups`: in and out (`SlideInTime`, `SlideOutTime` 0 → 200).
const SLIDE_MS: u32 = 200;
/// `magiclamp`: `AnimationDuration` 0 means 250.
const LAMP_MS: u32 = 250;

/// A configured time, or the effect's default for 0 (KWin's
/// `animationTime(time != 0 ? time : default)`).
fn or_default(ms: u32, default: u32) -> u32 {
    if ms == 0 { default } else { ms }
}
/// `QFontMetrics::height()` of Plasma's font per point size (Noto Sans:
/// ascent + descent = 1.362 em, at 96 dpi); the slide is 8 lines long.
const LINE_PER_PT: f64 = 1.362 * 96.0 / 72.0;
/// `logout`: the greeter fades in over 400 ms and out over 200.
const LOGOUT_IN_MS: u32 = 400;
const LOGOUT_OUT_MS: u32 = 200;
/// The shell's layer surfaces that `fadingpopups` would fade in Plasma
/// (menus, the OSD).
const FADING_LAYERS: &[&str] = &["caelum-window-menu", "caelum-desktop-menu", "caelum-osd"];

/// A layer surface has shown since its last unmap (`fx_layer_commit`).
struct LayerShown(Cell<bool>);

/// A surface's slide as `slidingpopups` keeps it (its `AnimationData`):
/// read when a new slide object lands in the surface's slot (KWin's
/// `slideOnShowHideChanged`, `keep_slide`) and when the surface shows
/// (`slide_shown`), kept when the client releases or unsets it. `fixed` is
/// the offset `setupAnimData` settles (-1 measured from the surface's own
/// edge), once measured.
#[derive(Default)]
struct KeptSlide {
    object: RefCell<Option<ObjectId>>,
    slide: Cell<Option<Slide>>,
    fixed: Cell<Option<f64>>,
}

/// `dialogparent`: a modal dialog's parent dims.
const DIALOG_PARENT_MS: u32 = 300;
/// `dimscreen`: everything but an authentication agent dims.
const DIM_SCREEN_MS: u32 = 250;
const DIM_SCREEN: f64 = 0.67;
/// `dimscreen.js` `authenticationAgents` (`windowClass`: X11 instance and
/// class, Wayland an empty instance and the app id), plus Caelum's agent.
const AUTH_AGENTS: &[&str] = &[
    "kdesu kdesu",
    "kdesudo kdesudo",
    "pinentry pinentry",
    "polkit-kde-authentication-agent-1 polkit-kde-authentication-agent-1",
    "polkit-kde-manager polkit-kde-manager",
    " org.kde.kdesu",
    " org.kde.polkit-kde-authentication-agent-1",
    "pinentry-qt org.gnupg.pinentry-qt",
    " caelum-polkit",
];

/// `offToCorners`' corner for each frame (0 top-left, 1 top-right,
/// 2 bottom-right, 3 bottom-left): each corner first takes the window
/// nearest to it, then the rest are dealt out, ⌈n/4⌉ to a corner, nearest
/// first (ties to the lower window).
pub fn aperture_corners(
    frames: &[Rectangle<f64, Logical>],
    s: Rectangle<f64, Logical>,
) -> Vec<usize> {
    let n = frames.len();
    let dist: Vec<[f64; 4]> = frames
        .iter()
        .map(|g| {
            let dl = g.loc.x + g.size.w - s.loc.x;
            let dr = s.loc.x + s.size.w - g.loc.x;
            let dt = g.loc.y + g.size.h - s.loc.y;
            let db = s.loc.y + s.size.h - g.loc.y;
            [dl + dt, dr + dt, dr + db, dl + db]
        })
        .collect();
    let mut closest: [Option<usize>; 4] = [None; 4];
    for (i, d) in dist.iter().enumerate() {
        let mut nearest = 0;
        for j in 1..4 {
            if d[j] < d[nearest] || (d[j] == d[nearest] && closest[j].is_none()) {
                nearest = j;
            }
        }
        if closest[nearest].is_none_or(|c| dist[c][nearest] > d[nearest]) {
            closest[nearest] = Some(i);
        }
    }
    let mut corner: Vec<Option<usize>> = vec![None; n];
    let mut taken = [0; 4];
    for (c, w) in closest.iter().enumerate() {
        if let Some(w) = *w {
            corner[w] = Some(c);
            taken[c] = 1;
        }
    }
    let per = n.div_ceil(4);
    for (c, t) in taken.iter().enumerate() {
        for _ in *t..per {
            let best = (0..n)
                .filter(|&i| corner[i].is_none())
                .fold(None, |b: Option<usize>, i| match b {
                    Some(b) if dist[b][c] <= dist[i][c] => Some(b),
                    _ => Some(i),
                });
            let Some(b) = best else {
                break;
            };
            corner[b] = Some(c);
        }
    }
    corner.into_iter().map(|c| c.unwrap_or(0)).collect()
}

/// Where `offToCorners` sends frame `f`: its far corner to 1/16 of the
/// screen in from corner `c` (`Effect.Position` with `targetAnchor`, as a
/// translation). KWin measures the left and top targets from 0, not from
/// the screen's origin; so does this.
fn aperture_target(f: Rectangle<f64, Logical>, s: Rectangle<f64, Logical>, c: usize) -> [f64; 2] {
    let (xo, yo) = (s.size.w / 16.0, s.size.h / 16.0);
    let (tx, ax) = if c == 1 || c == 2 {
        (s.loc.x + s.size.w - xo, f.loc.x)
    } else {
        (xo, f.loc.x + f.size.w)
    };
    let (ty, ay) = if c > 1 {
        (s.loc.y + s.size.h - yo, f.loc.y)
    } else {
        (yo, f.loc.y + f.size.h)
    };
    [tx - ax, ty - ay]
}

/// KWin's `window.modal`: xdg-dialog's modal hint, or X11's
/// `_NET_WM_STATE_MODAL` (Smithay reads it as `is_popup`).
pub(crate) fn is_modal(w: &Window) -> bool {
    if let Some(t) = w.toplevel() {
        return with_states(t.wl_surface(), |s| {
            s.data_map
                .get::<XdgToplevelSurfaceData>()
                .is_some_and(|d| d.lock().is_ok_and(|d| d.modal))
        });
    }
    w.x11_surface().is_some_and(|x| x.is_popup())
}

/// `sessionquit` holds this long ("long enough for any shutdown"; plain
/// milliseconds, the script does not scale it).
const QUIT_HOLD_MS: u32 = 30_000;

/// `login.js`: the splash fades out over `animationTime(500)`.
const LOGIN_MS: u32 = 500;

/// Where a desktop layer surface stacks among held ones (KWin's
/// `desktopWindow`: the desktop over the wallpaper), `None` for others.
fn desktop_rank(namespace: &str) -> Option<u8> {
    match namespace {
        "caelum-desktop" => Some(0),
        "caelum-wallpaper" => Some(1),
        _ => None,
    }
}

/// The Plasma splash (`login.js`'s `windowClass` "ksplashqml ksplashqml":
/// on Wayland KWin's resource name is the executable, its class the app
/// id).
fn is_splash(w: &Window) -> bool {
    window_class(w) == "ksplashqml ksplashqml" || super::app_id(w) == "ksplashqml"
}

/// KWin's `windowClass`: "instance class" for X11, " app_id" for Wayland.
fn window_class(w: &Window) -> String {
    if let Some(x) = w.x11_surface() {
        return format!("{} {}", x.instance(), x.class());
    }
    format!(" {}", super::app_id(w))
}

fn both(v: f64) -> [f64; 2] {
    [v, v]
}

impl State {
    pub(super) fn fx_ms(&self, ms: u32) -> u32 {
        animation_time(self.config.windows.animation_factor, ms)
    }

    /// KWin's `hasActiveFullScreenEffect`: no window effect runs while the
    /// overview is up or the desktops slide.
    pub(super) fn fx_held(&self) -> bool {
        self.wm.overview.is_some()
            || self.wm.fx.overview_out.is_some()
            || self.wm.fx.slide.is_some()
    }

    /// `w`'s window geometry and frame (title bar included), where it is
    /// drawn: in the space, or at its saved place while hidden.
    pub(super) fn fx_frame(
        &self,
        w: &Window,
    ) -> Option<(Rectangle<i32, Logical>, Rectangle<f64, Logical>)> {
        let geo = self.space.element_geometry(w).or_else(|| {
            let loc = WmData::get(w).saved_loc.get()?;
            Some(Rectangle::new(loc, w.geometry().size))
        })?;
        let th = decoration::titlebar_height(&self.config, w);
        let frame = Rectangle::new(
            geo.loc - Point::from((0, th)),
            geo.size + Size::from((0, th)),
        )
        .to_f64();
        Some((geo, frame))
    }

    pub(super) fn fx_started(&mut self) {
        self.queue_redraw_all();
    }

    /// `scale.js` `slotWindowAdded`: a managed window maps.
    pub fn fx_window_added(&mut self, w: &Window) {
        self.fx_tints_added(w);
        if self.fx_held() || self.space.element_geometry(w).is_none() {
            return;
        }
        // scale.js's blacklist: the splash is the login effect's.
        if is_splash(w) {
            return;
        }
        // A slide grabs the window from scale.js (`slidingpopups`).
        let shown = w
            .wl_surface()
            .zip(self.fx_frame(w))
            .zip(self.fx_screen_of(w))
            .filter(|_| self.config.effects.slidingpopups.enabled);
        if let Some((edge, _)) =
            shown.and_then(|((s, (_, frame)), screen)| slide_shown(&s, frame, screen))
        {
            let key = Key::Window(w.clone());
            let tl = Timeline::new(self.fx_slide_in_ms(), Curve::OutCubic);
            let anims = self.fx_slide_anims(edge, tl);
            self.wm.fx.cancel(&key, Tag::SlideIn);
            self.wm.fx.animate(key, anims);
            self.fx_started();
            return;
        }
        let scale = &self.config.effects.scale;
        if !scale.enabled {
            return;
        }
        let from = scale.in_scale;
        let tl = Timeline::new(
            self.fx_ms(or_default(scale.duration_ms, SCALE_MS)),
            Curve::OutCubic,
        );
        self.wm.fx.animate(
            Key::Window(w.clone()),
            vec![
                Anim::new(Tag::ScaleIn, Attr::Scale, both(from), both(1.0), tl.clone()),
                Anim::new(Tag::ScaleIn, Attr::Opacity, both(0.0), both(1.0), tl),
            ],
        );
        self.fx_started();
    }

    /// `scale.js` `slotWindowClosed`: a managed window goes away. Called
    /// before it leaves the space; it stays drawn as a ghost from the
    /// textures it last showed.
    pub fn fx_window_closed(&mut self, w: &Window) {
        self.fx_tints_closed(w);
        let key = Key::Window(w.clone());
        if self.wm.fx.ghosts.iter().any(|g| g.key == key) {
            // Closed already when it unmapped (`fx_pre_commit`).
            return;
        }
        let mut anims = self.wm.fx.take(&key);
        self.wm.fx.previous.retain(|p| p.window != *w);
        if self.fx_held() || self.space.element_geometry(w).is_none() {
            return;
        }
        let Some(mut ghost) = self.fx_ghost(w) else {
            return;
        };
        // Held tints and the like end with the window (`keepAlive: false`).
        anims.retain(|a| a.tag != Tag::ScaleIn && !a.keep);
        // `login.js`: the splash fades (scale.js leaves it alone), or with
        // `FadeToBlack` darkens over the first half and fades over the
        // second.
        if is_splash(w) {
            let login = &self.config.effects.login;
            if !login.enabled {
                return;
            }
            let ms = self.fx_ms(LOGIN_MS);
            if login.fade_to_black {
                let dark = Timeline::new(ms, Curve::FirstHalf);
                let fade = Timeline::new(ms, Curve::SecondHalf);
                anims.push(Anim::new(
                    Tag::Login,
                    Attr::Brightness,
                    both(1.0),
                    both(0.0),
                    dark,
                ));
                anims.push(Anim::new(
                    Tag::Login,
                    Attr::Opacity,
                    both(1.0),
                    both(0.0),
                    fade,
                ));
            } else {
                let tl = Timeline::new(ms, Curve::Linear);
                anims.push(Anim::new(
                    Tag::Login,
                    Attr::Opacity,
                    both(1.0),
                    both(0.0),
                    tl,
                ));
            }
            ghost.anims = anims;
            self.wm.fx.ghosts.push(ghost);
            self.fx_started();
            return;
        }
        if let Some(surface) = w.wl_surface()
            && self.config.effects.slidingpopups.enabled
            && let Some(edge) = slide_edge(&surface)
        {
            let frame = ghost.snap.frame;
            self.fx_slide_out(&mut anims, edge);
            let screen = self.fx_screen_of(w);
            ghost.clip = Some(screen.map_or(frame, |sc| {
                slide_clip(frame, sc, slide_line(&surface, frame, sc))
            }));
            ghost.anims = anims;
            self.wm.fx.ghosts.push(ghost);
            self.fx_started();
            return;
        }
        let scale = &self.config.effects.scale;
        if !scale.enabled {
            return;
        }
        let to = scale.out_scale;
        let tl = Timeline::new(
            self.fx_ms(or_default(scale.duration_ms, SCALE_MS)),
            Curve::InCubic,
        );
        anims.push(Anim::new(
            Tag::ScaleOut,
            Attr::Scale,
            both(1.0),
            both(to),
            tl.clone(),
        ));
        anims.push(Anim::new(
            Tag::ScaleOut,
            Attr::Opacity,
            both(1.0),
            both(0.0),
            tl,
        ));
        ghost.anims = anims;
        self.wm.fx.ghosts.push(ghost);
        self.fx_started();
    }

    /// A surface is about to commit: a toplevel dropping its buffer is
    /// unmapping, which KWin treats as closing (the window goes; a later
    /// buffer maps a new one). Its textures are still there to keep.
    pub fn fx_pre_commit(&mut self, surface: &WlSurface) {
        let removed = with_states(surface, |s| {
            matches!(
                s.cached_state.get::<SurfaceAttributes>().pending().buffer,
                Some(BufferAssignment::Removed)
            )
        });
        if !removed {
            return;
        }
        if let Some(w) = self.wm_window_for_toplevel(surface) {
            self.fx_window_closed(&w);
        } else {
            self.fx_layer_closed(surface);
        }
    }

    /// Hook (`CompositorHandler::destroyed`, before Smithay unlinks the
    /// surface tree and the renderer drops its textures). A client that
    /// disconnects loses its surfaces before their roles (objects die in id
    /// order), so the close effects take their ghosts here, as KWin keeps a
    /// crashed client's last frame. Nothing to do when the role went first
    /// (a normal close). X11 windows close through the X11 WM.
    pub fn fx_surface_destroyed(&mut self, surface: &WlSurface) {
        match self.wm_window_for_toplevel(surface) {
            Some(w) if w.toplevel().is_some() => self.fx_window_closed(&w),
            Some(_) => {}
            None => match self.popups.find_popup(surface) {
                Some(popup) => self.fx_popup_closed(&popup),
                None => self.fx_layer_closed(surface),
            },
        }
    }

    /// A ghost of `w` as it is drawn now (no animations yet).
    fn fx_ghost(&self, w: &Window) -> Option<Ghost> {
        let ctx = self.wm.fx.context()?;
        let surface = w.wl_surface()?;
        let (geo, frame) = self.fx_frame(w)?;
        let root = geo.loc.to_f64() - w.geometry().loc.to_f64();
        let snap = snapshot(&surface, &ctx, root, frame)
            .rounded(
                decoration::bottom_radius(&self.config, w),
                decoration::top_rounded(&self.config, w),
            )
            .shadowed(crate::protocols::shadow::kept(&self.config, w, geo));
        if snap.surfaces.is_empty() {
            return None;
        }
        let place = match self.wm.stack.iter().position(|x| x == w) {
            Some(i) => Place::Below(self.wm.stack[i + 1..].to_vec()),
            None => Place::Top,
        };
        let deco = decoration::decorated(&self.config, w)
            .then(|| (w.clone(), self.active_window.as_ref() == Some(w)));
        if deco.is_some() {
            let kept = super::fx::Kept {
                size: geo.size,
                ssd: decoration::titlebar_height(&self.config, w) > 0,
                shadow: decoration::shadow_only(w),
                title: super::title(w),
                app_id: super::app_id(w),
            };
            super::fx::keep(w, Some(kept));
        }
        Some(Ghost {
            key: Key::Window(w.clone()),
            snap,
            deco,
            place,
            anims: Vec::new(),
            clip: None,
        })
    }

    /// `squash.js`: `w` was minimized (`on`) or restored. With no task
    /// manager icon (the user's panel has none) KWin squashes the frame
    /// into its own centre.
    pub fn fx_minimized(&mut self, w: &Window, on: bool) {
        self.fx_tints_minimized(w, on);
        if self.fx_held() {
            return;
        }
        self.fx_lamp(w, on);
        if !self.config.effects.squash {
            return;
        }
        let key = Key::Window(w.clone());
        let (this, other) = if on {
            (Tag::Minimize, Tag::Unminimize)
        } else {
            (Tag::Unminimize, Tag::Minimize)
        };
        if self.wm.fx.redirect(&key, other, true) {
            self.fx_started();
            return;
        }
        if self.wm.fx.redirect(&key, this, false) {
            self.fx_started();
            return;
        }
        let Some((_, frame)) = self.fx_frame(w) else {
            return;
        };
        let size = [frame.size.w, frame.size.h];
        let curve = if on { Curve::InCubic } else { Curve::OutCubic };
        let tl = Timeline::new(self.fx_ms(SQUASH_MS), curve);
        let (from, to) = if on {
            (size, both(0.0))
        } else {
            (both(0.0), size)
        };
        let (o_from, o_to) = if on { (1.0, 0.0) } else { (0.0, 1.0) };
        self.wm.fx.animate(
            key,
            vec![
                Anim::new(this, Attr::Size, from, to, tl.clone()),
                Anim::new(this, Attr::Opacity, both(o_from), both(o_to), tl),
            ],
        );
        self.fx_started();
    }

    /// `magiclamp`'s `slotWindowMinimized` and `slotWindowUnminimized`:
    /// a linear time line to the point (minimizing) or back from it; a
    /// lamp still running turns round.
    fn fx_lamp(&mut self, w: &Window, on: bool) {
        let lamp = &self.config.effects.magiclamp;
        if !lamp.enabled {
            return;
        }
        let ms = self.fx_ms(or_default(lamp.duration_ms, LAMP_MS));
        let key = Key::Window(w.clone());
        if !self.wm.fx.toggle(&key, Tag::Lamp) {
            let (from, to) = if on { (0.0, 1.0) } else { (1.0, 0.0) };
            let tl = Timeline::new(ms, Curve::Linear);
            self.wm.fx.animate(
                key,
                vec![Anim::new(Tag::Lamp, Attr::Lamp, both(from), both(to), tl)],
            );
        }
        self.fx_started();
    }

    /// `maximize.js` `onWindowMaximizedStateAboutToChange`: keeps the
    /// current frame for the cross-fade and starts it.
    pub fn fx_maximize_about_to_change(&mut self, w: &Window) {
        let Some(ctx) = self.wm.fx.context() else {
            return;
        };
        let (Some((geo, frame)), Some(surface)) = (self.fx_frame(w), w.wl_surface()) else {
            return;
        };
        if self.space.element_geometry(w).is_none() {
            return;
        }
        let key = Key::Window(w.clone());
        self.wm.fx.cancel(&key, Tag::Maximize);
        let root = geo.loc.to_f64() - w.geometry().loc.to_f64();
        let snap = snapshot(&surface, &ctx, root, frame).rounded(
            decoration::bottom_radius(&self.config, w),
            decoration::top_rounded(&self.config, w),
        );
        // The old title bar too (KWin's cache holds the whole window item).
        let scale = self
            .wm_output_of(w)
            .map_or(1.0, |o| o.current_scale().fractional_scale());
        let active = self.active_window.as_ref() == Some(w);
        let deco = decoration::pieces(&self.config, &self.wm, w, Scale::from(scale), active);
        self.wm.fx.previous.retain(|p| p.window != *w);
        self.wm.fx.previous.push(Previous {
            window: w.clone(),
            snap,
            waiting: true,
            deco,
            solids: Default::default(),
        });
        let ms = self.fx_ms(MAXIMIZE_MS);
        if !self.wm.fx.retarget(&key, Tag::CrossFade, both(1.0), ms) {
            let tl = Timeline::new(ms, Curve::OutCubic);
            self.wm.fx.animate(
                key,
                vec![Anim::new(
                    Tag::CrossFade,
                    Attr::CrossFade,
                    both(0.0),
                    both(1.0),
                    tl,
                )],
            );
        }
        self.fx_started();
    }

    /// `maximize.js` `onWindowMaximizedStateChanged`: the new frame landed;
    /// the frame moves from the old one to it.
    pub fn fx_maximize_changed(&mut self, w: &Window) {
        let Some(p) = self
            .wm
            .fx
            .previous
            .iter_mut()
            .find(|p| p.window == *w && p.waiting)
        else {
            return;
        };
        p.waiting = false;
        let old = p.snap.frame;
        let Some((_, new)) = self.fx_frame(w) else {
            return;
        };
        let ms = self.fx_ms(MAXIMIZE_MS);
        let tl = Timeline::new(ms, Curve::OutCubic);
        let key = Key::Window(w.clone());
        self.wm.fx.animate(
            key.clone(),
            vec![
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
                    both(0.0),
                    tl,
                ),
            ],
        );
        self.wm.fx.retarget(&key, Tag::CrossFade, both(1.0), ms);
        self.fx_started();
    }

    /// A commit of `w` with no configure outstanding: a maximize waiting
    /// for its new frame has it now.
    pub fn fx_frame_settled(&mut self, w: &Window) {
        if WmData::get(w).pending.get().is_none() {
            self.fx_maximize_changed(w);
        }
    }

    /// `fadingpopups.js` `slotWindowAdded` for a popup (an xdg popup or an
    /// X11 override-redirect window).
    pub fn fx_popup_added(&mut self, key: Key) {
        if self.fx_held() || !self.config.effects.fadingpopups {
            return;
        }
        let tl = Timeline::new(self.fx_ms(POPUP_IN_MS), Curve::Linear);
        self.wm.fx.animate(
            key,
            vec![Anim::new(
                Tag::FadeIn,
                Attr::Opacity,
                both(0.0),
                both(1.0),
                tl,
            )],
        );
        self.fx_started();
    }

    /// `fadingpopups.js` `slotWindowClosed` for an xdg popup of a window or
    /// of a layer surface (a panel's menu).
    pub fn fx_popup_closed(&mut self, popup: &PopupKind) {
        let key = Key::Surface(popup.wl_surface().clone());
        if self.wm.fx.ghosts.iter().any(|g| g.key == key) {
            return;
        }
        let anims = self.wm.fx.take(&key);
        if self.fx_held() || !self.config.effects.fadingpopups {
            return;
        }
        let Some(ctx) = self.wm.fx.context() else {
            return;
        };
        let Ok(root) = find_popup_root_surface(popup) else {
            return;
        };
        // A window's popup stays just above it; a panel's (a layer
        // surface's) above every window, where it was drawn.
        let (root_loc, place) = match self.wm_window_for_toplevel(&root) {
            Some(w) => {
                let Some(geo) = self.space.element_geometry(&w) else {
                    return;
                };
                (geo.loc.to_f64(), Place::Above(w))
            }
            None => {
                let Some(geo) = self
                    .fx_layer(&root)
                    .and_then(|(l, o)| self.fx_layer_geo(&l, &o))
                else {
                    return;
                };
                (geo.loc, Place::Top)
            }
        };
        let pgeo = popup.geometry();
        let loc = root_loc + get_popup_toplevel_coords(popup).to_f64();
        let frame = Rectangle::new(loc, pgeo.size.to_f64());
        let origin: Point<f64, Logical> = loc - pgeo.loc.to_f64();
        let snap = snapshot(popup.wl_surface(), &ctx, origin, frame)
            .shadowed(crate::protocols::shadow::kept_popup(popup, origin));
        self.fx_fade_out(key, snap, place, anims);
    }

    /// An X11 override-redirect window (menu, tooltip) unmapped.
    pub fn fx_override_redirect_closed(&mut self, w: &Window) {
        let key = Key::Window(w.clone());
        let anims = self.wm.fx.take(&key);
        if self.fx_held() || !self.config.effects.fadingpopups {
            return;
        }
        let (Some(ctx), Some(surface), Some(geo)) = (
            self.wm.fx.context(),
            w.wl_surface(),
            self.space.element_geometry(w),
        ) else {
            return;
        };
        let root = geo.loc.to_f64() - w.geometry().loc.to_f64();
        let snap = snapshot(&surface, &ctx, root, geo.to_f64());
        self.fx_fade_out(key, snap, Place::Top, anims);
    }

    fn fx_fade_out(
        &mut self,
        key: Key,
        snap: super::fx::Snapshot,
        place: Place,
        mut anims: Vec<Anim>,
    ) {
        if snap.surfaces.is_empty() {
            return;
        }
        anims.retain(|a| a.tag != Tag::FadeIn);
        let tl = Timeline::new(self.fx_ms(POPUP_IN_MS) * 4, Curve::OutQuart);
        anims.push(Anim::new(
            Tag::FadeOut,
            Attr::Opacity,
            both(1.0),
            both(0.0),
            tl,
        ));
        self.wm.fx.ghosts.push(Ghost {
            key,
            snap,
            deco: None,
            place,
            anims,
            clip: None,
        });
        self.fx_started();
    }
}

impl State {
    /// `windowaperture.js` `offToCorners`: "show desktop" sends the windows
    /// it hides (`hidden`, those shown until now) off to the screen's
    /// corners, fading, and holds them there; ending it runs them back.
    /// Showing again mid-way turns them round (KWin unfreezes the old
    /// animation instead, which then finishes its way back).
    pub fn fx_show_desktop(&mut self, hidden: &[Window], showing: bool) {
        if !showing {
            for key in self.wm.fx.keys_with(Tag::Aperture) {
                self.wm.fx.redirect(&key, Tag::Aperture, true);
            }
            self.fx_started();
            return;
        }
        if !self.config.effects.windowaperture {
            return;
        }
        let Some(screen) = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .reduce(|a, b| a.merge(b))
        else {
            return;
        };
        let screen = screen.to_f64();
        let mut windows = Vec::new();
        let mut frames = Vec::new();
        for w in hidden {
            if let Some((_, f)) = self.fx_frame(w) {
                windows.push(w.clone());
                frames.push(f);
            }
        }
        let ms = self.fx_ms(APERTURE_MS);
        for ((w, f), c) in windows
            .iter()
            .zip(&frames)
            .zip(aperture_corners(&frames, screen))
        {
            let key = Key::Window(w.clone());
            if self.wm.fx.redirect(&key, Tag::Aperture, false) {
                continue;
            }
            let tl = Timeline::new(ms, Curve::InOutCubic);
            let to = aperture_target(*f, screen, c);
            let mut anims = vec![
                Anim::new(Tag::Aperture, Attr::Translation, [0.0, 0.0], to, tl.clone()),
                Anim::new(Tag::Aperture, Attr::Opacity, both(1.0), both(0.0), tl),
            ];
            for a in &mut anims {
                a.keep = true;
            }
            self.wm.fx.animate(key, anims);
        }
        self.fx_started();
    }

    /// A held tint (`set()` of Saturation and Brightness) on `w`: turned
    /// forward if it exists, else started.
    fn fx_tint(&mut self, w: &Window, tag: Tag, ms: u32, curve: Curve, sat: f64, bright: f64) {
        let key = Key::Window(w.clone());
        if self.wm.fx.redirect(&key, tag, false) {
            self.fx_started();
            return;
        }
        self.wm.fx.cancel(&key, tag);
        let tl = Timeline::new(self.fx_ms(ms), curve);
        let mut anims = vec![
            Anim::new(tag, Attr::Saturation, both(1.0), both(sat), tl.clone()),
            Anim::new(tag, Attr::Brightness, both(1.0), both(bright), tl),
        ];
        for a in &mut anims {
            a.keep = true;
        }
        self.wm.fx.animate(key, anims);
        self.fx_started();
    }

    /// The tint runs back (`cancelAnimationSmooth`).
    fn fx_untint(&mut self, w: &Window, tag: Tag) {
        if self.wm.fx.redirect(&Key::Window(w.clone()), tag, true) {
            self.fx_started();
        }
    }

    /// Hook (`reload_config`, the new settings in place): KWin's
    /// `EffectsHandler::configChanged` unloads the effects Plasma turned
    /// off, taking what they show with them, and loads the ones it turned
    /// on, whose scripts look at the windows already there.
    pub fn fx_effects_reloaded(&mut self, old: &caelum_config::Effects) {
        let new = self.config.effects.clone();
        let stack = self.wm.stack.clone();
        let mut cancel = |tag: Tag| {
            for w in &stack {
                self.wm.fx.cancel(&Key::Window(w.clone()), tag);
            }
        };
        if old.dialogparent && !new.dialogparent {
            cancel(Tag::DialogParent);
        }
        if old.dimscreen && !new.dimscreen {
            cancel(Tag::DimScreen);
        }
        if old.frozenapp && !new.frozenapp {
            cancel(Tag::Frozen);
        }
        if !new.magiclamp.enabled {
            cancel(Tag::Lamp);
        }
        if !new.dimscreen {
            self.wm.fx.agent = None;
        }
        if self.wm.overview.as_ref().is_some_and(|o| {
            !(if o.view {
                new.windowview.enabled
            } else {
                new.overview.enabled
            })
        }) {
            self.wm.overview = None;
            self.wm.fx.overview_out = None;
        }
        if !new.slide.enabled {
            self.wm.fx.slide = None;
        }
        if !new.zoom.enabled {
            self.wm.fx.zoom.stop();
        }
        if !new.startupfeedback.enabled || new.startupfeedback.style != old.startupfeedback.style {
            self.wm.fx.startups.clear();
        }
        if !new.shakecursor.enabled {
            self.wm.fx.shake.stop();
        }
        if !new.systembell.enabled || !new.systembell.visible {
            self.wm.fx.bell.clear();
        }
        // `dialogparent.js` at load: the parents of the modal dialogs
        // there; `frozenapp.js`: the windows not answering.
        if !old.dialogparent && new.dialogparent {
            for d in &stack {
                if is_modal(d) && self.wm_is_shown(d) {
                    self.fx_dim_parent(d);
                }
            }
        }
        if !old.frozenapp && new.frozenapp {
            for w in &stack {
                if self.wm_frozen(w) {
                    self.fx_frozen(w, true);
                }
            }
        }
        if *old != new {
            self.queue_redraw_all();
        }
    }

    /// `dialogparent.js` `startAnimation` on a modal dialog's parent.
    fn fx_dim_parent(&mut self, dialog: &Window) {
        if !self.config.effects.dialogparent {
            return;
        }
        let Some(parent) = self.wm_parent(dialog) else {
            return;
        };
        if !self.wm_is_shown(&parent) || self.fx_held() {
            return;
        }
        self.fx_tint(
            &parent,
            Tag::DialogParent,
            DIALOG_PARENT_MS,
            Curve::Linear,
            0.4,
            0.6,
        );
    }

    /// `dialogparent.js` `dialogLostModality`.
    fn fx_undim_parent(&mut self, dialog: &Window) {
        if let Some(parent) = self.wm_parent(dialog) {
            self.fx_untint(&parent, Tag::DialogParent);
        }
    }

    /// Hook (xdg-dialog `set_modal`/`unset_modal`): `windowModalityChanged`.
    pub fn fx_modality_changed(&mut self, w: &Window) {
        if is_modal(w) {
            self.fx_dim_parent(w);
        } else {
            self.fx_undim_parent(w);
        }
    }

    /// `restartAnimation` (both scripts) after `w` comes back, at the end
    /// at once (`complete`): dimmed if it has a modal dialog or an agent is
    /// active.
    fn fx_tints_restart(&mut self, w: &Window) {
        let key = Key::Window(w.clone());
        let has_modal = self
            .wm
            .stack
            .iter()
            .any(|m| is_modal(m) && self.wm_parent(m).as_ref() == Some(w));
        if has_modal && self.config.effects.dialogparent {
            self.fx_tint(
                w,
                Tag::DialogParent,
                DIALOG_PARENT_MS,
                Curve::Linear,
                0.4,
                0.6,
            );
            self.wm.fx.complete(&key, Tag::DialogParent);
        }
        if self.wm.fx.agent.as_ref().is_some_and(|a| a != w) {
            self.fx_dim_one(w);
            self.wm.fx.complete(&key, Tag::DimScreen);
        }
        // `frozenapp.js` `restartAnimation`.
        if self.wm_frozen(w) {
            self.fx_frozen_start(w, 1);
        }
    }

    /// `minimizedChanged` (both scripts): a minimized window drops its
    /// tints at once and gets them back, finished, when restored.
    fn fx_tints_minimized(&mut self, w: &Window, on: bool) {
        if on {
            let key = Key::Window(w.clone());
            self.wm.fx.cancel(&key, Tag::DialogParent);
            self.wm.fx.cancel(&key, Tag::DimScreen);
            self.wm.fx.cancel(&key, Tag::Frozen);
        } else {
            self.fx_tints_restart(w);
        }
    }

    /// `dimscreen.js` `startAnimation`: shown, managed, not a popup.
    fn fx_dim_one(&mut self, w: &Window) {
        if !self.wm_is_shown(w) || !self.config.effects.dimscreen {
            return;
        }
        self.fx_tint(
            w,
            Tag::DimScreen,
            DIM_SCREEN_MS,
            Curve::InOutSine,
            DIM_SCREEN,
            DIM_SCREEN,
        );
    }

    /// Hook (`wm_activated`): `dimscreen.js` `slotWindowActivated`. An
    /// authentication agent dims every other window; any other window
    /// brightens them again.
    pub fn fx_activated(&mut self, w: &Window) {
        // Off, the script is not loaded and sees no activation.
        if !self.config.effects.dimscreen {
            self.wm.fx.agent = None;
            return;
        }
        if AUTH_AGENTS.contains(&window_class(w).as_str()) {
            self.wm.fx.agent = Some(w.clone());
            let key = Key::Window(w.clone());
            if !self.wm.fx.redirect(&key, Tag::DimScreen, true) {
                self.wm.fx.cancel(&key, Tag::DimScreen);
            }
            if self.fx_held() {
                return;
            }
            for other in self.wm.stack.clone() {
                if other != *w {
                    self.fx_dim_one(&other);
                }
            }
        } else if self.wm.fx.agent.take().is_some() {
            for other in self.wm.stack.clone() {
                self.fx_untint(&other, Tag::DimScreen);
            }
        }
    }

    /// Hook (`wm_map`, after the open effect): `dialogparent.js` and
    /// `dimscreen.js` `windowAdded`.
    pub fn fx_tints_added(&mut self, w: &Window) {
        if is_modal(w) {
            self.fx_dim_parent(w);
        }
        // `frozenapp.js` `windowAdded`: a new window of a frozen client.
        if self.wm_frozen(w) {
            self.fx_frozen_start(w, 1);
        }
        if self.wm.fx.agent.as_ref().is_some_and(|a| a != w) && !self.fx_held() {
            self.fx_dim_one(w);
            self.wm.fx.complete(&Key::Window(w.clone()), Tag::DimScreen);
        }
    }

    /// Hook (`wm_unmanage`): `dialogparent.js` `windowClosed`; an agent
    /// that goes away no longer counts as active.
    pub fn fx_tints_closed(&mut self, w: &Window) {
        if is_modal(w) {
            self.fx_undim_parent(w);
        }
        if self.wm.fx.agent.as_ref() == Some(w) {
            self.wm.fx.agent = None;
            for other in self.wm.stack.clone() {
                self.fx_untint(&other, Tag::DimScreen);
            }
        }
    }

    /// `dimscreen.js` `slotDesktopChanged`: the windows now shown are
    /// dimmed at once while an agent is active.
    pub fn fx_tints_desktop(&mut self) {
        // `frozenapp.js` `desktopChanged`: restarted, at once.
        for w in self.wm.stack.clone() {
            if self.wm_frozen(&w) && !self.wm.fx.has(&Key::Window(w.clone()), Tag::Frozen) {
                self.fx_frozen_start(&w, 1);
            }
        }
        if self.wm.fx.agent.is_none() {
            return;
        }
        for w in self.wm.stack.clone() {
            let key = Key::Window(w.clone());
            if self.wm.fx.agent.as_ref() != Some(&w) && !self.wm.fx.has(&key, Tag::DimScreen) {
                self.fx_dim_one(&w);
                self.wm.fx.complete(&key, Tag::DimScreen);
            }
        }
    }
}

/// Where a sliding popup comes from (KWin's slide `Location`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Top,
    Right,
    Bottom,
}

impl Edge {
    fn bit(self) -> Anchor {
        match self {
            Edge::Left => Anchor::LEFT,
            Edge::Top => Anchor::TOP,
            Edge::Right => Anchor::RIGHT,
            Edge::Bottom => Anchor::BOTTOM,
        }
    }

    /// The edge a panel spans (anchored to it and both sides).
    fn of_panel(a: Anchor) -> Option<Edge> {
        [Edge::Bottom, Edge::Top, Edge::Left, Edge::Right]
            .into_iter()
            .find(|e| {
                let sides = match e {
                    Edge::Bottom | Edge::Top => Anchor::LEFT | Anchor::RIGHT,
                    Edge::Left | Edge::Right => Anchor::TOP | Anchor::BOTTOM,
                };
                a.contains(e.bit() | sides)
            })
    }

    fn of_slide(l: SlideLocation) -> Edge {
        match l {
            SlideLocation::Left => Edge::Left,
            SlideLocation::Top => Edge::Top,
            SlideLocation::Right => Edge::Right,
            SlideLocation::Bottom => Edge::Bottom,
        }
    }

    /// The unit step away from the screen, toward this edge.
    pub(super) fn out(self) -> [f64; 2] {
        match self {
            Edge::Left => [-1.0, 0.0],
            Edge::Top => [0.0, -1.0],
            Edge::Right => [1.0, 0.0],
            Edge::Bottom => [0.0, 1.0],
        }
    }

    /// A frame's length across this edge (`geo.width()` for left and right).
    pub(super) fn across(self, size: Size<f64, Logical>) -> f64 {
        match self {
            Edge::Left | Edge::Right => size.w,
            Edge::Top | Edge::Bottom => size.h,
        }
    }
}

/// Hook (`CompositorHandler::commit`, before the shells see the commit): a
/// new slide object in `surface`'s slot gives it a new slide
/// (`slotWaylandSlideOnShowChanged`); an unset or released one leaves the
/// slide it had, and a slide object's own commit counts only when the
/// surface next shows (`slide_shown`).
pub fn keep_slide(surface: &WlSurface) {
    let object = slide_object(surface).map(|o| o.id());
    let now = slide_of(surface);
    with_states(surface, |s| {
        let kept = s.data_map.get_or_insert(KeptSlide::default);
        if *kept.object.borrow() == object {
            return;
        }
        *kept.object.borrow_mut() = object;
        if now.is_some() {
            kept.slide.set(now);
            kept.fixed.set(None);
        }
    });
}

/// `slotWindowAdded`: a surface showing at `frame` on `screen` takes its
/// slide object's hint as it is now, and `setupAnimData` settles the
/// offset. Its slide edge and offset after that.
pub(super) fn slide_shown(
    surface: &WlSurface,
    frame: Rectangle<f64, Logical>,
    screen: Rectangle<f64, Logical>,
) -> Option<(Edge, f64)> {
    if let Some(now) = slide_of(surface) {
        with_states(surface, |s| {
            let kept = s.data_map.get_or_insert(KeptSlide::default);
            kept.slide.set(Some(now));
            kept.fixed.set(Some(settle(now, frame, screen)));
        });
    }
    slide_line(surface, frame, screen)
}

/// The edge `surface` slides from now (its kept slide's location), read at
/// each paint as `slidingpopups` reads its `AnimationData`. A destroyed
/// surface keeps it (its states stay readable through the handle), so a
/// client that quits slides out from the edge it last gave, as KWin's
/// deleted window keeps its data.
pub(super) fn slide_edge(surface: &WlSurface) -> Option<Edge> {
    with_states(surface, |s| {
        let slide = s.data_map.get::<KeptSlide>()?.slide.get()?;
        Some(Edge::of_slide(slide.location))
    })
}

/// The edge and the settled offset of `surface`'s kept slide (a
/// destroyed surface's too); a slide not yet settled is settled now, at
/// `frame` on `screen`.
pub(super) fn slide_line(
    surface: &WlSurface,
    frame: Rectangle<f64, Logical>,
    screen: Rectangle<f64, Logical>,
) -> Option<(Edge, f64)> {
    with_states(surface, |s| {
        let kept = s.data_map.get::<KeptSlide>()?;
        let slide = kept.slide.get()?;
        let offset = kept.fixed.get().unwrap_or_else(|| {
            let o = settle(slide, frame, screen);
            kept.fixed.set(Some(o));
            o
        });
        Some((Edge::of_slide(slide.location), offset))
    })
}

/// `setupAnimData`: the offset from the screen's edge where the slide
/// begins; -1 is the distance from the frame's edge to the screen's, and
/// none is below 0.
fn settle(slide: Slide, frame: Rectangle<f64, Logical>, screen: Rectangle<f64, Logical>) -> f64 {
    let (l, t) = (frame.loc.x, frame.loc.y);
    let (r, b) = (l + frame.size.w, t + frame.size.h);
    let (sl, st) = (screen.loc.x, screen.loc.y);
    let (sr, sb) = (sl + screen.size.w, st + screen.size.h);
    match (slide.offset, Edge::of_slide(slide.location)) {
        (-1, Edge::Left) => l - sl,
        (-1, Edge::Top) => t - st,
        (-1, Edge::Right) => sr - r,
        (-1, Edge::Bottom) => sb - b,
        (o, _) => o as f64,
    }
    .max(0.0)
}

/// What a surface of frame `frame` (global logical) shows of itself while
/// it slides from `line` (an edge and a settled offset): the part on its
/// own side of the line that far from its screen's edge (`slidingpopups`'
/// `damagedLogicalArea`, the frame as it is at the paint). Without a
/// slide, its frame.
pub(super) fn slide_clip(
    frame: Rectangle<f64, Logical>,
    screen: Rectangle<f64, Logical>,
    line: Option<(Edge, f64)>,
) -> Rectangle<f64, Logical> {
    let Some((edge, offset)) = line else {
        return frame;
    };
    let (l, t) = (frame.loc.x, frame.loc.y);
    let (r, b) = (l + frame.size.w, t + frame.size.h);
    let (sl, st) = (screen.loc.x, screen.loc.y);
    let (sr, sb) = (sl + screen.size.w, st + screen.size.h);
    let (l, t, r, b) = match edge {
        Edge::Left => (sl + offset, t, r, b),
        Edge::Top => (l, st + offset, r, b),
        Edge::Right => (l, t, sr - offset, b),
        Edge::Bottom => (l, t, r, sb - offset),
    };
    Rectangle::new((l, t).into(), ((r - l).max(0.0), (b - t).max(0.0)).into())
}

impl State {
    /// The layer surface of `surface` and its output.
    pub(super) fn fx_layer(&self, surface: &WlSurface) -> Option<(LayerSurface, Output)> {
        self.outputs.iter().find_map(|o| {
            let map = layer_map_for_output(&o.output);
            let l = map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)?;
            Some((l.clone(), o.output.clone()))
        })
    }

    /// Its frame, global logical.
    pub(super) fn fx_layer_geo(
        &self,
        layer: &LayerSurface,
        output: &Output,
    ) -> Option<Rectangle<f64, Logical>> {
        let g = layer_map_for_output(output).layer_geometry(layer)?;
        let o = self.space.output_geometry(output)?;
        Some(Rectangle::new(g.loc + o.loc, g.size).to_f64())
    }

    /// Which way a shell popup slides: toward the panel edge it is
    /// anchored to (Plasma's panel popups set that location).
    fn fx_popup_edge(&self, layer: &LayerSurface, output: &Output) -> Edge {
        let anchor = layer.cached_state().anchor;
        let map = layer_map_for_output(output);
        let panel = map
            .layers()
            .filter(|l| l.namespace() == "caelum-panel")
            .filter_map(|l| Edge::of_panel(l.cached_state().anchor))
            .find(|e| anchor.contains(e.bit()));
        panel.unwrap_or_else(|| {
            [Edge::Bottom, Edge::Top, Edge::Left, Edge::Right]
                .into_iter()
                .find(|e| anchor.contains(e.bit()))
                .unwrap_or(Edge::Bottom)
        })
    }

    /// The edge a layer surface slides from, if it slides: the one its
    /// client asked for (`org_kde_kwin_slide`), else for a shell popup the
    /// panel edge it hangs from.
    fn fx_layer_slide(&self, layer: &LayerSurface, output: &Output) -> Option<Edge> {
        if !self.config.effects.slidingpopups.enabled {
            return None;
        }
        match slide_edge(layer.wl_surface()) {
            Some(e) => Some(e),
            None => {
                (layer.namespace() == "caelum-popup").then(|| self.fx_popup_edge(layer, output))
            }
        }
    }

    /// The geometry of the screen `w` is on (global logical).
    fn fx_screen_of(&self, w: &Window) -> Option<Rectangle<f64, Logical>> {
        let o = self.wm_output_of(w)?;
        Some(self.space.output_geometry(&o)?.to_f64())
    }

    /// `slidingpopups`' slide from `edge`: translation from `fontHeight·8`
    /// (at most the frame's own length) beyond its place, and an opacity
    /// ramp when the frame is longer than the slide. The length across is
    /// the frame's at each paint, and the edge the surface's kept slide's
    /// then (`Attr::Slide`, `fx::fold_with`); `edge` stands in when it has
    /// none (a shell popup, a closed surface).
    fn fx_slide_anims(&self, edge: Edge, tl: Timeline) -> Vec<Anim> {
        let len = (self.config.theme.font_size as f64 * LINE_PER_PT).round() * 8.0;
        vec![Anim::new(
            Tag::SlideIn,
            Attr::Slide(edge),
            both(len),
            both(0.0),
            tl,
        )]
    }

    /// `slideOut`: the slide in, if running, runs back from where it is;
    /// else a fresh one runs backward (OutCubic reversed). Either way from
    /// `edge`, the slide the surface has as it closes.
    fn fx_slide_out(&self, anims: &mut Vec<Anim>, edge: Edge) {
        if anims.iter().any(|a| a.tag == Tag::SlideIn) {
            for a in anims.iter_mut().filter(|a| a.tag == Tag::SlideIn) {
                a.timeline.set_backward(true);
                if let Attr::Slide(_) = a.attr {
                    a.attr = Attr::Slide(edge);
                }
            }
        } else {
            let tl = Timeline::new_backward(self.fx_slide_out_ms(), Curve::OutCubic);
            *anims = self.fx_slide_anims(edge, tl);
        }
    }

    /// `slidingpopups`' times: `SlideInTime`, `SlideOutTime`, each 200 ms
    /// when 0, times the animation speed.
    fn fx_slide_in_ms(&self) -> u32 {
        self.fx_ms(or_default(
            self.config.effects.slidingpopups.in_ms,
            SLIDE_MS,
        ))
    }

    fn fx_slide_out_ms(&self) -> u32 {
        self.fx_ms(or_default(
            self.config.effects.slidingpopups.out_ms,
            SLIDE_MS,
        ))
    }

    /// Hook (`shell::layer::handle_commit`): a layer surface's first
    /// buffer since it was last unmapped starts its effect.
    pub fn fx_layer_commit(&mut self, surface: &WlSurface) {
        let mapped = smithay::backend::renderer::utils::with_renderer_surface_state(surface, |s| {
            s.buffer().is_some()
        })
        .unwrap_or(false);
        let was = with_states(surface, |s| {
            s.data_map
                .get_or_insert(|| LayerShown(Cell::new(false)))
                .0
                .replace(mapped)
        });
        if let Some((layer, _)) = self.fx_layer(surface)
            && super::notify::note_id(layer.namespace()).is_some()
        {
            self.fx_note_commit(&layer);
        }
        if mapped && !was {
            self.fx_layer_shown(surface);
        }
    }

    /// `sessionquit.js` `closed`: a desktop surface closing while the
    /// session quits is held (30 s of nothing) so the screen does not go
    /// black under the exiting shell.
    fn fx_hold_desktop(
        &mut self,
        surface: &WlSurface,
        layer: &LayerSurface,
        output: &Output,
        rank: u8,
    ) {
        let key = Key::Surface(surface.clone());
        self.wm.fx.take(&key);
        let (Some(ctx), Some(frame)) = (self.wm.fx.context(), self.fx_layer_geo(layer, output))
        else {
            return;
        };
        let snap = snapshot(surface, &ctx, frame.loc, frame);
        if snap.surfaces.is_empty() {
            return;
        }
        let tl = Timeline::new(QUIT_HOLD_MS, Curve::Linear);
        self.wm.fx.ghosts.push(Ghost {
            key,
            snap,
            deco: None,
            place: Place::Bottom(rank),
            anims: vec![Anim::new(
                Tag::Quit,
                Attr::Opacity,
                both(1.0),
                both(1.0),
                tl,
            )],
            clip: None,
        });
        self.fx_started();
    }

    /// A shell layer surface shows: Plasma's panel popups slide in
    /// (`slidingpopups`), its menus and OSD fade in (`fadingpopups`), the
    /// logout screen fades in (`logout`).
    fn fx_layer_shown(&mut self, surface: &WlSurface) {
        let Some((layer, output)) = self.fx_layer(surface) else {
            return;
        };
        let key = Key::Surface(surface.clone());
        let ns = layer.namespace().to_owned();
        if super::notify::is_notification(&ns) {
            if let Some(frame) = self.fx_layer_geo(&layer, &output) {
                self.fx_note_shown(&layer, frame, &output);
            }
            return;
        }
        // A desktop showing again: the quit did not happen.
        if desktop_rank(&ns).is_some() && self.wm.fx.quitting {
            self.wm.fx.quitting = false;
            self.wm
                .fx
                .ghosts
                .retain(|g| !matches!(g.place, Place::Bottom(_)));
        }
        if ns == "caelum-logout" {
            if !self.config.effects.logout {
                return;
            }
            let tl = Timeline::new(self.fx_ms(LOGOUT_IN_MS), Curve::Linear);
            self.wm.fx.animate(
                key,
                vec![Anim::new(
                    Tag::FadeIn,
                    Attr::Opacity,
                    both(0.0),
                    both(1.0),
                    tl,
                )],
            );
            self.fx_started();
            return;
        }
        if self.fx_held() {
            return;
        }
        // A slide grabs the surface from `fadingpopups`.
        let geo = self.fx_layer_geo(&layer, &output);
        let screen = self.space.output_geometry(&output).map(|o| o.to_f64());
        if let (Some(geo), Some(screen)) = (geo, screen) {
            slide_shown(surface, geo, screen);
        }
        let slide = self.fx_layer_slide(&layer, &output);
        if slide.is_none() && FADING_LAYERS.contains(&ns.as_str()) {
            self.fx_popup_added(key);
        } else if let Some(edge) = slide {
            let tl = Timeline::new(self.fx_slide_in_ms(), Curve::OutCubic);
            let anims = self.fx_slide_anims(edge, tl);
            self.wm.fx.cancel(&key, Tag::SlideIn);
            self.wm.fx.animate(key, anims);
            self.fx_started();
        }
    }

    /// Hook (layer surface destroyed or unmapped by a null buffer): it
    /// stays drawn as a ghost while it slides or fades out.
    pub fn fx_layer_closed(&mut self, surface: &WlSurface) {
        let key = Key::Surface(surface.clone());
        if self.wm.fx.ghosts.iter().any(|g| g.key == key) {
            return;
        }
        let Some((layer, output)) = self.fx_layer(surface) else {
            return;
        };
        let ns = layer.namespace().to_owned();
        // `slidingnotifications`.
        if super::notify::is_notification(&ns) {
            if let Some(frame) = self.fx_layer_geo(&layer, &output) {
                self.fx_note_closed(&layer, frame, &output);
            }
            return;
        }
        let fx = &self.config.effects;
        let logout = ns == "caelum-logout" && fx.logout;
        let slide = self.fx_layer_slide(&layer, &output);
        let fading = slide.is_none() && FADING_LAYERS.contains(&ns.as_str()) && fx.fadingpopups;
        if let Some(rank) = desktop_rank(&ns)
            && self.wm.fx.quitting
            && fx.sessionquit
        {
            self.fx_hold_desktop(surface, &layer, &output, rank);
            return;
        }
        // `logout.js` `closed`: a fade-in still running turns round.
        let turned = logout
            && self
                .wm
                .fx
                .retarget(&key, Tag::FadeIn, both(0.0), self.fx_ms(LOGOUT_OUT_MS));
        let mut anims = self.wm.fx.take(&key);
        if !(logout || slide.is_some() || fading) || (self.fx_held() && !logout) {
            return;
        }
        let (Some(ctx), Some(frame)) = (self.wm.fx.context(), self.fx_layer_geo(&layer, &output))
        else {
            return;
        };
        let snap = snapshot(surface, &ctx, frame.loc, frame);
        if snap.surfaces.is_empty() {
            return;
        }
        let mut clip = None;
        if let Some(edge) = slide {
            self.fx_slide_out(&mut anims, edge);
            let screen = self.space.output_geometry(&output).map(|o| o.to_f64());
            clip = Some(screen.map_or(frame, |s| {
                slide_clip(frame, s, slide_line(surface, frame, s))
            }));
        } else if fading {
            anims.retain(|a| a.tag != Tag::FadeIn);
            let tl = Timeline::new(self.fx_ms(POPUP_IN_MS) * 4, Curve::OutQuart);
            anims.push(Anim::new(
                Tag::FadeOut,
                Attr::Opacity,
                both(1.0),
                both(0.0),
                tl,
            ));
        } else if !turned {
            let tl = Timeline::new(self.fx_ms(LOGOUT_OUT_MS), Curve::Linear);
            anims.push(Anim::new(
                Tag::FadeOut,
                Attr::Opacity,
                both(1.0),
                both(0.0),
                tl,
            ));
        }
        self.wm.fx.ghosts.push(Ghost {
            key,
            snap,
            deco: None,
            place: Place::Top,
            anims,
            clip,
        });
        self.fx_started();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn slide_clips_as_slidingpopups() {
        let line = |location, offset, frame, screen| {
            let slide = Slide { location, offset };
            Some((Edge::of_slide(location), settle(slide, frame, screen)))
        };
        // The second screen, right of a first one 1920 wide.
        let screen = r(1920.0, 0.0, 1920.0, 1080.0);
        let frame = r(2420.0, 580.0, 400.0, 200.0);
        // No slide: its own frame; -1: its own edge, so the same.
        assert_eq!(slide_clip(frame, screen, None), frame);
        for l in [
            SlideLocation::Left,
            SlideLocation::Top,
            SlideLocation::Right,
            SlideLocation::Bottom,
        ] {
            assert_eq!(slide_clip(frame, screen, line(l, -1, frame, screen)), frame);
        }
        // An offset counts from the screen's edge: up from it at the
        // bottom, so the slide shows below the frame.
        let clip = |l, o| slide_clip(frame, screen, line(l, o, frame, screen));
        let b = clip(SlideLocation::Bottom, 0);
        assert_eq!(b, r(2420.0, 580.0, 400.0, 500.0));
        assert_eq!(clip(SlideLocation::Top, 12), r(2420.0, 12.0, 400.0, 768.0));
        assert_eq!(
            clip(SlideLocation::Left, 100),
            r(2020.0, 580.0, 800.0, 200.0)
        );
        assert_eq!(
            clip(SlideLocation::Right, 20),
            r(2420.0, 580.0, 1400.0, 200.0)
        );
        // Other negative offsets are 0, and -1 past the screen's edge too.
        assert_eq!(clip(SlideLocation::Bottom, -5), b);
        let past = r(3700.0, 580.0, 400.0, 200.0);
        let p = slide_clip(past, screen, line(SlideLocation::Right, -1, past, screen));
        assert_eq!(p, r(3700.0, 580.0, 140.0, 200.0));
        // -1 is settled once (`setupAnimData`): a frame that moves after
        // keeps the line where its edge was, and the clip's other sides
        // follow the frame (`expandedGeometry` at the paint).
        let settled = line(SlideLocation::Bottom, -1, frame, screen);
        let lower = r(2420.0, 640.0, 400.0, 200.0);
        assert_eq!(
            slide_clip(lower, screen, settled),
            r(2420.0, 640.0, 400.0, 140.0)
        );
    }

    #[test]
    fn aperture_deals_windows_to_corners() {
        let s = r(0.0, 0.0, 1920.0, 1080.0);
        // One window near each corner goes to its own.
        let four = [
            r(1500.0, 700.0, 300.0, 300.0),
            r(50.0, 50.0, 300.0, 300.0),
            r(1500.0, 50.0, 300.0, 300.0),
            r(50.0, 700.0, 300.0, 300.0),
        ];
        assert_eq!(aperture_corners(&four, s), vec![2, 0, 1, 3]);
        // Seven windows all at the top left: no corner takes more than
        // ⌈7/4⌉ = 2, and every window gets one.
        let seven: Vec<_> = (0..7)
            .map(|i| r(10.0 * i as f64, 0.0, 400.0, 300.0))
            .collect();
        let c = aperture_corners(&seven, s);
        for k in 0..4 {
            assert!(c.iter().filter(|&&x| x == k).count() <= 2, "{c:?}");
        }
        // The far corner of a top-left window lands 1/16 in from the
        // screen's top-left corner.
        let f = r(100.0, 200.0, 800.0, 600.0);
        assert_eq!(aperture_target(f, s, 0), [120.0 - 900.0, 67.5 - 800.0]);
        assert_eq!(aperture_target(f, s, 2), [1800.0 - 100.0, 1012.5 - 200.0]);
    }
}

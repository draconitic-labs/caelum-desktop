//! The main loop's side of KWin's D-Bus calls (`dbus.rs`).
//!
//! A screenshot is rendered once into a texture of its own: the outputs'
//! elements at each output's scale, joined (and scaled when the request is
//! not at native resolution) by blits; a window's surfaces and decoration
//! at its output's scale, cropped to the client area, the frame, or the
//! frame and shadow as KWin's options choose. The texture is read back
//! once the GPU's fence signals, without blocking the loop. Interactive
//! selections go through the compositor's picker (`protocols/picker.rs`).

use std::cell::RefCell;
use std::rc::Rc;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::AsRenderElements;
use smithay::backend::renderer::element::RenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{
    Bind, BlitFrame, Color32F, ExportMem, Frame, Offscreen, Renderer, TextureFilter,
};
use smithay::desktop::Window;
use smithay::output::Output;
use smithay::reexports::calloop::channel::{self, Event as ChannelEvent};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, Mode, PostAction};
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform};

use super::dbus::{
    self, Call, FORMAT_ARGB32_PREMULTIPLIED, FORMAT_RGB32, Info, KwinError, Options, PickError,
    Shot, ShotError, Target, V,
};
use crate::input::Under;
use crate::protocols::capture::SourceKey;
use crate::protocols::picker::{Asker, Kind2};
use crate::render::{CaelumElement, clear_color, output_elements, pointer_elements};
use crate::shell::decoration;
use crate::state::State;
use crate::wm::osd::Prompt;

type ShotReply = async_channel::Sender<Result<Shot, ShotError>>;
/// Work to run once the GPU is done.
type Then = Box<dyn FnOnce(&mut State)>;

/// An interactive selection waiting for the user.
pub enum Pick {
    /// `CaptureInteractive`: 0 a window, 1 a screen.
    Shot {
        kind: u32,
        options: Options,
        caller: Option<u32>,
        reply: ShotReply,
    },
    /// `queryWindowInfo`.
    Info(async_channel::Sender<Result<Info, KwinError>>),
    /// `org.kde.kwin.ColorPicker.pick`.
    Color(async_channel::Sender<Result<u32, PickError>>),
}

/// An sRGB colour (0..1 a channel) as `QColor::rgba`, opaque.
pub fn qrgba([r, g, b]: [f64; 3]) -> u32 {
    let c = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    0xff00_0000 | c(r) << 16 | c(g) << 8 | c(b)
}

/// What a screenshot shows, resolved.
enum What {
    /// A rectangle of the layout (global logical); `screen` when it is
    /// that output, for the result's `screen` and the scale.
    Area {
        rect: Rectangle<i32, Logical>,
        screen: Option<Output>,
    },
    Window(Window),
}

/// A rendered screenshot waiting for its readback.
struct Rendered {
    texture: GlesTexture,
    size: Size<i32, Physical>,
    sync: SyncPoint,
}

fn cancelled() -> ShotError {
    ShotError::Cancelled("Screenshot got cancelled".into())
}

/// The error a call to an unloaded effect's object gets.
fn unloaded(effect: &str) -> zbus::Error {
    zbus::fdo::Error::UnknownObject(format!("The {effect} effect is not loaded")).into()
}

impl State {
    /// Serves KWin's D-Bus names when this compositor runs the session:
    /// `XDG_CURRENT_DESKTOP` names Caelum (caelum-session sets it) or
    /// `CAELUM_OWN_NAMES=1`, as for the shell's names. Never called for a
    /// nested (winit) compositor: there the names are the host desktop's.
    pub fn kwin_start(&mut self) {
        if !super::caelum_session() {
            tracing::info!("not serving KWin's D-Bus names outside a Caelum session");
            return;
        }
        let (tx, rx) = channel::channel::<Call>();
        let inserted = self.loop_handle.insert_source(rx, |event, _, state| {
            if let ChannelEvent::Msg(call) = event {
                state.kwin_call(call);
            }
        });
        if let Err(e) = inserted {
            tracing::warn!("kwin calls source: {e}");
            return;
        }
        let settings = self.kwin_settings_start();
        dbus::start(tx, settings);
    }

    fn kwin_call(&mut self, call: Call) {
        crate::stats::part("a D-Bus screenshot");
        // An effect Plasma has off serves nothing: KWin unloads it with its
        // D-Bus object, so callers see the object missing.
        let fx = &self.config.effects;
        let (screenshot, colorpicker, locator) = (fx.screenshot, fx.colorpicker, fx.outputlocator);
        match call {
            Call::Shot { reply, .. } if !screenshot => {
                let _ = reply.try_send(Err(ShotError::ZBus(unloaded("screenshot"))));
            }
            Call::PickColor { reply } if !colorpicker => {
                let _ = reply.try_send(Err(PickError::ZBus(unloaded("colorpicker"))));
            }
            Call::Locator(_) if !locator => self.osd_locate(false),
            Call::Shot {
                target: Target::Interactive(kind),
                options,
                caller,
                reply,
            } => self.kwin_pick(Pick::Shot {
                kind,
                options,
                caller,
                reply,
            }),
            Call::Shot {
                target,
                options,
                caller,
                reply,
            } => match self.kwin_resolve(target) {
                Ok(what) => self.kwin_shoot(what, options, caller, reply),
                Err(e) => {
                    let _ = reply.try_send(Err(e));
                }
            },
            Call::WindowInfo { uuid, reply } => {
                let info = super::window_id(&uuid)
                    .and_then(|id| self.capture_window(id))
                    .map(|w| self.kwin_window_info(&w))
                    .unwrap_or_default();
                let _ = reply.try_send(info);
            }
            Call::PickWindow { reply } => self.kwin_pick(Pick::Info(reply)),
            Call::Settings(call) => self.kwin_settings_call(call),
            Call::Windows { reply } => {
                let _ = reply.try_send(self.kwin_windows());
            }
            Call::WindowsRun { id, action } => self.kwin_windows_run(id, action),
            Call::PickColor { reply } => {
                if matches!(self.protocols.kwin.pick, Some(Pick::Color(_))) {
                    let _ = reply.try_send(Err(PickError::failed(
                        "Color picking is already in progress",
                    )));
                } else {
                    self.kwin_pick(Pick::Color(reply));
                }
            }
            Call::Locator(show) => self.osd_locate(show),
            Call::Effects(call) => self.kwin_effects_call(call),
            Call::Bell(screen) => self.fx_bell_trigger(screen),
        }
    }

    fn kwin_resolve(&self, target: Target) -> Result<What, ShotError> {
        let screen = |o: Output| {
            let rect = self
                .space
                .output_geometry(&o)
                .ok_or_else(|| ShotError::InvalidScreen("Invalid screen requested".into()))?;
            Ok(What::Area {
                rect,
                screen: Some(o),
            })
        };
        match target {
            Target::Window(uuid) => super::window_id(&uuid)
                .and_then(|id| self.capture_window(id))
                .map(What::Window)
                .ok_or_else(|| ShotError::InvalidWindow("Invalid window requested".into())),
            Target::ActiveWindow => self
                .active_window
                .clone()
                .map(What::Window)
                .ok_or_else(|| ShotError::NoActiveWindow("No active window".into())),
            Target::Area { x, y, w, h } => {
                let size =
                    Size::from((w.min(i32::MAX as u32) as i32, h.min(i32::MAX as u32) as i32));
                if size.w == 0 || size.h == 0 {
                    return Err(ShotError::InvalidArea("Invalid area requested".into()));
                }
                Ok(What::Area {
                    rect: Rectangle::new((x, y).into(), size),
                    screen: None,
                })
            }
            Target::Screen(name) => match self.space.outputs().find(|o| o.name() == name) {
                Some(o) => screen(o.clone()),
                None => Err(ShotError::InvalidScreen("Invalid screen requested".into())),
            },
            Target::ActiveScreen => match self.output_at(self.pointer.current_location()) {
                Some(o) => screen(o),
                None => Err(ShotError::InvalidScreen("Invalid screen requested".into())),
            },
            Target::Workspace => self
                .space
                .outputs()
                .filter_map(|o| self.space.output_geometry(o))
                .reduce(|a, b| a.merge(b))
                .map(|rect| What::Area { rect, screen: None })
                .ok_or_else(|| ShotError::InvalidArea("Invalid area requested".into())),
            Target::Interactive(_) => Err(cancelled()),
        }
    }

    fn kwin_shoot(&mut self, what: What, options: Options, caller: Option<u32>, reply: ShotReply) {
        let hidden: Vec<Window> = match (&what, caller) {
            (What::Area { .. }, Some(pid)) if options.hide_caller => self
                .all_windows()
                .filter(|w| self.wm_pid(w) == Some(pid as i32))
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        self.protocols.kwin.hidden = hidden;
        let result = match &what {
            What::Area { rect, screen } => {
                let scale = match (options.native, screen) {
                    (false, _) => 1.0,
                    (true, Some(o)) => o.current_scale().fractional_scale(),
                    (true, None) => self
                        .space
                        .outputs()
                        .filter(|o| {
                            self.space
                                .output_geometry(o)
                                .is_some_and(|g| g.overlaps(*rect))
                        })
                        .map(|o| o.current_scale().fractional_scale())
                        .fold(1.0, f64::max),
                };
                self.kwin_render_area(*rect, scale, options.cursor)
                    .map(|r| {
                        let meta = Shot {
                            width: r.size.w as u32,
                            height: r.size.h as u32,
                            format: FORMAT_RGB32,
                            scale,
                            screen: screen.as_ref().map(|o| o.name()),
                            window: None,
                            pixels: Vec::new(),
                        };
                        (r, meta)
                    })
            }
            // KWin's `takeScreenShot(window)`: nothing of a window hidden
            // from screenshots.
            What::Window(w) if crate::wm::WmData::get(w).exclude_from_capture.get() => {
                Err("the window is hidden from screenshots".to_string())
            }
            What::Window(w) => self.kwin_render_window(w, options).map(|(r, scale)| {
                let meta = Shot {
                    width: r.size.w as u32,
                    height: r.size.h as u32,
                    format: FORMAT_ARGB32_PREMULTIPLIED,
                    scale,
                    screen: None,
                    window: Some(super::window_uuid(crate::shell::window_id(w))),
                    pixels: Vec::new(),
                };
                (r, meta)
            }),
        };
        self.protocols.kwin.hidden.clear();
        match result {
            Ok((r, meta)) => self.kwin_read_back(r, meta, reply),
            Err(e) => {
                tracing::info!("screenshot: {e}");
                let _ = reply.try_send(Err(cancelled()));
            }
        }
    }

    /// Renders `output` whole at its own scale into a new texture: as
    /// screenshots and recordings see it (`capture`: without the windows
    /// hidden from them), or as the screen shows it.
    fn kwin_output_texture(
        &mut self,
        output: &Output,
        cursor: bool,
        capture: bool,
    ) -> Result<Rendered, String> {
        let out_geo = self
            .space
            .output_geometry(output)
            .ok_or("output not mapped")?;
        let scale = output.current_scale().fractional_scale();
        let size: Size<i32, Physical> = out_geo.size.to_f64().to_physical(scale).to_i32_round();
        let clear = clear_color(&self.config);
        let mut parts = self.scene_parts();
        parts.scene.capture = capture;
        let renderer = parts.backend.renderer();
        let elements = output_elements(renderer, &parts.scene, parts.cursor, output, cursor);
        // Screenshots are sRGB: described surfaces are converted to it.
        let elements =
            crate::protocols::blur::manage(renderer, &parts.scene, output, None, elements, clear);
        render_into(renderer, size, scale, &elements, clear)
    }

    /// The RGBA of physical pixel `at` of `output` as the screen shows it,
    /// without the pointer: KWin's `ColorPickerEffect` reads the displayed
    /// frame, so windows hidden from captures are in it.
    pub(crate) fn shown_pixel(
        &mut self,
        output: &Output,
        at: Point<i32, Physical>,
    ) -> Result<[u8; 4], String> {
        let mut r = self.kwin_output_texture(output, false, false)?;
        let at = Point::<i32, smithay::utils::Buffer>::from((
            at.x.clamp(0, r.size.w - 1),
            at.y.clamp(0, r.size.h - 1),
        ));
        let renderer = self.backend.renderer();
        let fb = renderer
            .bind(&mut r.texture)
            .map_err(|e| format!("bind: {e}"))?;
        let mapping = renderer
            .copy_framebuffer(&fb, Rectangle::new(at, (1, 1).into()), Fourcc::Abgr8888)
            .map_err(|e| format!("readback: {e}"))?;
        drop(fb);
        let rgba = renderer
            .map_texture(&mapping)
            .map_err(|e| format!("map: {e}"))?;
        Ok([rgba[0], rgba[1], rgba[2], rgba[3]])
    }

    /// The layout rectangle `rect` at `scale`: each output under it
    /// rendered at its own scale, then blitted into place (scaled with a
    /// linear filter where the scales differ). One output shown whole at
    /// its own scale is its texture as is.
    fn kwin_render_area(
        &mut self,
        rect: Rectangle<i32, Logical>,
        scale: f64,
        cursor: bool,
    ) -> Result<Rendered, String> {
        let outputs: Vec<(Output, Rectangle<i32, Logical>)> = self
            .space
            .outputs()
            .filter_map(|o| {
                let g = self.space.output_geometry(o)?;
                g.overlaps(rect).then(|| (o.clone(), g))
            })
            .collect();
        if let [(o, g)] = outputs.as_slice()
            && *g == rect
            && o.current_scale().fractional_scale() == scale
        {
            return self.kwin_output_texture(o, cursor, true);
        }
        if outputs.is_empty() {
            return Err("the area is off every output".into());
        }
        let mut sources = Vec::with_capacity(outputs.len());
        for (o, g) in &outputs {
            let r = self.kwin_output_texture(o, cursor, true)?;
            sources.push((r.texture, *g, o.current_scale().fractional_scale()));
        }
        let size: Size<i32, Physical> = rect.size.to_f64().to_physical(scale).to_i32_round();
        let renderer = self.backend.renderer();
        let mut texture: GlesTexture = renderer
            .create_buffer(
                Fourcc::Abgr8888,
                size.to_logical(1).to_buffer(1, Transform::Normal),
            )
            .map_err(|e| format!("offscreen buffer: {e}"))?;
        let sync = {
            let mut srcs = Vec::with_capacity(sources.len());
            for (t, g, s) in sources.iter_mut() {
                let fb = renderer
                    .bind(t)
                    .map_err(|e| format!("binding an output: {e}"))?;
                srcs.push((fb, *g, *s));
            }
            let mut fb = renderer
                .bind(&mut texture)
                .map_err(|e| format!("binding the screenshot: {e}"))?;
            let mut frame = renderer
                .render(&mut fb, size, Transform::Normal)
                .map_err(|e| format!("screenshot frame: {e}"))?;
            frame
                .clear(Color32F::BLACK, &[Rectangle::from_size(size)])
                .map_err(|e| format!("clear: {e}"))?;
            for (src, g, s) in &srcs {
                let Some(part) = g.intersection(rect) else {
                    continue;
                };
                let from = Rectangle::new(part.loc - g.loc, part.size)
                    .to_f64()
                    .to_physical(*s)
                    .to_i32_round();
                let to = Rectangle::new(part.loc - rect.loc, part.size)
                    .to_f64()
                    .to_physical(scale)
                    .to_i32_round();
                let filter = if *s == scale {
                    TextureFilter::Nearest
                } else {
                    TextureFilter::Linear
                };
                frame
                    .blit_from(src, from, to, filter)
                    .map_err(|e| format!("blit: {e}"))?;
            }
            frame
                .finish()
                .map_err(|e| format!("finishing the screenshot: {e}"))?
        };
        Ok(Rendered {
            texture,
            size,
            sync,
        })
    }

    /// Window `w` at its output's scale: its surfaces, with the decoration
    /// (shadow included) when asked for, cropped to the client area, the
    /// frame, or the frame and shadow (KWin's `clientGeometry`,
    /// `frameGeometry`, `visibleGeometry`). The pointer only over it.
    fn kwin_render_window(&mut self, w: &Window, o: Options) -> Result<(Rendered, f64), String> {
        let id = crate::shell::window_id(w);
        let scale = self
            .source_geometry(&SourceKey::Window(id))
            .map_or(1.0, |(_, s)| s);
        let loc = self.wm_loc(w);
        let size = w.geometry().size;
        let th = decoration::titlebar_height(&self.config, w);
        let client = Rectangle::new(loc, size);
        let frame = Rectangle::new(loc - Point::from((0, th)), size + Size::from((0, th)));
        let decorated = decoration::decorated(&self.config, w);
        let rect = if !decorated || !o.decoration {
            client
        } else if !o.shadow {
            frame
        } else {
            let m = decoration::visual_margin();
            Rectangle::new(
                frame.loc - Point::from((m, m)),
                frame.size + Size::from((2 * m, 2 * m)),
            )
        };
        let px: Size<i32, Physical> = rect.size.to_f64().to_physical(scale).to_i32_round();
        if px.w <= 0 || px.h <= 0 {
            return Err("the window has no size".into());
        }
        let s = Scale::from(scale);
        let active = self.active_window.as_ref() == Some(w);
        let parts = self.scene_parts();
        let renderer = parts.backend.renderer();
        let mut elements: Vec<CaelumElement<GlesRenderer>> = Vec::new();
        if o.cursor && rect.to_f64().contains(parts.scene.pointer) {
            pointer_elements(
                renderer,
                &mut elements,
                &parts.scene,
                parts.cursor,
                rect.loc,
                s,
            );
        }
        let render_loc = (loc - w.geometry().loc - rect.loc).to_physical_precise_round(scale);
        elements.extend(
            AsRenderElements::<GlesRenderer>::render_elements::<
                WaylandSurfaceRenderElement<GlesRenderer>,
            >(w, renderer, render_loc, s, 1.0)
            .into_iter()
            .map(CaelumElement::from),
        );
        if decorated && o.decoration {
            let frame_loc = (frame.loc - rect.loc).to_physical_precise_round(scale);
            elements.extend(decoration::elements(
                renderer,
                parts.scene.config,
                parts.scene.wm,
                w,
                frame_loc,
                s,
                active,
            ));
        }
        let elements = parts.scene.protocols.color.manage(renderer, None, elements);
        render_into(renderer, px, scale, &elements, Color32F::TRANSPARENT).map(|r| (r, scale))
    }

    /// Reads the screenshot back once the GPU is done, then answers.
    fn kwin_read_back(&mut self, mut r: Rendered, meta: Shot, reply: ShotReply) {
        let renderer = self.backend.renderer();
        let region = Rectangle::from_size(r.size.to_logical(1).to_buffer(1, Transform::Normal));
        let mapping = renderer
            .bind(&mut r.texture)
            .map_err(|e| format!("bind: {e}"))
            .and_then(|fb| {
                renderer
                    .copy_framebuffer(&fb, region, Fourcc::Argb8888)
                    .map_err(|e| format!("readback: {e}"))
            });
        let mapping = match mapping {
            Ok(m) => m,
            Err(e) => {
                tracing::info!("screenshot: {e}");
                let _ = reply.try_send(Err(cancelled()));
                return;
            }
        };
        let done = move |state: &mut State| {
            let mut shot = meta;
            let bytes = state
                .backend
                .renderer()
                .map_texture(&mapping)
                .map(|b| b.to_vec());
            match bytes {
                Ok(mut px) => {
                    if shot.format == FORMAT_RGB32 {
                        // 0xffRRGGBB: opaque whatever the blending left.
                        px.chunks_exact_mut(4).for_each(|p| p[3] = 0xff);
                    }
                    shot.pixels = px;
                    let _ = reply.try_send(Ok(shot));
                }
                Err(e) => {
                    tracing::info!("screenshot mapping: {e}");
                    let _ = reply.try_send(Err(cancelled()));
                }
            }
        };
        self.kwin_after_gpu(r.sync, done);
    }

    /// Runs `then` once `sync` signals: from the loop when the fence can
    /// be exported, else after waiting for it.
    fn kwin_after_gpu(&mut self, sync: SyncPoint, then: impl FnOnce(&mut State) + 'static) {
        let slot: Rc<RefCell<Option<Then>>> = Rc::new(RefCell::new(Some(Box::new(then))));
        if let Some(fd) = sync.export() {
            let theirs = slot.clone();
            let res = self.loop_handle.insert_source(
                Generic::new(fd, Interest::READ, Mode::OneShot),
                move |_, _, state| {
                    if let Some(f) = theirs.borrow_mut().take() {
                        f(state);
                    }
                    Ok(PostAction::Remove)
                },
            );
            if res.is_ok() {
                return;
            }
        }
        let _ = sync.wait();
        let then = slot.borrow_mut().take();
        if let Some(f) = then {
            f(self);
        }
    }

    fn kwin_pick(&mut self, pick: Pick) {
        let kind = match &pick {
            Pick::Shot { kind: 1, .. } | Pick::Color(_) => Kind2::Point,
            _ => Kind2::Window,
        };
        if let Err(e) = self.picker_start(Asker::Kwin, kind) {
            tracing::info!("kwin pick: {e}");
            match pick {
                Pick::Shot { reply, .. } => {
                    let _ = reply.try_send(Err(cancelled()));
                }
                Pick::Info(reply) => {
                    let _ = reply.try_send(Err(KwinError::UserCancel(e)));
                }
                Pick::Color(reply) => {
                    let _ = reply.try_send(Err(PickError::cancelled()));
                }
            }
            return;
        }
        // KWin's prompt (`queryWindowInfo` shows none).
        match &pick {
            Pick::Shot { kind: 0, .. } => self.osd_message(Prompt::ShotWindow),
            Pick::Shot { .. } => self.osd_message(Prompt::ShotScreen),
            Pick::Color(_) => self.osd_message(Prompt::Color),
            Pick::Info(_) => {}
        }
        self.protocols.kwin.pick = Some(pick);
    }

    /// Hook (the picker ended a KWin pick): `at` is where the user clicked
    /// or pressed Enter, `None` when cancelled.
    pub fn kwin_picked(&mut self, at: Option<Point<f64, Logical>>) {
        let Some(pick) = self.protocols.kwin.pick.take() else {
            return;
        };
        match &pick {
            // `SkipsCloseAnimation`: out of the shot.
            Pick::Shot { .. } => self.osd_message_hide(true),
            Pick::Color(_) => self.osd_message_hide(false),
            Pick::Info(_) => {}
        }
        let window_at = |s: &State, p: Point<f64, Logical>| -> Option<Window> {
            match s.under(p).0 {
                Under::Window(w) | Under::Titlebar(w, _) => Some(w),
                Under::Layer(_) | Under::Nothing => None,
            }
        };
        match pick {
            Pick::Shot {
                kind,
                options,
                caller,
                reply,
            } => {
                let Some(at) = at else {
                    let _ = reply.try_send(Err(cancelled()));
                    return;
                };
                if kind == 0 {
                    match window_at(self, at) {
                        // KWin hides nothing in a window shot.
                        Some(w) => self.kwin_shoot(What::Window(w), options, None, reply),
                        None => {
                            let _ = reply.try_send(Err(ShotError::InvalidWindow(
                                "Invalid window requested".into(),
                            )));
                        }
                    }
                    return;
                }
                let what = self.output_at(at).and_then(|o| {
                    let rect = self.space.output_geometry(&o)?;
                    Some(What::Area {
                        rect,
                        screen: Some(o),
                    })
                });
                match what {
                    Some(what) => self.kwin_shoot(what, options, caller, reply),
                    None => {
                        let _ = reply.try_send(Err(ShotError::InvalidScreen(
                            "Invalid screen requested".into(),
                        )));
                    }
                }
            }
            Pick::Info(reply) => {
                let answer = match at {
                    None => Err(KwinError::UserCancel("User cancelled the query".into())),
                    Some(at) => Ok(match window_at(self, at) {
                        Some(w) => self.kwin_window_info(&w),
                        // The desktop: the output's geometry and no uuid,
                        // so Spectacle's screen recording finds the screen
                        // (its window recording reports no window).
                        None => self.kwin_output_info(at),
                    }),
                };
                let _ = reply.try_send(answer);
            }
            Pick::Color(reply) => {
                let answer = match at {
                    None => Err(PickError::cancelled()),
                    Some(at) => self.pixel_at(at).map(qrgba).map_err(|e| {
                        tracing::info!("color pick: {e}");
                        PickError::failed(&e)
                    }),
                };
                let _ = reply.try_send(answer);
            }
        }
    }

    /// A window as KWin's `clientToVariantMap` describes it (the keys
    /// Caelum can fill; geometry is the frame's).
    fn kwin_window_info(&self, w: &Window) -> Info {
        let frame = self.wm_frame(w);
        let app = crate::wm::app_id(w);
        let d = crate::wm::WmData::get(w);
        let policy = d.decoration.get();
        let id = crate::shell::window_id(w);
        let skip = crate::wm::ipc::skips(w);
        vec![
            ("resourceClass", V::S(app.clone())),
            ("resourceName", V::S(app.clone())),
            ("desktopFile", V::S(app)),
            ("role", V::S(String::new())),
            ("caption", V::S(crate::wm::title(w))),
            ("clientMachine", V::S(String::new())),
            ("localhost", V::B(true)),
            ("type", V::I(0)),
            ("x", V::D(f64::from(frame.loc.x))),
            ("y", V::D(f64::from(frame.loc.y))),
            ("width", V::D(f64::from(frame.size.w))),
            ("height", V::D(f64::from(frame.size.h))),
            ("minimized", V::B(d.minimized.get())),
            ("fullscreen", V::B(d.fullscreen.get())),
            ("keepAbove", V::B(d.keep_above.get())),
            ("keepBelow", V::B(d.keep_below.get())),
            (
                "noBorder",
                V::B(policy == caelum_config::DecorationPolicy::None),
            ),
            ("decorationPolicy", V::I(policy as i32)),
            ("excludeFromCapture", V::B(d.exclude_from_capture.get())),
            ("skipTaskbar", V::B(skip.taskbar)),
            ("skipPager", V::B(skip.pager)),
            ("skipSwitcher", V::B(skip.switcher)),
            ("uuid", V::S(super::window_uuid(id))),
            ("pid", V::I(self.wm_pid(w).unwrap_or(0))),
        ]
    }

    /// The output under `at` as a window-like description with no uuid.
    fn kwin_output_info(&self, at: Point<f64, Logical>) -> Info {
        let g = self
            .output_at(at)
            .and_then(|o| self.space.output_geometry(&o))
            .unwrap_or_default();
        vec![
            ("resourceClass", V::S(String::new())),
            ("desktopFile", V::S(String::new())),
            ("caption", V::S(String::new())),
            ("x", V::D(f64::from(g.loc.x))),
            ("y", V::D(f64::from(g.loc.y))),
            ("width", V::D(f64::from(g.size.w))),
            ("height", V::D(f64::from(g.size.h))),
            ("uuid", V::S(String::new())),
        ]
    }
}

/// Renders `elements` (top first) into a new `size` texture.
fn render_into<E: RenderElement<GlesRenderer>>(
    renderer: &mut GlesRenderer,
    size: Size<i32, Physical>,
    scale: f64,
    elements: &[E],
    clear: Color32F,
) -> Result<Rendered, String> {
    let mut texture: GlesTexture = renderer
        .create_buffer(
            Fourcc::Abgr8888,
            size.to_logical(1).to_buffer(1, Transform::Normal),
        )
        .map_err(|e| format!("offscreen buffer: {e}"))?;
    let sync = {
        let mut fb = renderer
            .bind(&mut texture)
            .map_err(|e| format!("binding offscreen buffer: {e}"))?;
        let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
        tracker
            .render_output(renderer, &mut fb, 0, elements, clear)
            .map_err(|e| format!("rendering: {e:?}"))?
            .sync
    };
    Ok(Rendered {
        texture,
        size,
        sync,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn colours_pack_as_qcolor_rgba() {
        assert_eq!(super::qrgba([1.0, 0.0, 0.0]), 0xffff_0000);
        assert_eq!(super::qrgba([0.0, 128.0 / 255.0, 1.0]), 0xff00_80ff);
        assert_eq!(super::qrgba([-0.1, 2.0, 0.5]), 0xff00_ff80);
    }
}

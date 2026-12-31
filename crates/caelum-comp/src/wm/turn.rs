//! KWin's `screentransform` effect (`plugins/screentransform`): when an
//! output turns (its transform changes), the frame it showed turns with it
//! and fades into the new one. One quad: the frame before and the frame
//! now, mixed by the time line's value `b`, rotated about the screen's
//! centre by the turn's angle times `1 − b`, its size going from the old
//! layout's to the new; 250 ms InOutCubic, scaled by the animation speed.
//!
//! As in KWin the frame now is drawn offscreen every repaint and the
//! screen is cleared to black around the quad. Only the output's frames
//! turn: captures and screenshots render the plain new layout. The pointer
//! stays upright on top (KWin's cursor plane; in the nested window it turns
//! along).

use std::cell::{Cell, RefCell};

use cgmath::{Matrix3, Rad, Vector2};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, RenderElementStates};
use smithay::backend::renderer::gles::{GlesError, GlesFrame, GlesRenderer, GlesTexture};
use smithay::backend::renderer::utils::{CommitCounter, OpaqueRegions};
use smithay::backend::renderer::{Bind, Color32F, Frame, Offscreen, Texture};
use smithay::output::Output;
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform};

use super::fx::{Curve, Timeline};
use crate::color::Managed;
use crate::render::{Scene, clear_color, output_elements};
use crate::state::State;

/// `state.m_timeLine.setDuration(animationTime(250ms))`.
const TURN_MS: u32 = 250;

/// One output turning (KWin's `ScreenState`).
pub struct Turn {
    output: Output,
    /// The frame as it was, the old layout upright (`m_prev`).
    before: GlesTexture,
    /// The old layout's size (`m_oldGeometry`).
    old_size: Size<f64, Logical>,
    /// `transformAngle(new, old)`, in degrees.
    angle: f64,
    pub timeline: Timeline,
    /// The frame now (`m_current`), kept between repaints with its own
    /// damage tracker; `None` until the first.
    now: RefCell<Option<(GlesTexture, OutputDamageTracker)>>,
    /// What the last frame now presented: its surfaces keep the output as
    /// their primary one (frame callbacks go on while it turns).
    presented: RefCell<RenderElementStates>,
    id: Id,
    commit: Cell<CommitCounter>,
}

impl Turn {
    pub fn moving(&self) -> bool {
        !self.timeline.done()
    }

    pub fn output(&self) -> &Output {
        &self.output
    }
}

/// `transformAngle`: the shortest turn from `old` to `new` in degrees
/// (KWin's `% 4`). Between two flipped transforms the screen turns the
/// other way, so the angle changes sign: KWin's would start such a quarter
/// turn half a turn off. From flipped to not (or back) no turn matches;
/// that one keeps KWin's angle.
pub fn angle(new: Transform, old: Transform) -> f64 {
    use Transform as T;
    let quarter = |t: Transform| match t {
        T::Normal | T::Flipped => 0,
        T::_90 | T::Flipped90 => 1,
        T::_180 | T::Flipped180 => 2,
        T::_270 | T::Flipped270 => 3,
    };
    let flipped =
        |t: Transform| matches!(t, T::Flipped | T::Flipped90 | T::Flipped180 | T::Flipped270);
    let a = (quarter(new) - quarter(old)) * 90;
    let a = if a > 180 {
        a - 360
    } else if a < -180 {
        a + 360
    } else {
        a
    };
    f64::from(if flipped(new) && flipped(old) { -a } else { a })
}

/// KWin's `lerp(RectF, RectF, t)`: the size between, about `new`'s centre
/// (output pixels).
pub fn quad(
    old: Size<f64, Physical>,
    new: Rectangle<f64, Physical>,
    t: f64,
) -> Rectangle<f64, Physical> {
    let w = (1.0 - t) * old.w + t * new.size.w;
    let h = (1.0 - t) * old.h + t * new.size.h;
    let cx = new.loc.x + new.size.w / 2.0;
    let cy = new.loc.y + new.size.h / 2.0;
    Rectangle::new((cx - w / 2.0, cy - h / 2.0).into(), (w, h).into())
}

/// Renders `elements` (in `size` output pixels at `scale`) into `into`
/// with `tracker`: all of it when `fresh`, else what changed. Gives the
/// elements' states.
fn render_into(
    renderer: &mut GlesRenderer,
    into: &mut GlesTexture,
    tracker: &mut OutputDamageTracker,
    fresh: bool,
    elements: &[Managed],
    clear: Color32F,
) -> Result<RenderElementStates, String> {
    let mut fb = renderer.bind(into).map_err(|e| format!("bind: {e}"))?;
    tracker
        .render_output(
            renderer,
            &mut fb,
            if fresh { 0 } else { 1 },
            elements,
            clear,
        )
        .map(|r| r.states)
        .map_err(|e| format!("render: {e:?}"))
}

/// A texture for a whole frame: half floats as KWin's (`GL_RGBA16F`) if
/// the GPU draws into them, else 8 bits a channel.
fn frame_texture(
    renderer: &mut GlesRenderer,
    size: Size<i32, Physical>,
) -> Result<GlesTexture, String> {
    let buf = size.to_logical(1).to_buffer(1, Transform::Normal);
    if let Ok(mut t) = renderer.create_buffer(Fourcc::Abgr16161616f, buf) {
        let drawable = renderer.bind(&mut t).is_ok();
        if drawable {
            return Ok(t);
        }
    }
    renderer
        .create_buffer(Fourcc::Abgr8888, buf)
        .map_err(|e| format!("frame texture: {e}"))
}

/// The output's size in output pixels (its layout, upright) and scale.
fn frame_size(scene: &Scene, output: &Output) -> Option<(Size<i32, Physical>, f64)> {
    let geo = scene.space.output_geometry(output)?;
    let scale = output.current_scale().fractional_scale();
    Some((geo.size.to_f64().to_physical(scale).to_i32_round(), scale))
}

impl State {
    /// Hook (`output_change_apply`, before the change; KWin's
    /// `LogicalOutput::aboutToChange`): `output` turns to `to`. Keeps the
    /// frame it shows now (without the pointer) and starts the turn.
    pub fn turn_start(&mut self, output: &Output, to: Transform) {
        let from = output.current_transform();
        if from == to || !self.config.effects.screentransform {
            return;
        }
        // A turn still running leaves its frame out (`m_capturing`).
        self.wm.fx.turns.retain(|t| t.output != *output);
        let ms = self.fx_ms(TURN_MS);
        let clear = clear_color(&self.config);
        let before = {
            let parts = self.scene_parts();
            let Some((size, scale)) = frame_size(&parts.scene, output) else {
                return;
            };
            let renderer = parts.backend.renderer();
            let elements = output_elements(renderer, &parts.scene, parts.cursor, output, false);
            let elements = crate::protocols::blur::manage(
                renderer,
                &parts.scene,
                output,
                Some(output),
                elements,
                clear,
            );
            let clear = parts.scene.protocols.color.clear_color(Some(output), clear);
            let made = frame_texture(renderer, size).and_then(|mut t| {
                let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
                render_into(renderer, &mut t, &mut tracker, true, &elements, clear).map(|_| t)
            });
            match made {
                Ok(t) => t,
                Err(e) => return tracing::warn!("screen transform: {e}"),
            }
        };
        let Some(geo) = self.space.output_geometry(output) else {
            return;
        };
        self.wm.fx.turns.push(Turn {
            output: output.clone(),
            before,
            old_size: geo.size.to_f64(),
            angle: angle(to, from),
            timeline: Timeline::new(ms, Curve::InOutCubic),
            now: RefCell::new(None),
            presented: RefCell::default(),
            id: Id::new(),
            commit: Cell::new(CommitCounter::default()),
        });
        self.queue_redraw(output);
    }
}

/// A frame of `output` (`elements` in its colours, the first `extras` of
/// them the pointer's: kept upright on top) while it turns: the frame now
/// drawn offscreen, then the one quad. Anything else as it is.
pub fn manage(
    renderer: &mut GlesRenderer,
    scene: &Scene,
    output: &Output,
    mut elements: Vec<Managed>,
    extras: usize,
    clear: Color32F,
) -> Vec<Managed> {
    let Some(t) = scene.wm.fx.turns.iter().find(|t| t.output == *output) else {
        return elements;
    };
    let Some((size, scale)) = frame_size(scene, output) else {
        return elements;
    };
    let extras = extras.min(elements.len());
    let below = elements.split_off(extras);
    let clear = scene.protocols.color.clear_color(Some(output), clear);
    let mut now = t.now.borrow_mut();
    let fresh = now
        .as_ref()
        .is_none_or(|(tex, _)| tex.size() != size.to_logical(1).to_buffer(1, Transform::Normal));
    if fresh {
        match frame_texture(renderer, size) {
            Ok(tex) => {
                *now = Some((
                    tex,
                    OutputDamageTracker::new(size, scale, Transform::Normal),
                ))
            }
            Err(e) => {
                tracing::warn!("screen transform: {e}");
                elements.extend(below);
                return elements;
            }
        }
    }
    let Some((tex, tracker)) = now.as_mut() else {
        elements.extend(below);
        return elements;
    };
    match render_into(renderer, tex, tracker, fresh, &below, clear) {
        Ok(states) => *t.presented.borrow_mut() = states,
        Err(e) => {
            tracing::warn!("screen transform: {e}");
            elements.extend(below);
            return elements;
        }
    }
    let blend = t.timeline.value();
    let mut commit = t.commit.get();
    commit.increment();
    t.commit.set(commit);
    let turned = Turned {
        id: t.id.clone(),
        commit,
        area: Rectangle::from_size(size),
        before: t.before.clone(),
        now: tex.clone(),
        old: t.old_size.to_physical(scale),
        angle: t.angle * (1.0 - blend),
        blend,
    };
    elements.push(Managed::output_space(super::fx::turned(turned)));
    elements
}

/// `states` of a frame of `output` with what its turn drew offscreen (for
/// `render::post_render`), or `None` if it is not turning.
pub fn presented(
    fx: &super::fx::Fx,
    output: &Output,
    states: &RenderElementStates,
) -> Option<RenderElementStates> {
    let t = fx.turns.iter().find(|t| t.output == *output)?;
    let mut all = states.clone();
    all.states.extend(
        t.presented
            .borrow()
            .states
            .iter()
            .map(|(k, v)| (k.clone(), *v)),
    );
    Some(all)
}

/// The turning frame as one element over the whole output.
#[derive(Debug, Clone)]
pub struct Turned {
    id: Id,
    commit: CommitCounter,
    /// The whole output (output pixels).
    area: Rectangle<i32, Physical>,
    before: GlesTexture,
    now: GlesTexture,
    /// The old layout's size (output pixels).
    old: Size<f64, Physical>,
    /// Degrees still to turn.
    angle: f64,
    /// The time line's value: how much of the frame now shows.
    blend: f64,
}

/// The unit square onto quad `q` turned by `angle` degrees about its
/// centre (KWin's `translate(o)·rotate(angle, 0, 0, 1)·translate(−o)` on
/// the quad's vertices, y down).
fn quad_matrix(q: Rectangle<f64, Physical>, angle: f64) -> Matrix3<f32> {
    let c = q.loc + Point::from((q.size.w / 2.0, q.size.h / 2.0));
    Matrix3::from_translation(Vector2::new(c.x as f32, c.y as f32))
        * Matrix3::from_angle_z(Rad(angle.to_radians() as f32))
        * Matrix3::from_translation(Vector2::new(-q.size.w as f32 / 2.0, -q.size.h as f32 / 2.0))
        * Matrix3::from_nonuniform_scale(q.size.w as f32, q.size.h as f32)
}

impl Element for Turned {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(self.now.size()).to_f64()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.area
    }

    /// It clears and covers the whole output itself.
    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::from_slice(&[self.area])
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlesRenderer> for Turned {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        // Black around the quad; then `mix(previous, current, b)`: the
        // frame now, opaque, and the frame before over it at `1 − b` (both
        // opaque, so the same).
        frame.clear(Color32F::new(0.0, 0.0, 0.0, 1.0), &[dst])?;
        let m = quad_matrix(quad(self.old, dst.to_f64(), self.blend), self.angle);
        let unit = Matrix3::from_nonuniform_scale(1.0, 1.0);
        frame.render_texture(
            &self.now,
            unit,
            m,
            Some([0.0f32, 0.0, 1.0, 1.0]),
            1.0,
            None,
            &[],
        )?;
        let before = (1.0 - self.blend) as f32;
        if before > 0.0 {
            frame.render_texture(
                &self.before,
                unit,
                m,
                Some([0.0f32, 0.0, 1.0, 1.0]),
                before,
                None,
                &[],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn angle_is_the_short_way() {
        assert_eq!(angle(Transform::_90, Transform::Normal), 90.0);
        assert_eq!(angle(Transform::Normal, Transform::_90), -90.0);
        assert_eq!(angle(Transform::_270, Transform::Normal), -90.0);
        assert_eq!(angle(Transform::Normal, Transform::_270), 90.0);
        assert_eq!(angle(Transform::_180, Transform::Normal), 180.0);
        assert_eq!(angle(Transform::Flipped90, Transform::Normal), 90.0);
        assert_eq!(angle(Transform::Flipped, Transform::Normal), 0.0);
        // Both flipped: the other way round.
        assert_eq!(angle(Transform::Flipped270, Transform::Flipped180), -90.0);
    }

    #[test]
    fn quad_goes_from_the_old_size_to_the_new_about_the_centre() {
        let new = Rectangle::<f64, Physical>::new((0.0, 0.0).into(), (1080.0, 1920.0).into());
        let old = Size::<f64, Physical>::from((1920.0, 1080.0));
        let q0 = quad(old, new, 0.0);
        assert_eq!(
            q0,
            Rectangle::new((-420.0, 420.0).into(), (1920.0, 1080.0).into())
        );
        assert_eq!(quad(old, new, 1.0), new);
        let h = quad(old, new, 0.5);
        assert_eq!(h.size, Size::from((1500.0, 1500.0)));
        assert_eq!(h.loc, Point::from((-210.0, 210.0)));
    }

    /// The quad's corners under the matrix: unturned it is the quad; a
    /// quarter turn takes the top-left corner to the top-right (y down,
    /// as KWin's `rotate(angle, 0, 0, 1)` in logical coordinates).
    #[test]
    fn matrix_maps_the_unit_square_onto_the_turned_quad() {
        let at = |m: Matrix3<f32>, x: f32, y: f32| {
            let p = m * cgmath::Vector3::new(x, y, 1.0);
            ((p.x * 10.0).round() / 10.0, (p.y * 10.0).round() / 10.0)
        };
        let q = Rectangle::<f64, Physical>::new((100.0, 50.0).into(), (400.0, 200.0).into());
        assert_eq!(at(quad_matrix(q, 0.0), 0.0, 0.0), (100.0, 50.0));
        assert_eq!(at(quad_matrix(q, 0.0), 1.0, 1.0), (500.0, 250.0));
        // 90°: (−200, −100) from the centre goes to (100, −200).
        assert_eq!(at(quad_matrix(q, 90.0), 0.0, 0.0), (400.0, -50.0));
    }

    /// Smithay's projection for a frame of an output with transform `t`
    /// whose layout is `size` (`GlesRenderer::render` with the damage
    /// tracker's inverted transform).
    fn projection(t: Transform, size: Size<f64, Physical>) -> Matrix3<f32> {
        let mut ortho = Matrix3::from_nonuniform_scale(2.0 / size.w as f32, -2.0 / size.h as f32);
        ortho.z.x = -1.0;
        ortho.z.y = 1.0;
        let flip = Matrix3::new(1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0);
        flip * t.invert().matrix() * ortho
    }

    /// The turn's first frame is the last one before it, on the screen:
    /// each corner of the frame before lands where the old transform put
    /// it, for every quarter turn, the flipped ones too.
    #[test]
    fn first_frame_of_a_turn_matches_the_last_one() {
        use Transform as T;
        let mode = Size::<f64, Physical>::from((1920.0, 1080.0));
        let layout = |t: T| t.transform_size(mode);
        let ndc = |m: Matrix3<f32>, x: f64, y: f64| {
            let p = m * cgmath::Vector3::new(x as f32, y as f32, 1.0);
            ((p.x * 1e4).round() / 1e4, (p.y * 1e4).round() / 1e4)
        };
        let all = [T::Normal, T::_90, T::_180, T::_270];
        let flipped = [T::Flipped, T::Flipped90, T::Flipped180, T::Flipped270];
        for set in [all, flipped] {
            for old in set {
                for new in set {
                    let (a, b) = (layout(old), layout(new));
                    let q = quad(a, Rectangle::from_size(b), 0.0);
                    let first = projection(new, b) * quad_matrix(q, angle(new, old));
                    for (x, y) in [(0.0, 0.0), (a.w, 0.0), (0.0, a.h)] {
                        assert_eq!(
                            ndc(first, x / a.w, y / a.h),
                            ndc(projection(old, a), x, y),
                            "{old:?} → {new:?} at ({x}, {y})"
                        );
                    }
                }
            }
        }
    }
}

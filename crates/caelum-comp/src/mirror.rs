//! Mirroring (the Display page's "Replica of", KWin's replication source). An output whose `[[output]]`
//! names a `mirror` source leaves the layout and loses its wl_output global,
//! as KWin's replicas are no logical outputs, but stays lit: each frame it
//! draws the source's scene, scaled to fit and centred, with black bars on
//! the sides it does not fill (KWin's `renderOffset`). The scene is built
//! for a view of the layout that has the replica's aspect ratio, at the
//! replica's scale set to physical pixels per layout pixel (so no element
//! is scaled twice and the render's own scale agrees), and the bars cover
//! what the view shows beyond the source. A source must be in the layout itself, so chains and cycles
//! resolve to plain outputs and one output always stays in the layout.

use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::Id;
use smithay::backend::renderer::utils::CommitCounter;
use smithay::desktop::{Space, Window, layer_map_for_output};
use smithay::output::Output;
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale, Size};

use crate::state::State;

/// The source `output` mirrors: its config's `mirror`, when that output is
/// in the layout.
pub fn source_of(space: &Space<Window>, config: &caelum_config::Config, output: &Output) -> Option<Output> {
    let name = config.output(&output.name())?.mirror.clone()?;
    space.outputs().find(|o| o.name() == name && *o != output).cloned()
}

/// How a replica shows its source.
pub struct View {
    pub source: Output,
    /// The part of the layout the replica shows: the source's rectangle
    /// widened (or heightened) to the replica's aspect ratio, centred.
    pub geo: Rectangle<i32, Logical>,
    /// Physical pixels of the replica per logical pixel of the layout.
    pub scale: Scale<f64>,
    /// Where the source lands on the replica, in its pixels.
    pub inner: Rectangle<i32, Physical>,
    /// The replica's size in pixels, as rendered.
    pub size: Size<i32, Physical>,
}

/// A replica's view of the layout, its scale, and where the source lands.
type Fit = (Rectangle<i32, Logical>, f64, Rectangle<i32, Physical>);

/// The view of a replica of size `size` (physical, as rendered) on a
/// source at `src` in the layout.
pub fn fit(src: Rectangle<i32, Logical>, size: Size<i32, Physical>) -> Option<Fit> {
    if src.size.w <= 0 || src.size.h <= 0 || size.w <= 0 || size.h <= 0 {
        return None;
    }
    let k = (f64::from(size.w) / f64::from(src.size.w)).min(f64::from(size.h) / f64::from(src.size.h));
    let w = (f64::from(size.w) / k).round() as i32;
    let h = (f64::from(size.h) / k).round() as i32;
    let loc = src.loc - Point::from(((w - src.size.w) / 2, (h - src.size.h) / 2));
    let geo = Rectangle::new(loc, (w, h).into());
    let inner = Rectangle::new(src.loc - loc, src.size)
        .to_f64()
        .to_physical(k)
        .to_i32_round();
    Some((geo, k, inner))
}

/// The view of `output` if it is a replica now (out of the layout, with a
/// source in it).
pub fn view(space: &Space<Window>, config: &caelum_config::Config, output: &Output) -> Option<View> {
    if space.output_geometry(output).is_some() {
        return None;
    }
    let source = source_of(space, config, output)?;
    let src = space.output_geometry(&source)?;
    let mode = output.current_mode()?;
    let size = output.current_transform().transform_size(mode.size);
    let (geo, k, inner) = fit(src, size)?;
    Some(View { source, geo, scale: Scale::from(k), inner, size })
}

/// Ids of an output's bars, kept on its `Output` so damage tracking sees
/// the same elements frame after frame; set 0 for mirroring, 1 for
/// overscan (`overscan.rs`).
struct Bars<const SET: u8>([Id; 4]);

/// Black bars over the parts of `size` outside `inner`, top first.
pub fn bars<const SET: u8>(output: &Output, size: Size<i32, Physical>, inner: Rectangle<i32, Physical>) -> Vec<SolidColorRenderElement> {
    output
        .user_data()
        .insert_if_missing_threadsafe(|| Bars::<SET>([Id::new(), Id::new(), Id::new(), Id::new()]));
    let Some(Bars(ids)) = output.user_data().get::<Bars<SET>>() else {
        return Vec::new();
    };
    let (x0, y0) = (inner.loc.x.max(0), inner.loc.y.max(0));
    let (x1, y1) = ((inner.loc.x + inner.size.w).min(size.w), (inner.loc.y + inner.size.h).min(size.h));
    let rects: [Rectangle<i32, Physical>; 4] = [
        Rectangle::new((0, 0).into(), (size.w, y0).into()),
        Rectangle::new((0, y1).into(), (size.w, size.h - y1).into()),
        Rectangle::new((0, y0).into(), (x0, y1 - y0).into()),
        Rectangle::new((x1, y0).into(), (size.w - x1, y1 - y0).into()),
    ];
    ids.iter()
        .zip(rects)
        .filter(|(_, r)| r.size.w > 0 && r.size.h > 0)
        .map(|(id, r)| {
            SolidColorRenderElement::new(id.clone(), r, CommitCounter::default(), [0.0, 0.0, 0.0, 1.0], Kind::Unspecified)
        })
        .collect()
}

impl State {
    /// The lit outputs mirroring `output` now.
    pub fn mirror_replicas(&self, output: &Output) -> Vec<Output> {
        self.outputs
            .iter()
            .map(|o| &o.output)
            .filter(|o| self.space.output_geometry(o).is_none())
            .filter(|o| source_of(&self.space, &self.config, o).as_ref() == Some(output))
            .cloned()
            .collect()
    }

    /// Hook: outputs, or what the config says they mirror, changed.
    /// Outputs that are to mirror one in the layout leave it; those that
    /// stop mirroring (or whose source went) come back where they were.
    pub fn mirrors_update(&mut self) {
        let lit: Vec<Output> = self.outputs.iter().map(|o| o.output.clone()).collect();
        let mut changed = false;
        for o in &lit {
            let wanted = source_of(&self.space, &self.config, o).is_some();
            let mirroring = self.space.output_geometry(o).is_none();
            if wanted && !mirroring {
                let at = self.space.output_geometry(o).map(|g| g.loc);
                self.space.unmap_output(o);
                o.change_current_state(None, None, None, at);
                if let Some(s) = self.outputs.iter().find(|s| &s.output == o) {
                    self.display_handle.disable_global::<State>(s.global.clone());
                }
                for l in layer_map_for_output(o).layers().cloned().collect::<Vec<_>>() {
                    l.layer_surface().send_close();
                }
                tracing::info!(output = o.name(), "mirroring");
                changed = true;
            } else if !wanted && mirroring {
                let scale = self.config.output(&o.name()).map_or(1.0, |c| c.scale);
                o.change_current_state(None, None, Some(smithay::output::Scale::Fractional(scale)), None);
                self.space.map_output(o, o.current_location());
                let global = o.create_global::<State>(&self.display_handle);
                if let Some(s) = self.outputs.iter_mut().find(|s| &s.output == o) {
                    let old = std::mem::replace(&mut s.global, global);
                    self.retire_global(old);
                }
                tracing::info!(output = o.name(), "mirroring ended");
                changed = true;
            }
            // A replica renders at physical pixels per layout pixel.
            if let Some(v) = wanted.then(|| view(&self.space, &self.config, o)).flatten()
                && (o.current_scale().fractional_scale() - v.scale.x).abs() > 1e-9
            {
                o.change_current_state(None, None, Some(smithay::output::Scale::Fractional(v.scale.x)), None);
                changed = true;
            }
        }
        if changed {
            self.pointer_after_outputs_changed();
            self.wm_outputs_changed();
            self.ipc_outputs_changed();
            self.kde_output_changed();
            self.queue_redraw_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_with_bars() {
        // An 800x600 source on a 960x540 replica: scaled by 0.9 to
        // 720x540, 120 pixels of bar left and right.
        let src = Rectangle::new((100, 0).into(), (800, 600).into());
        let (geo, k, inner) = fit(src, (960, 540).into()).unwrap();
        assert!((k - 0.9).abs() < 1e-12);
        assert_eq!(geo, Rectangle::new((-33, 0).into(), (1067, 600).into()));
        assert_eq!(inner, Rectangle::new((120, 0).into(), (720, 540).into()));
        // The same aspect ratio: no bars, the whole replica.
        let (geo, k, inner) = fit(src, (1600, 1200).into()).unwrap();
        assert_eq!((geo, k), (src, 2.0));
        assert_eq!(inner, Rectangle::from_size((1600, 1200).into()));
        // Taller: bars above and below.
        let (_, _, inner) = fit(src, (800, 800).into()).unwrap();
        assert_eq!(inner, Rectangle::new((0, 100).into(), (800, 600).into()));
        assert!(fit(src, (0, 10).into()).is_none());
    }

    #[test]
    fn bars_cover_the_rest() {
        let output = Output::new("X".into(), smithay::output::PhysicalProperties {
            size: (0, 0).into(),
            subpixel: smithay::output::Subpixel::Unknown,
            make: "x".into(),
            model: "y".into(),
        });
        use smithay::backend::renderer::element::Element;
        let geo = |e: &SolidColorRenderElement| e.geometry(Scale::from(1.0));
        let b = bars::<0>(&output, (960, 540).into(), Rectangle::new((120, 0).into(), (720, 540).into()));
        let got: Vec<_> = b.iter().map(geo).collect();
        assert_eq!(got, [
            Rectangle::new((0, 0).into(), (120, 540).into()),
            Rectangle::new((840, 0).into(), (120, 540).into()),
        ]);
        // The same ids each frame.
        let again = bars::<0>(&output, (960, 540).into(), Rectangle::new((120, 0).into(), (720, 540).into()));
        assert_eq!(b.iter().map(|e| e.id().clone()).collect::<Vec<_>>(), again.iter().map(|e| e.id().clone()).collect::<Vec<_>>());
        assert!(bars::<0>(&output, (960, 540).into(), Rectangle::from_size((960, 540).into())).is_empty());
        // The other set has its own ids.
        let other = bars::<1>(&output, (960, 540).into(), Rectangle::new((120, 0).into(), (720, 540).into()));
        assert_ne!(other[0].id(), b[0].id());
    }
}

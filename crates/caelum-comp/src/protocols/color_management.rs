//! wp_color_management_v1 (staging), version 3, with KWin 6.8's feature
//! set: parametric descriptions (named or custom primaries, the transfer
//! functions gamma 2.2, PQ, linear, BT.1886, HLG and compound power 2.4,
//! luminances, mastering metadata), Windows scRGB and BT.2100, five
//! rendering intents, no ICC. Outputs report the description `color.rs`
//! renders them in; a surface's preferred description is its output's.
//!
//! A surface's description and intent are double-buffered (Smithay's
//! cached state, `color::SurfaceColor`); `color::ColorState::manage` reads
//! the committed ones when it builds a frame.

use std::sync::{Arc, Mutex};

use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::desktop::utils::surface_primary_scanout_output;
use smithay::output::{Output, WeakOutput};
use smithay::reexports::wayland_protocols::wp::color_management::v1::server::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
    wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
    wp_color_manager_v1::{self, WpColorManagerV1},
    wp_image_description_creator_icc_v1::{self, WpImageDescriptionCreatorIccV1},
    wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
};
use smithay::wayland::compositor::{add_post_commit_hook, with_states};

use crate::color::{Colorimetry, Description, Intent, Named, Record, SurfaceColor, Tf, TfKind, Xy};
use crate::state::State;

use wp_color_manager_v1::{Feature, Primaries, RenderIntent, TransferFunction};

/// Protocol objects that receive events later.
#[derive(Debug, Default)]
pub struct ColorManagement {
    outputs: Vec<(WpColorManagementOutputV1, WeakOutput)>,
    feedback: Vec<Feedback>,
    /// `get_information` answers, sent after the request returns: their
    /// last event, `done`, destroys the object, and wayland-backend
    /// panics if a request handler destroys the object it creates.
    information: Vec<(WpImageDescriptionInfoV1, Arc<Record>)>,
}

#[derive(Debug)]
struct Feedback {
    object: WpColorManagementSurfaceFeedbackV1,
    surface: Weak<WlSurface>,
    /// The id of the preferred description last announced.
    sent: u64,
}

impl ColorManagement {
    pub fn new(dh: &DisplayHandle) -> ColorManagement {
        dh.create_global::<State, WpColorManagerV1, _>(3, ());
        ColorManagement::default()
    }
}

/// Whether a surface has its `wp_color_management_surface_v1`, and the
/// description id it last committed (to redraw when that changes).
#[derive(Debug, Default)]
struct SurfaceMark {
    taken: bool,
    committed: Option<(u64, Intent)>,
}

fn mark<T>(surface: &WlSurface, f: impl FnOnce(&mut SurfaceMark) -> T) -> T {
    with_states(surface, |s| {
        let m = s
            .data_map
            .get_or_insert_threadsafe(|| Mutex::new(SurfaceMark::default()));
        f(&mut m.lock().unwrap())
    })
}

/// Splits an id for `ready2` and `preferred_changed2`.
fn hi_lo(id: u64) -> (u32, u32) {
    ((id >> 32) as u32, id as u32)
}

/// Sends `ready`/`ready2` for `record` on a fresh description object.
fn ready(data_init: &mut DataInit<'_, State>, id: New<WpImageDescriptionV1>, record: Arc<Record>) {
    let rid = record.id;
    let obj = data_init.init(id, Some(record));
    if obj.version() >= 2 {
        let (hi, lo) = hi_lo(rid);
        obj.ready2(hi, lo);
    } else {
        obj.ready(rid as u32);
    }
}

fn failed(
    data_init: &mut DataInit<'_, State>,
    id: New<WpImageDescriptionV1>,
    cause: wp_image_description_v1::Cause,
    msg: &str,
) {
    data_init.init(id, None).failed(cause, msg.into());
}

impl State {
    /// The description `surface` should be drawn in: its output's (KWin
    /// uses the window's output), or the first output's before it is shown.
    fn color_preferred(&self, surface: &WlSurface) -> Arc<Record> {
        let color = &self.protocols.color;
        let output = with_states(surface, |s| surface_primary_scanout_output(surface, s));
        match output.as_ref().and_then(|o| color.output(o)) {
            Some(o) => o.record.clone(),
            None => color
                .outputs
                .first()
                .map_or_else(|| color.srgb.clone(), |o| o.record.clone()),
        }
    }

    /// Hook: `output` was added (`State::add_output`); `chromaticity` is
    /// its EDID's (udev, once it has read it).
    pub fn color_output_added(&mut self, output: &Output, chromaticity: Option<[u16; 8]>) {
        let native = chromaticity.and_then(crate::color::edid_colorimetry);
        let profile = self.color_profile_of(output, native);
        let edid = self
            .config
            .output(&output.name())
            .is_some_and(|c| c.color_profile == caelum_config::ColorProfile::Edid);
        if edid {
            match native {
                Some(n) => tracing::info!(
                    output = output.name(),
                    red = ?(n.red.x, n.red.y),
                    green = ?(n.green.x, n.green.y),
                    blue = ?(n.blue.x, n.blue.y),
                    white = ?(n.white.x, n.white.y),
                    "color: EDID primaries"
                ),
                None if chromaticity.is_some() => tracing::warn!(
                    output = output.name(),
                    "color: the EDID's primaries are unusable; the output stays sRGB"
                ),
                None => {}
            }
        }
        if self.protocols.color.set_output(output, native, profile) {
            self.color_output_changed(output);
        } else {
            // A new DRM surface starts at 8 bits.
            let deep = self.protocols.color.converts_srgb(output);
            self.backend.set_deep(output, deep);
        }
    }

    /// Hook: `output` is gone (`State::remove_output`).
    pub fn color_output_removed(&mut self, output: &Output) {
        self.protocols.color.remove_output(output);
    }

    /// Hook: the config was reloaded: profiles may have changed.
    pub fn color_config_reloaded(&mut self) {
        let outputs: Vec<(Output, Option<Colorimetry>)> = self
            .protocols
            .color
            .outputs
            .iter()
            .map(|o| (o.output.clone(), o.native))
            .collect();
        for (output, native) in outputs {
            let profile = self.color_profile_of(&output, native);
            if self.protocols.color.set_output(&output, native, profile) {
                tracing::info!(output = output.name(), "color: profile changed");
                self.color_output_changed(&output);
            }
            self.gamma_reapply(&output);
        }
    }

    /// The primaries `output`'s profile gives it (`None`: sRGB): its
    /// EDID's, or its ICC profile's, which is (re)loaded here and kept for
    /// the gamma LUT (`icc.rs`).
    fn color_profile_of(&self, output: &Output, native: Option<Colorimetry>) -> Option<Colorimetry> {
        let config = self.config.output(&output.name());
        let source = config.map(|c| c.color_profile).unwrap_or_default();
        let path = config.and_then(|c| c.icc_profile.clone());
        let icc = match (source, path) {
            (caelum_config::ColorProfile::Icc, Some(path)) => match crate::icc::load(&path) {
                Ok(p) => {
                    let c = &p.colorimetry;
                    tracing::info!(
                        output = output.name(),
                        path,
                        red = ?(c.red.x, c.red.y),
                        green = ?(c.green.x, c.green.y),
                        blue = ?(c.blue.x, c.blue.y),
                        white = ?(c.white.x, c.white.y),
                        "color: ICC profile"
                    );
                    Some(p)
                }
                Err(e) => {
                    tracing::warn!(output = output.name(), "color: ICC profile not used: {e}");
                    None
                }
            },
            _ => None,
        };
        let primaries = icc.as_ref().map(|p| p.colorimetry);
        crate::icc::set(output, icc);
        match source {
            caelum_config::ColorProfile::Edid => native,
            caelum_config::ColorProfile::Icc => primaries,
            caelum_config::ColorProfile::Srgb => None,
        }
    }

    /// `output`'s description changed: tell clients, redraw everything.
    pub(crate) fn color_output_changed(&mut self, output: &Output) {
        let cm = &mut self.protocols.color_management;
        cm.outputs.retain(|(o, _)| o.is_alive());
        let mut clients = Vec::new();
        for (obj, weak) in &cm.outputs {
            if weak.upgrade().as_ref() == Some(output) {
                obj.image_description_changed();
                if let Some(c) = obj.client() {
                    clients.push(c);
                }
            }
        }
        clients.dedup_by_key(|c| c.id());
        for c in clients {
            for wl in output.client_outputs(&c) {
                if wl.version() >= 2 {
                    wl.done();
                }
            }
        }
        let deep = self.protocols.color.converts_srgb(output);
        self.backend.set_deep(output, deep);
        self.color_redraw_all();
        self.color_after_dispatch();
    }

    /// Every output and capture redraws in full at its next frame: a
    /// conversion changed under content that did not.
    fn color_redraw_all(&mut self) {
        let outputs: Vec<Output> = self.outputs.iter().map(|o| o.output.clone()).collect();
        for output in &outputs {
            self.backend.reset_damage(output);
        }
        for o in &mut self.outputs {
            o.damage_tracker = OutputDamageTracker::from_output(&o.output);
        }
        self.protocols.capture.redraw_all();
        self.queue_redraw_all();
    }

    /// Hook: after each dispatch: pending `get_information` answers are
    /// sent, and surfaces whose preferred description changed (moved to
    /// another output, the output's changed) are told.
    pub fn color_after_dispatch(&mut self) {
        for (info, record) in std::mem::take(&mut self.protocols.color_management.information) {
            if info.is_alive() {
                send_information(&info, &record.desc);
            }
        }
        let mut feedback = std::mem::take(&mut self.protocols.color_management.feedback);
        feedback.retain(|f| f.object.is_alive());
        for f in &mut feedback {
            let Ok(surface) = f.surface.upgrade() else {
                continue;
            };
            let id = self.color_preferred(&surface).id;
            if id != f.sent {
                f.sent = id;
                if f.object.version() >= 2 {
                    let (hi, lo) = hi_lo(id);
                    f.object.preferred_changed2(hi, lo);
                } else {
                    f.object.preferred_changed(id as u32);
                }
            }
        }
        self.protocols.color_management.feedback = feedback;
    }

    /// After a commit of a surface that has (had) a description: a new
    /// description redraws everything, since the buffer may not change.
    fn color_committed(&mut self, surface: &WlSurface) {
        let now = with_states(surface, |s| {
            let c = s.cached_state.get::<SurfaceColor>().current().clone();
            c.record.map(|r| (r.id, c.intent))
        });
        let changed = mark(surface, |m| std::mem::replace(&mut m.committed, now) != now);
        if changed {
            self.color_redraw_all();
        }
    }
}

impl GlobalDispatch<WpColorManagerV1, ()> for State {
    fn bind(
        _: &mut State,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WpColorManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, State>,
    ) {
        let m = data_init.init(resource, ());
        let v = m.version();
        for f in [
            Feature::Parametric,
            Feature::ExtendedTargetVolume,
            Feature::SetMasteringDisplayPrimaries,
            Feature::SetPrimaries,
            Feature::SetLuminances,
            Feature::WindowsScrgb,
        ] {
            m.supported_feature(f);
        }
        if v >= 3 {
            m.supported_feature(Feature::WindowsBt2100);
        }
        for p in [
            Primaries::Srgb,
            Primaries::PalM,
            Primaries::Pal,
            Primaries::Ntsc,
            Primaries::GenericFilm,
            Primaries::Bt2020,
            Primaries::Cie1931Xyz,
            Primaries::DciP3,
            Primaries::DisplayP3,
            Primaries::AdobeRgb,
        ] {
            m.supported_primaries_named(p);
        }
        for tf in [
            TransferFunction::Gamma22,
            TransferFunction::St2084Pq,
            TransferFunction::ExtLinear,
            TransferFunction::Bt1886,
            TransferFunction::Hlg,
        ] {
            m.supported_tf_named(tf);
        }
        if v >= 2 {
            m.supported_tf_named(TransferFunction::CompoundPower24);
        }
        for i in [
            RenderIntent::Perceptual,
            RenderIntent::Relative,
            RenderIntent::Absolute,
            RenderIntent::RelativeBpc,
        ] {
            m.supported_intent(i);
        }
        if v >= 2 {
            m.supported_intent(RenderIntent::AbsoluteNoAdaptation);
        }
        m.done();
    }
}

impl Dispatch<WpColorManagerV1, ()> for State {
    fn request(
        state: &mut State,
        _: &Client,
        manager: &WpColorManagerV1,
        request: wp_color_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use wp_color_manager_v1::Request;
        match request {
            Request::GetOutput { id, output } => {
                let weak = Output::from_resource(&output).map(|o| o.downgrade());
                let obj = data_init.init(id, weak.clone());
                if let Some(weak) = weak {
                    state.protocols.color_management.outputs.push((obj, weak));
                }
            }
            Request::GetSurface { id, surface } => {
                if mark(&surface, |m| std::mem::replace(&mut m.taken, true)) {
                    manager.post_error(
                        wp_color_manager_v1::Error::SurfaceExists,
                        "the surface already has a color management surface",
                    );
                    return;
                }
                data_init.init(id, surface.downgrade());
                if state.protocols.color.track(&surface) {
                    add_post_commit_hook::<State, _>(&surface, |state, _, surface| {
                        state.color_committed(surface)
                    });
                }
            }
            Request::GetSurfaceFeedback { id, surface } => {
                let object = data_init.init(id, surface.downgrade());
                let sent = state.color_preferred(&surface).id;
                state.protocols.color_management.feedback.push(Feedback {
                    object,
                    surface: surface.downgrade(),
                    sent,
                });
            }
            Request::CreateIccCreator { obj } => {
                data_init.init(obj, ());
                manager.post_error(
                    wp_color_manager_v1::Error::UnsupportedFeature,
                    "ICC profiles are not supported",
                );
            }
            Request::CreateParametricCreator { obj } => {
                data_init.init(obj, Mutex::new(Creator::default()));
            }
            Request::CreateWindowsScrgb { image_description } => {
                let bt709 = Colorimetry::bt709();
                let desc = Description {
                    container: bt709,
                    mastering: Named::Bt2020.colorimetry(),
                    sdr: bt709,
                    tf: Tf {
                        kind: TfKind::Linear,
                        min: 0.0,
                        max: 80.0,
                    },
                    reference: 203.0,
                    min_lum: 0.0,
                    max_avg: None,
                    max_hdr: None,
                };
                ready(data_init, image_description, Record::new(desc));
            }
            Request::CreateWindowsBt2100 { image_description } => {
                let bt2020 = Named::Bt2020.colorimetry();
                let desc = Description {
                    container: bt2020,
                    mastering: bt2020,
                    sdr: Colorimetry::bt709(),
                    tf: Tf {
                        kind: TfKind::Pq,
                        min: 0.005,
                        max: 10_000.0,
                    },
                    reference: 203.0,
                    min_lum: 0.0,
                    max_avg: None,
                    max_hdr: None,
                };
                ready(data_init, image_description, Record::new(desc));
            }
            Request::GetImageDescription {
                image_description, ..
            } => {
                // References come from other protocols, which Caelum lacks.
                failed(
                    data_init,
                    image_description,
                    wp_image_description_v1::Cause::Unsupported,
                    "no image description references are supported",
                );
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagementOutputV1, Option<WeakOutput>> for State {
    fn request(
        state: &mut State,
        _: &Client,
        _: &WpColorManagementOutputV1,
        request: wp_color_management_output_v1::Request,
        weak: &Option<WeakOutput>,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        let wp_color_management_output_v1::Request::GetImageDescription { image_description } =
            request
        else {
            return;
        };
        let color = &state.protocols.color;
        let output = weak.as_ref().and_then(WeakOutput::upgrade);
        match output.and_then(|o| color.output(&o).map(|o| o.record.clone())) {
            Some(record) => ready(data_init, image_description, record),
            None => failed(
                data_init,
                image_description,
                wp_image_description_v1::Cause::NoOutput,
                "wl_output has been removed",
            ),
        }
    }

    fn destroyed(
        state: &mut State,
        _: smithay::reexports::wayland_server::backend::ClientId,
        obj: &WpColorManagementOutputV1,
        _: &Option<WeakOutput>,
    ) {
        state
            .protocols
            .color_management
            .outputs
            .retain(|(o, _)| o != obj);
    }
}

fn intent(i: WEnum<RenderIntent>) -> Option<Intent> {
    match i {
        WEnum::Value(RenderIntent::Perceptual) => Some(Intent::Perceptual),
        WEnum::Value(RenderIntent::Relative | RenderIntent::Absolute) => Some(Intent::Relative),
        WEnum::Value(RenderIntent::RelativeBpc) => Some(Intent::RelativeBpc),
        WEnum::Value(RenderIntent::AbsoluteNoAdaptation) => Some(Intent::AbsoluteNoAdaptation),
        _ => None,
    }
}

/// Sets `surface`'s pending description (applied at its next commit).
fn set_pending(surface: &WlSurface, color: SurfaceColor) {
    with_states(surface, |s| {
        *s.cached_state.get::<SurfaceColor>().pending() = color;
    });
}

impl Dispatch<WpColorManagementSurfaceV1, Weak<WlSurface>> for State {
    fn request(
        _: &mut State,
        _: &Client,
        obj: &WpColorManagementSurfaceV1,
        request: wp_color_management_surface_v1::Request,
        surface: &Weak<WlSurface>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        use wp_color_management_surface_v1::{Error, Request};
        let Ok(surface) = surface.upgrade() else {
            if !matches!(request, Request::Destroy) {
                obj.post_error(Error::Inert, "the surface was destroyed");
            }
            return;
        };
        match request {
            Request::SetImageDescription {
                image_description,
                render_intent,
            } => {
                let Some(intent) = intent(render_intent) else {
                    obj.post_error(Error::RenderIntent, "unsupported rendering intent");
                    return;
                };
                let record = image_description
                    .data::<Option<Arc<Record>>>()
                    .and_then(|r| r.clone());
                let Some(record) = record else {
                    obj.post_error(
                        Error::ImageDescription,
                        "the image description is not ready",
                    );
                    return;
                };
                set_pending(
                    &surface,
                    SurfaceColor {
                        record: Some(record),
                        intent,
                    },
                );
            }
            Request::UnsetImageDescription => set_pending(&surface, SurfaceColor::default()),
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        _: &mut State,
        _: smithay::reexports::wayland_server::backend::ClientId,
        _: &WpColorManagementSurfaceV1,
        surface: &Weak<WlSurface>,
    ) {
        // Destroying it does what unset_image_description does.
        if let Ok(surface) = surface.upgrade() {
            set_pending(&surface, SurfaceColor::default());
            mark(&surface, |m| m.taken = false);
        }
    }
}

impl Dispatch<WpColorManagementSurfaceFeedbackV1, Weak<WlSurface>> for State {
    fn request(
        state: &mut State,
        _: &Client,
        obj: &WpColorManagementSurfaceFeedbackV1,
        request: wp_color_management_surface_feedback_v1::Request,
        surface: &Weak<WlSurface>,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use wp_color_management_surface_feedback_v1::{Error, Request};
        let id = match request {
            Request::GetPreferred { image_description }
            | Request::GetPreferredParametric { image_description } => image_description,
            _ => return,
        };
        let Ok(surface) = surface.upgrade() else {
            obj.post_error(Error::Inert, "the surface was destroyed");
            return;
        };
        let record = state.color_preferred(&surface);
        ready(data_init, id, record);
    }
}

impl Dispatch<WpImageDescriptionCreatorIccV1, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &WpImageDescriptionCreatorIccV1,
        _: wp_image_description_creator_icc_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
        // Never reached: creating one is a protocol error.
    }
}

/// What a parametric creator has been given so far.
#[derive(Debug, Default)]
pub struct Creator {
    tf: Option<TfKind>,
    primaries: Option<Colorimetry>,
    /// (min, max, reference) in cd/m².
    luminances: Option<(f64, f64, f64)>,
    mastering: Option<Colorimetry>,
    mastering_min: Option<f64>,
    mastering_max: Option<f64>,
    max_cll: Option<f64>,
    max_fall: Option<f64>,
}

/// Primaries in the protocol's units (10⁻⁶), if they make a usable
/// gamut (KWin's `Colorimetry::isValid`; CIE XYZ itself is special).
fn primaries(v: [i32; 8]) -> Option<Colorimetry> {
    if v == [1_000_000, 0, 0, 1_000_000, 0, 0, 333_333, 333_333] {
        return Some(Named::CieXyz.colorimetry());
    }
    let p = |i: usize| Xy::new(f64::from(v[i]) / 1e6, f64::from(v[i + 1]) / 1e6);
    let (r, g, b, w) = (p(0), p(2), p(4), p(6));
    if [r, g, b, w].iter().any(|p| p.y <= 0.0) {
        return None;
    }
    let c = Colorimetry::new(r, g, b, w);
    c.is_valid().then_some(c)
}

impl Creator {
    fn build(&self) -> Result<Option<Description>, &'static str> {
        let (Some(kind), Some(primaries)) = (self.tf, self.primaries) else {
            return Err("the transfer function or the primaries are missing");
        };
        let mut tf = Tf::named(kind);
        let mut reference = Tf::default_reference(kind);
        if let Some((min, max, r)) = self.luminances {
            tf.min = min;
            // PQ is defined over 10000 cd/m² above its minimum.
            tf.max = if kind == TfKind::Pq {
                min + 10_000.0
            } else {
                max
            };
            reference = r;
        }
        let mut max_avg = self.max_fall.or(self.mastering_max);
        let mut max_hdr = self.max_cll.or(self.mastering_max);
        let mut min_lum = self.mastering_min;
        // Nonsensical metadata (10 million cd/m² has been seen): assume
        // values that suit most HDR games and videos, as KWin does.
        let sane = [self.max_fall, self.max_cll, self.mastering_max]
            .iter()
            .all(|v| v.is_none_or(|v| v <= 10_000.0));
        if !sane {
            max_avg = Some(600.0);
            max_hdr = Some(1000.0);
            min_lum = Some(tf.min);
        }
        if !primaries.is_valid() {
            return Ok(None);
        }
        Ok(Some(Description {
            container: primaries,
            mastering: self.mastering.unwrap_or(primaries),
            sdr: Colorimetry::bt709(),
            tf,
            reference,
            min_lum: min_lum.unwrap_or(tf.min),
            max_avg,
            max_hdr: Some(max_hdr.unwrap_or(tf.max)),
        }))
    }
}

impl Dispatch<WpImageDescriptionCreatorParamsV1, Mutex<Creator>> for State {
    fn request(
        _: &mut State,
        _: &Client,
        obj: &WpImageDescriptionCreatorParamsV1,
        request: wp_image_description_creator_params_v1::Request,
        creator: &Mutex<Creator>,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        use wp_image_description_creator_params_v1::{Error, Request};
        let mut c = creator.lock().unwrap();
        match request {
            Request::Create { image_description } => match c.build() {
                Err(msg) => obj.post_error(Error::IncompleteSet, msg),
                Ok(Some(desc)) => ready(data_init, image_description, Record::new(desc)),
                Ok(None) => failed(
                    data_init,
                    image_description,
                    wp_image_description_v1::Cause::Unsupported,
                    "the primaries do not make a usable gamut",
                ),
            },
            Request::SetTfNamed { tf } => {
                if c.tf.is_some() {
                    obj.post_error(Error::AlreadySet, "the transfer function is already set");
                    return;
                }
                c.tf = Some(match tf {
                    WEnum::Value(TransferFunction::Gamma22) => TfKind::Gamma22,
                    WEnum::Value(TransferFunction::St2084Pq) => TfKind::Pq,
                    WEnum::Value(TransferFunction::ExtLinear) => TfKind::Linear,
                    WEnum::Value(TransferFunction::Bt1886) => TfKind::Bt1886,
                    WEnum::Value(TransferFunction::CompoundPower24) => TfKind::Srgb,
                    WEnum::Value(TransferFunction::Hlg) => TfKind::Hlg,
                    _ => {
                        obj.post_error(Error::InvalidTf, "unsupported named transfer function");
                        return;
                    }
                });
            }
            Request::SetTfPower { .. } => {
                obj.post_error(
                    Error::InvalidTf,
                    "power transfer functions are not supported",
                );
            }
            Request::SetPrimariesNamed { primaries } => {
                if c.primaries.is_some() {
                    obj.post_error(Error::AlreadySet, "the primaries are already set");
                    return;
                }
                let named = match primaries {
                    WEnum::Value(Primaries::Srgb) => Named::Srgb,
                    WEnum::Value(Primaries::PalM) => Named::PalM,
                    WEnum::Value(Primaries::Pal) => Named::Pal,
                    WEnum::Value(Primaries::Ntsc) => Named::Ntsc,
                    WEnum::Value(Primaries::GenericFilm) => Named::GenericFilm,
                    WEnum::Value(Primaries::Bt2020) => Named::Bt2020,
                    WEnum::Value(Primaries::Cie1931Xyz) => Named::CieXyz,
                    WEnum::Value(Primaries::DciP3) => Named::DciP3,
                    WEnum::Value(Primaries::DisplayP3) => Named::DisplayP3,
                    WEnum::Value(Primaries::AdobeRgb) => Named::AdobeRgb,
                    _ => {
                        obj.post_error(Error::InvalidPrimariesNamed, "unsupported named primaries");
                        return;
                    }
                };
                c.primaries = Some(named.colorimetry());
            }
            Request::SetPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => {
                if c.primaries.is_some() {
                    obj.post_error(Error::AlreadySet, "the primaries are already set");
                    return;
                }
                // Unusable primaries fail at `create` (KWin's behaviour).
                c.primaries = Some(
                    primaries([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y])
                        .unwrap_or_else(Colorimetry::degenerate),
                );
            }
            Request::SetLuminances {
                min_lum,
                max_lum,
                reference_lum,
            } => {
                let min = f64::from(min_lum) / 10_000.0;
                if f64::from(max_lum) < min || f64::from(reference_lum) < min {
                    obj.post_error(Error::InvalidLuminance, "a luminance is below the minimum");
                    return;
                }
                c.luminances = Some((min, f64::from(max_lum), f64::from(reference_lum)));
            }
            Request::SetMasteringDisplayPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => {
                if c.mastering.is_some() {
                    obj.post_error(Error::AlreadySet, "the mastering primaries are already set");
                    return;
                }
                // Invalid ones (often all zero) are ignored, as in KWin:
                // failing the description breaks some clients.
                c.mastering = primaries([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y]);
            }
            Request::SetMasteringLuminance { min_lum, max_lum } => {
                if c.mastering_min.is_some() {
                    obj.post_error(Error::AlreadySet, "the mastering luminance is already set");
                    return;
                }
                let min = f64::from(min_lum) / 10_000.0;
                if min >= f64::from(max_lum) {
                    obj.post_error(Error::InvalidLuminance, "min_lum is not below max_lum");
                    return;
                }
                c.mastering_min = Some(min);
                c.mastering_max = (max_lum > 0).then_some(f64::from(max_lum));
            }
            Request::SetMaxCll { max_cll } => {
                if c.max_cll.is_some() {
                    obj.post_error(Error::AlreadySet, "max_cll is already set");
                    return;
                }
                c.max_cll = (max_cll > 0).then_some(f64::from(max_cll));
            }
            Request::SetMaxFall { max_fall } => {
                if c.max_fall.is_some() {
                    obj.post_error(Error::AlreadySet, "max_fall is already set");
                    return;
                }
                c.max_fall = (max_fall > 0).then_some(f64::from(max_fall));
            }
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionV1, Option<Arc<Record>>> for State {
    fn request(
        state: &mut State,
        _: &Client,
        obj: &WpImageDescriptionV1,
        request: wp_image_description_v1::Request,
        record: &Option<Arc<Record>>,
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        let wp_image_description_v1::Request::GetInformation { information } = request else {
            return;
        };
        let Some(record) = record else {
            obj.post_error(
                wp_image_description_v1::Error::NoInformation,
                "a failed image description has no information",
            );
            return;
        };
        let info = data_init.init(information, ());
        state
            .protocols
            .color_management
            .information
            .push((info, record.clone()));
    }
}

impl Dispatch<WpImageDescriptionInfoV1, ()> for State {
    fn request(
        _: &mut State,
        _: &Client,
        _: &WpImageDescriptionInfoV1,
        _: wp_image_description_info_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, State>,
    ) {
    }
}

/// KWin's `get_information`: the events every description has, in its
/// order, then `done` (which destroys `info`).
fn send_information(info: &WpImageDescriptionInfoV1, d: &Description) {
    let unit = |v: f64| (v * 1e6).round().clamp(0.0, 1e6) as i32;
    let xy = |c: &Colorimetry| [c.red, c.green, c.blue, c.white].map(|p| (unit(p.x), unit(p.y)));
    let [r, g, b, w] = xy(&d.container);
    info.primaries(r.0, r.1, g.0, g.1, b.0, b.1, w.0, w.1);
    if let Some(n) = Named::of(&d.container) {
        info.primaries_named(protocol_primaries(n));
    }
    let [r, g, b, w] = xy(&d.mastering);
    info.target_primaries(r.0, r.1, g.0, g.1, b.0, b.1, w.0, w.1);
    if let Some(v) = d.max_avg {
        info.target_max_fall(v.round() as u32);
    }
    if let Some(v) = d.max_hdr {
        info.target_max_cll(v.round() as u32);
    }
    info.luminances(
        (d.tf.min * 10_000.0).round() as u32,
        d.tf.max.round() as u32,
        d.reference.round() as u32,
    );
    info.target_luminance(
        (d.min_lum * 10_000.0).round() as u32,
        d.max_hdr.unwrap_or(800.0).round() as u32,
    );
    info.tf_named(match d.tf.kind {
        TfKind::Srgb => TransferFunction::CompoundPower24,
        TfKind::Linear => TransferFunction::ExtLinear,
        TfKind::Pq => TransferFunction::St2084Pq,
        TfKind::Gamma22 => TransferFunction::Gamma22,
        TfKind::Bt1886 => TransferFunction::Bt1886,
        TfKind::Hlg => TransferFunction::Hlg,
    });
    info.done();
}

fn protocol_primaries(n: Named) -> Primaries {
    match n {
        Named::Srgb => Primaries::Srgb,
        Named::PalM => Primaries::PalM,
        Named::Pal => Primaries::Pal,
        Named::Ntsc => Primaries::Ntsc,
        Named::GenericFilm => Primaries::GenericFilm,
        Named::Bt2020 => Primaries::Bt2020,
        Named::CieXyz => Primaries::Cie1931Xyz,
        Named::DciP3 => Primaries::DciP3,
        Named::DisplayP3 => Primaries::DisplayP3,
        Named::AdobeRgb => Primaries::AdobeRgb,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creator_follows_kwin() {
        let mut c = Creator::default();
        assert!(c.build().is_err(), "incomplete_set");
        c.tf = Some(TfKind::Pq);
        c.primaries = Some(Named::Bt2020.colorimetry());
        c.luminances = Some((0.005, 1000.0, 203.0));
        c.max_cll = Some(20_000_000.0);
        let d = c.build().unwrap().unwrap();
        // PQ spans 10000 cd/m² above its minimum, whatever was given.
        assert_eq!(d.tf.max, 10_000.005);
        // Nonsensical metadata falls back to 600 / 1000.
        assert_eq!((d.max_avg, d.max_hdr), (Some(600.0), Some(1000.0)));
        // A degenerate gamut fails instead of being used.
        c.primaries = Some(Colorimetry::degenerate());
        assert!(c.build().unwrap().is_none());
    }

    #[test]
    fn custom_primaries() {
        let p3 = [
            680_000, 320_000, 265_000, 690_000, 150_000, 60_000, 312_700, 329_000,
        ];
        let c = primaries(p3).unwrap();
        assert_eq!(Named::of(&c), Some(Named::DisplayP3));
        let xyz = [1_000_000, 0, 0, 1_000_000, 0, 0, 333_333, 333_333];
        assert_eq!(Named::of(&primaries(xyz).unwrap()), Some(Named::CieXyz));
        assert!(primaries([0; 8]).is_none());
    }
}

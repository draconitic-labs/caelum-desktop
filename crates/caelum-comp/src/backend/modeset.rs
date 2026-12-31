//! The state every modeset of an output sets beside Smithay's own: the
//! connector's, CRTC's and planes' colour and link properties.
//!
//! These properties are sticky. Smithay writes only the mode, the planes'
//! geometry and buffers, and VRR; Caelum's gamma code owns `GAMMA_LUT`.
//! Anything else keeps the value the last DRM master left: a greeter, a
//! crashed KWin with HDR on, gamescope's NVIDIA HDR properties, or
//! `xrandr --set`. The desktop then comes up washed out or tinted.
//!
//! KWin sets a fixed state at each modeset (`DrmPipeline::prepareAtomicModeset`):
//! link-status Good, Colorspace Default, no HDR metadata, its RGB range,
//! bit depth, overscan and scaling, and the CTM and degamma LUT bypassed (`DrmCrtc`'s
//! `legacyPreBlendPipeline`, "a matrix or LUT programmed before we took
//! over would linger"). On NVIDIA it also sets the planes' `COLOR_RANGE`
//! to full. Caelum sets the same, plus what KWin leaves to chance: the CTM
//! on NVIDIA, and NVIDIA's own colour pipeline (`NV_INPUT_COLORSPACE`, the
//! per-plane HDR and tone-mapping properties, the CRTC's regamma, dithering)
//! at the defaults the driver attaches (`nvidia-drm-crtc.c`
//! `nv_drm_*_install_properties`).
//!
//! Only the properties whose value differs go into the commit, so on a
//! clean display the modeset is exactly Smithay's. Vendored Smithay adds
//! them to its modeset commit and drops them if the test commit refuses
//! them (`vendor/smithay-modeset-properties.patch`), so the worst case is
//! the old behaviour. A connector whose `link-status` went Bad, or state
//! changed while another session had the display, gets a forced modeset.

use smithay::reexports::drm::control::{
    Device as ControlDevice, RawResourceHandle, ResourceHandle, connector, crtc, plane, property,
};

/// S31.32 fixed-point 1.0: NVIDIA's default regamma divisor and degamma
/// multiplier.
const S31_32_ONE: u64 = 1 << 32;

/// What kind of object a property belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Object {
    Connector,
    Crtc,
    Plane,
}

/// What the output is, where the wanted state depends on it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Context {
    /// The proprietary or open NVIDIA driver (KWin's `isNvidia`).
    pub nvidia: bool,
    /// A built-in panel (eDP, LVDS, DSI).
    pub internal: bool,
    /// The mode is the panel's preferred one.
    pub native_mode: bool,
    /// A DisplayPort MST connector (it has a `PATH`): >8 bpc is often
    /// broken with docks (KWin's `decideAutomaticBpcLimit`).
    pub mst: bool,
}

/// A wanted value, before it is matched against the property's type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    /// The enum entry of this name.
    Enum(&'static str),
    /// This raw value (a blob id, a boolean, a number in range).
    Raw(u64),
    /// This number, clamped into the property's range.
    Clamped(u64),
}

/// The value Caelum wants for property `name` of an `object`, or `None` to
/// leave it alone.
fn want(object: Object, name: &str, cx: &Context) -> Option<Want> {
    use Want::*;
    Some(match (object, name) {
        (Object::Connector, "link-status") => Enum("Good"),
        (Object::Connector, "Colorspace") => Enum("Default"),
        // KWin sends no metadata for SDR ("the non-HDR experience stays the same").
        (Object::Connector, "HDR_OUTPUT_METADATA") => Raw(0),
        // Caelum sends full range and makes a limited range in the gamma LUT
        // (`OutputConfig::rgb_range`); the driver must not compress again.
        (Object::Connector, "Broadcast RGB") => Enum("Full"),
        // Caelum's deepest swapchain has 10 bits a channel (`DEEP_FORMATS`).
        (Object::Connector, "max bpc") => Clamped(if cx.mst { 8 } else { 10 }),
        (Object::Connector, "scaling mode") if cx.internal && !cx.native_mode => {
            Enum("Full aspect")
        }
        (Object::Connector, "scaling mode") => Enum("None"),
        (Object::Connector, "content type") => Enum("No Data"),
        // Caelum scales for overscan itself (`overscan.rs`).
        (Object::Connector, "overscan") => Clamped(0),
        (Object::Connector, "underscan") => Enum("off"),
        (Object::Connector, "underscan hborder" | "underscan vborder") => Clamped(0),
        (Object::Connector, "dithering mode" | "dithering depth") => Enum("auto"),
        (Object::Connector, "NV_CONNECTOR_COLOR_FORMAT" | "NV_CONNECTOR_OUTPUT_BPC") => {
            Enum("auto")
        }
        (Object::Crtc, "CTM" | "DEGAMMA_LUT" | "NV_CRTC_REGAMMA_LUT") => Raw(0),
        (Object::Crtc, "SHARPNESS_STRENGTH") => Clamped(0),
        (Object::Crtc, "NV_CRTC_REGAMMA_TF") => Enum("Default"),
        (Object::Crtc, "NV_CRTC_REGAMMA_DIVISOR") => Raw(S31_32_ONE),
        (Object::Crtc, "NV_CRTC_COLOR_PASSTHROUGH") => Raw(0),
        // The kernel's colour-op pipeline: bypass.
        (Object::Plane, "COLOR_PIPELINE") => Raw(0),
        (Object::Plane, "pixel blend mode") => Enum("Pre-multiplied"),
        // KWin's workaround: NVIDIA may default to limited range even for RGB
        // (open-gpu-kernel-modules discussion 1105).
        (Object::Plane, "COLOR_RANGE") if cx.nvidia => Enum("YCbCr full range"),
        (Object::Plane, "NV_INPUT_COLORSPACE") => Enum("None"),
        (
            Object::Plane,
            "NV_HDR_STATIC_METADATA"
            | "NV_PLANE_LMS_CTM"
            | "NV_PLANE_LMS_TO_ITP_CTM"
            | "NV_PLANE_ITP_TO_LMS_CTM"
            | "NV_PLANE_BLEND_CTM"
            | "NV_PLANE_TMO_LUT"
            | "NV_PLANE_DEGAMMA_LUT",
        ) => Raw(0),
        (Object::Plane, "NV_PLANE_TMO_SAT_CORR_ENABLE" | "NV_PLANE_COLOR_PASSTHROUGH") => Raw(0),
        (Object::Plane, "NV_PLANE_DEGAMMA_TF") => Enum("Default"),
        (Object::Plane, "NV_PLANE_DEGAMMA_MULTIPLIER") => Raw(S31_32_ONE),
        _ => return None,
    })
}

/// A property as the kernel describes it: enough to resolve a [`Want`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Enum entries: raw value and name.
    Enum(Vec<(u64, String)>),
    /// An unsigned range.
    Range(u64, u64),
    /// A signed range.
    SignedRange(i64, i64),
    Boolean,
    Blob,
    /// Anything else (objects, bitmasks): left alone.
    Other,
}

impl Kind {
    fn of(t: &property::ValueType) -> Kind {
        match t {
            property::ValueType::Enum(e) => {
                let (values, entries) = e.values();
                Kind::Enum(
                    values
                        .iter()
                        .zip(entries)
                        .map(|(v, e)| (*v, e.name().to_string_lossy().into_owned()))
                        .collect(),
                )
            }
            property::ValueType::UnsignedRange(lo, hi) => Kind::Range(*lo, *hi),
            property::ValueType::SignedRange(lo, hi) => Kind::SignedRange(*lo, *hi),
            property::ValueType::Boolean => Kind::Boolean,
            property::ValueType::Blob => Kind::Blob,
            _ => Kind::Other,
        }
    }
}

/// The raw value for `want` in a property of kind `kind`, if it has one.
fn resolve(want: Want, kind: &Kind) -> Option<u64> {
    match (want, kind) {
        (Want::Enum(name), Kind::Enum(entries)) => {
            entries.iter().find(|(_, n)| n == name).map(|(v, _)| *v)
        }
        (Want::Raw(v), Kind::Enum(entries)) => entries.iter().any(|(e, _)| *e == v).then_some(v),
        (Want::Raw(v), Kind::Range(lo, hi)) => (*lo..=*hi).contains(&v).then_some(v),
        (Want::Clamped(v), Kind::Range(lo, hi)) => Some(v.max(*lo).min(*hi)),
        (Want::Raw(v), Kind::SignedRange(lo, hi)) => i64::try_from(v)
            .ok()
            .filter(|v| (*lo..=*hi).contains(v))
            .map(|v| v as u64),
        (Want::Clamped(v), Kind::SignedRange(lo, hi)) => {
            i64::try_from(v).ok().map(|v| v.max(*lo).min(*hi) as u64)
        }
        (Want::Raw(v), Kind::Boolean) if v <= 1 => Some(v),
        (Want::Raw(v), Kind::Blob) => Some(v),
        _ => None,
    }
}

/// One property as read from the kernel.
#[derive(Clone, Debug)]
pub struct Prop {
    pub object: Object,
    pub handle: RawResourceHandle,
    pub prop: property::Handle,
    pub name: String,
    pub kind: Kind,
    pub mutable: bool,
    pub value: u64,
}

/// A property whose value differs from what Caelum wants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setting {
    pub object: RawResourceHandle,
    pub prop: property::Handle,
    pub name: String,
    pub from: u64,
    pub to: u64,
}

/// The settings that bring `props` to the wanted state: only mutable
/// properties Caelum has a value for, and only where the value differs.
pub fn drift(props: &[Prop], cx: &Context) -> Vec<Setting> {
    props
        .iter()
        .filter(|p| p.mutable)
        .filter_map(|p| {
            let to = resolve(want(p.object, &p.name, cx)?, &p.kind)?;
            (to != p.value).then(|| Setting {
                object: p.handle,
                prop: p.prop,
                name: p.name.clone(),
                from: p.value,
                to,
            })
        })
        .collect()
}

/// Reads every property of one object.
fn read<H: ResourceHandle>(
    dev: &impl ControlDevice,
    object: Object,
    handle: H,
    out: &mut Vec<Prop>,
) {
    let Ok(props) = dev.get_properties(handle) else {
        return;
    };
    let (ids, values) = props.as_props_and_values();
    for (&prop, &value) in ids.iter().zip(values) {
        let Ok(info) = dev.get_property(prop) else {
            continue;
        };
        out.push(Prop {
            object,
            handle: handle.into(),
            prop,
            name: info.name().to_string_lossy().into_owned(),
            kind: Kind::of(&info.value_type()),
            mutable: info.mutable(),
            value,
        });
    }
}

/// The properties of an output's connector, CRTC, and those of `planes`
/// that are free or already on this CRTC (a plane on another CRTC would
/// pull that CRTC into the commit).
pub fn read_output(
    dev: &impl ControlDevice,
    conn: connector::Handle,
    crtc: crtc::Handle,
    planes: &[plane::Handle],
) -> Vec<Prop> {
    let mut out = Vec::new();
    read(dev, Object::Connector, conn, &mut out);
    read(dev, Object::Crtc, crtc, &mut out);
    for &p in planes {
        let free = dev
            .get_plane(p)
            .is_ok_and(|i| i.crtc().is_none_or(|c| c == crtc));
        if free {
            read(dev, Object::Plane, p, &mut out);
        }
    }
    out
}

/// Whether the connector is on an MST branch (its `PATH` blob is set).
pub fn is_mst(props: &[Prop]) -> bool {
    props
        .iter()
        .any(|p| p.object == Object::Connector && p.name == "PATH" && p.value != 0)
}

/// Whether the connector reports its link as Bad.
pub fn link_bad(settings: &[Setting]) -> bool {
    settings.iter().any(|s| s.name == "link-status")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(n: u32) -> RawResourceHandle {
        RawResourceHandle::new(n).unwrap()
    }

    fn e(names: &[&str]) -> Kind {
        Kind::Enum(
            names
                .iter()
                .enumerate()
                .map(|(i, n)| (i as u64, (*n).to_owned()))
                .collect(),
        )
    }

    fn p(object: Object, id: u32, name: &str, kind: Kind, value: u64) -> Prop {
        Prop {
            object,
            handle: h(match object {
                Object::Connector => 1146,
                Object::Crtc => 200,
                Object::Plane => 64,
            }),
            prop: property::Handle::from(h(id)),
            name: name.into(),
            kind,
            mutable: true,
            value,
        }
    }

    /// DP-3 on the RTX 5060 Ti as the kernel tells it, with the
    /// colour properties at `values`, in order.
    fn dp3(values: [u64; 14]) -> Vec<Prop> {
        use Object::*;
        let tf = || e(&["Linear", "PQ (Perceptual Quantizer)", "Default"]);
        vec![
            p(Connector, 1, "link-status", e(&["Good", "Bad"]), values[0]),
            p(
                Connector,
                2,
                "Colorspace",
                Kind::Enum(vec![
                    (0, "Default".into()),
                    (9, "BT2020_RGB".into()),
                    (10, "BT2020_YCC".into()),
                ]),
                values[1],
            ),
            p(Connector, 3, "HDR_OUTPUT_METADATA", Kind::Blob, values[2]),
            p(
                Connector,
                4,
                "dithering mode",
                e(&["auto", "off", "static 2x2", "dynamic 2x2", "temporal", "on"]),
                values[3],
            ),
            p(
                Connector,
                5,
                "Content Protection",
                e(&["Undesired", "Desired", "Enabled"]),
                0,
            ),
            p(Crtc, 10, "CTM", Kind::Blob, values[4]),
            p(Crtc, 11, "DEGAMMA_LUT", Kind::Blob, values[5]),
            p(Crtc, 12, "GAMMA_LUT", Kind::Blob, 77),
            p(Crtc, 13, "NV_CRTC_REGAMMA_TF", tf(), values[6]),
            p(
                Crtc,
                14,
                "NV_CRTC_REGAMMA_DIVISOR",
                Kind::Range(S31_32_ONE, i64::MAX as u64),
                values[7],
            ),
            p(
                Plane,
                20,
                "COLOR_RANGE",
                e(&["YCbCr limited range", "YCbCr full range"]),
                values[8],
            ),
            p(
                Plane,
                21,
                "NV_INPUT_COLORSPACE",
                e(&["None", "scRGB Linear FP16", "BT.2100 PQ"]),
                values[9],
            ),
            p(Plane, 22, "NV_HDR_STATIC_METADATA", Kind::Blob, values[10]),
            p(Plane, 23, "NV_PLANE_DEGAMMA_TF", tf(), values[11]),
            p(
                Plane,
                24,
                "NV_PLANE_DEGAMMA_MULTIPLIER",
                Kind::Range(0, i64::MAX as u64),
                values[12],
            ),
            p(Plane, 25, "NV_PLANE_TMO_LUT", Kind::Blob, values[13]),
        ]
    }

    const NVIDIA: Context = Context {
        nvidia: true,
        internal: false,
        native_mode: true,
        mst: false,
    };

    /// The state found on DP-3 today is already the wanted one: the modeset
    /// commit stays exactly Smithay's. GAMMA_LUT is the gamma code's.
    #[test]
    fn clean_dp3_needs_nothing() {
        let clean = dp3([0, 0, 0, 0, 0, 0, 2, S31_32_ONE, 1, 0, 0, 2, S31_32_ONE, 0]);
        assert_eq!(drift(&clean, &NVIDIA), []);
    }

    /// What an HDR session (KWin's BT.2020 + PQ, gamescope's NVIDIA plane
    /// properties) would leave: every value comes back to the default.
    #[test]
    fn hdr_leftovers_are_reset() {
        let dirty = dp3([
            1,
            9,
            501,
            1,
            502,
            503,
            1,
            2 * S31_32_ONE,
            0,
            2,
            504,
            1,
            3 * S31_32_ONE,
            505,
        ]);
        let got: Vec<(String, u64, u64)> = drift(&dirty, &NVIDIA)
            .into_iter()
            .map(|s| (s.name, s.from, s.to))
            .collect();
        let want: Vec<(String, u64, u64)> = [
            ("link-status", 1, 0),
            ("Colorspace", 9, 0),
            ("HDR_OUTPUT_METADATA", 501, 0),
            ("dithering mode", 1, 0),
            ("CTM", 502, 0),
            ("DEGAMMA_LUT", 503, 0),
            ("NV_CRTC_REGAMMA_TF", 1, 2),
            ("NV_CRTC_REGAMMA_DIVISOR", 2 * S31_32_ONE, S31_32_ONE),
            ("COLOR_RANGE", 0, 1),
            ("NV_INPUT_COLORSPACE", 2, 0),
            ("NV_HDR_STATIC_METADATA", 504, 0),
            ("NV_PLANE_DEGAMMA_TF", 1, 2),
            ("NV_PLANE_DEGAMMA_MULTIPLIER", 3 * S31_32_ONE, S31_32_ONE),
            ("NV_PLANE_TMO_LUT", 505, 0),
        ]
        .into_iter()
        .map(|(n, a, b)| (n.to_owned(), a, b))
        .collect();
        assert_eq!(got, want);
        assert!(link_bad(&drift(&dirty, &NVIDIA)));
        // Off NVIDIA, COLOR_RANGE only matters for YCbCr buffers: left alone.
        let other = Context {
            nvidia: false,
            ..NVIDIA
        };
        assert!(
            !drift(&dirty, &other)
                .iter()
                .any(|s| s.name == "COLOR_RANGE")
        );
    }

    /// Immutable properties, unknown names, values the property cannot
    /// take, and object properties are never written.
    #[test]
    fn only_settable_values() {
        use Object::*;
        let mut ro = p(Crtc, 30, "CTM", Kind::Blob, 9);
        ro.mutable = false;
        let props = vec![
            ro,
            p(Connector, 31, "CRTC_ID", Kind::Other, 200),
            p(Connector, 32, "Colorspace", e(&["BT2020_RGB"]), 0),
            p(Crtc, 33, "NV_CRTC_REGAMMA_DIVISOR", Kind::Range(0, 10), 5),
            p(Plane, 34, "FB_ID", Kind::Other, 1164),
        ];
        assert_eq!(drift(&props, &NVIDIA), []);
    }

    /// KWin's automatic bit depth, RGB range and scaling.
    #[test]
    fn depth_range_and_scaling_follow_kwin() {
        use Object::*;
        let bpc = |cx: &Context| {
            drift(&[p(Connector, 40, "max bpc", Kind::Range(6, 12), 6)], cx)
                .first()
                .map(|s| s.to)
        };
        assert_eq!(bpc(&NVIDIA), Some(10));
        assert_eq!(
            bpc(&Context {
                mst: true,
                ..NVIDIA
            }),
            Some(8)
        );
        let narrow = drift(
            &[p(Connector, 44, "max bpc", Kind::Range(6, 8), 6)],
            &NVIDIA,
        );
        assert_eq!(
            narrow.first().map(|s| s.to),
            Some(8),
            "clamped to the range"
        );
        let range = drift(
            &[p(
                Connector,
                41,
                "Broadcast RGB",
                e(&["Automatic", "Full", "Limited 16:235"]),
                2,
            )],
            &NVIDIA,
        );
        assert_eq!(range.first().map(|s| s.to), Some(1));
        let scaling = |cx: &Context| {
            drift(
                &[p(
                    Connector,
                    42,
                    "scaling mode",
                    e(&["None", "Full", "Center", "Full aspect"]),
                    1,
                )],
                cx,
            )
            .first()
            .map(|s| s.to)
        };
        assert_eq!(scaling(&NVIDIA), Some(0));
        assert_eq!(
            scaling(&Context {
                internal: true,
                native_mode: false,
                ..NVIDIA
            }),
            Some(3)
        );
        let path = p(Connector, 43, "PATH", Kind::Blob, 12);
        assert!(is_mst(&[path]));
        let overscan = drift(
            &[
                p(Connector, 45, "overscan", Kind::Range(0, 100), 5),
                p(Connector, 46, "underscan", e(&["off", "on", "auto"]), 1),
                p(Connector, 47, "underscan vborder", Kind::Range(0, 128), 20),
            ],
            &NVIDIA,
        );
        let to: Vec<u64> = overscan.iter().map(|s| s.to).collect();
        assert_eq!(to, [0, 0, 0], "no hardware overscan or underscan");
    }
}

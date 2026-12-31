//! Formats and buffer parameters, as the SPA pods PipeWire negotiates with.
//!
//! The producer offers only formats the compositor renders natively, so no
//! frame is ever converted. DMA-BUF formats come
//! first with the renderer's modifiers marked `MANDATORY | DONT_FIXATE`, then
//! the same formats without modifiers for shared memory, as PipeWire's
//! `dma-buf.dox` describes.

use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use pipewire::spa::sys as s;
use pipewire::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};

/// DRM fourcc of a format (`'X' | 'R' << 8 | '2' << 16 | '4' << 24`).
pub const fn fourcc(code: &[u8; 4]) -> u32 {
    code[0] as u32 | (code[1] as u32) << 8 | (code[2] as u32) << 16 | (code[3] as u32) << 24
}

pub const XRGB8888: u32 = fourcc(b"XR24");
pub const ARGB8888: u32 = fourcc(b"AR24");
pub const XBGR8888: u32 = fourcc(b"XB24");
pub const ABGR8888: u32 = fourcc(b"AB24");

/// The linear layout; also what shared memory always uses.
pub const MOD_LINEAR: u64 = 0;
/// "The producer will tell": a DMA-BUF whose modifier was not chosen.
pub const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// The SPA name of a DRM format. These four have the same bytes in memory
/// (DRM names little-endian words, SPA names bytes).
pub fn spa_format(fourcc: u32) -> Option<u32> {
    Some(match fourcc {
        XRGB8888 => s::SPA_VIDEO_FORMAT_BGRx,
        ARGB8888 => s::SPA_VIDEO_FORMAT_BGRA,
        XBGR8888 => s::SPA_VIDEO_FORMAT_RGBx,
        ABGR8888 => s::SPA_VIDEO_FORMAT_RGBA,
        _ => return None,
    })
}

pub fn drm_format(spa: u32) -> Option<u32> {
    [XRGB8888, ARGB8888, XBGR8888, ABGR8888]
        .into_iter()
        .find(|f| spa_format(*f) == Some(spa))
}

/// One format the compositor can render a cast into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    pub fourcc: u32,
    /// The modifiers it can render this format with into a DMA-BUF. Empty:
    /// shared memory only.
    pub modifiers: Vec<u64>,
}

fn prop(key: u32, value: Value) -> Property {
    Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    }
}

fn int_range(default: i32, min: i32, max: i32) -> Value {
    Value::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Range { default, min, max },
    )))
}

fn int_flags(mask: i32) -> Value {
    Value::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Flags {
            default: mask,
            flags: Vec::new(),
        },
    )))
}

pub fn to_bytes(obj: Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
        .map(|(c, _)| c.into_inner())
        .expect("serializing a pod into memory cannot fail")
}

pub fn as_pod(bytes: &[u8]) -> &Pod {
    Pod::from_bytes(bytes).expect("bytes from to_bytes are a pod")
}

/// What the modifier property of an offered format says.
pub enum Modifier<'a> {
    /// Shared memory: no modifier property.
    None,
    /// Any of these; the consumer picks the set it can import.
    Choose(&'a [u64]),
    /// This one, decided after a test allocation.
    Fixed(u64),
}

/// One `EnumFormat` (or `Format`) object.
pub fn format_object(
    id: u32,
    fourcc: u32,
    modifier: Modifier,
    width: u32,
    height: u32,
    max_fps: u32,
) -> Option<Object> {
    let spa = spa_format(fourcc)?;
    let mut props = vec![
        prop(
            s::SPA_FORMAT_mediaType,
            Value::Id(Id(s::SPA_MEDIA_TYPE_video)),
        ),
        prop(
            s::SPA_FORMAT_mediaSubtype,
            Value::Id(Id(s::SPA_MEDIA_SUBTYPE_raw)),
        ),
        prop(s::SPA_FORMAT_VIDEO_format, Value::Id(Id(spa))),
    ];
    match modifier {
        Modifier::None => {}
        Modifier::Choose(mods) => {
            let mods: Vec<i64> = mods.iter().map(|m| *m as i64).collect();
            props.push(Property {
                key: s::SPA_FORMAT_VIDEO_modifier,
                flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
                value: Value::Choice(ChoiceValue::Long(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: mods[0],
                        alternatives: mods,
                    },
                ))),
            });
        }
        Modifier::Fixed(m) => props.push(Property {
            key: s::SPA_FORMAT_VIDEO_modifier,
            flags: PropertyFlags::MANDATORY,
            value: Value::Long(m as i64),
        }),
    }
    let fps = max_fps.max(1);
    props.push(prop(
        s::SPA_FORMAT_VIDEO_size,
        Value::Rectangle(Rectangle { width, height }),
    ));
    // Variable rate: frames come when the screen changes.
    props.push(prop(
        s::SPA_FORMAT_VIDEO_framerate,
        Value::Fraction(Fraction { num: 0, denom: 1 }),
    ));
    props.push(prop(
        s::SPA_FORMAT_VIDEO_maxFramerate,
        Value::Choice(ChoiceValue::Fraction(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Range {
                default: Fraction { num: fps, denom: 1 },
                min: Fraction { num: 1, denom: 1 },
                max: Fraction { num: fps, denom: 1 },
            },
        ))),
    ));
    Some(Object {
        type_: s::SPA_TYPE_OBJECT_Format,
        id,
        properties: props,
    })
}

/// Every format on offer: DMA-BUF ones first, then shared memory. With
/// `fixed`, that format and modifier lead the list (after a test allocation
/// settled it).
pub fn enum_formats(
    formats: &[Format],
    width: u32,
    height: u32,
    max_fps: u32,
    fixed: Option<(u32, u64)>,
) -> Vec<Vec<u8>> {
    let id = s::SPA_PARAM_EnumFormat;
    let mut out = Vec::new();
    if let Some((f, m)) = fixed {
        out.extend(format_object(
            id,
            f,
            Modifier::Fixed(m),
            width,
            height,
            max_fps,
        ));
    }
    for f in formats.iter().filter(|f| !f.modifiers.is_empty()) {
        out.extend(format_object(
            id,
            f.fourcc,
            Modifier::Choose(&f.modifiers),
            width,
            height,
            max_fps,
        ));
    }
    for f in formats {
        out.extend(format_object(
            id,
            f.fourcc,
            Modifier::None,
            width,
            height,
            max_fps,
        ));
    }
    out.into_iter().map(to_bytes).collect()
}

/// What a consumer settled on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Negotiated {
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    /// The consumer's frame-rate cap (0: none given).
    pub max_fps: u32,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Shared memory, linear.
    Shm,
    /// A DMA-BUF with this modifier.
    Dmabuf(u64),
    /// A DMA-BUF, still to be fixed to one of these modifiers by a test
    /// allocation.
    Fixate(Vec<u64>),
}

/// Reads a `Format` param.
///
/// The modifier and frame-rate cap are read from the pod itself rather than
/// through `spa_format_video_raw_parse`, whose optional-field parsing skips
/// a property that is still a choice.
pub fn parse_format(pod: &Pod) -> Option<Negotiated> {
    let mut info = pipewire::spa::param::video::VideoInfoRaw::new();
    info.parse(pod).ok()?;
    let fourcc = drm_format(info.format().as_raw())?;
    let size = info.size();
    let Ok((_, Value::Object(obj))) =
        pipewire::spa::pod::deserialize::PodDeserializer::deserialize_any_from(pod.as_bytes())
    else {
        return None;
    };
    let find = |key: u32| obj.properties.iter().find(|p| p.key == key);
    let max_fps = match find(s::SPA_FORMAT_VIDEO_maxFramerate).map(|p| &p.value) {
        Some(Value::Fraction(f)) => Some(*f),
        Some(Value::Choice(ChoiceValue::Fraction(Choice(_, c)))) => Some(match c {
            ChoiceEnum::None(f) => *f,
            ChoiceEnum::Range { default, .. }
            | ChoiceEnum::Step { default, .. }
            | ChoiceEnum::Enum { default, .. }
            | ChoiceEnum::Flags { default, .. } => *default,
        }),
        _ => None,
    }
    .and_then(|f| f.num.checked_div(f.denom))
    .unwrap_or(0);
    Some(Negotiated {
        fourcc,
        width: size.width,
        height: size.height,
        max_fps,
        kind: modifier_kind(find(s::SPA_FORMAT_VIDEO_modifier)),
    })
}

fn modifier_kind(p: Option<&Property>) -> Kind {
    let Some(p) = p else { return Kind::Shm };
    let mut mods: Vec<u64> = match &p.value {
        Value::Long(m) => vec![*m as u64],
        Value::Choice(ChoiceValue::Long(Choice(
            _,
            ChoiceEnum::Enum {
                default,
                alternatives,
            },
        ))) => std::iter::once(default)
            .chain(alternatives)
            .map(|m| *m as u64)
            .collect(),
        Value::Choice(ChoiceValue::Long(Choice(_, ChoiceEnum::None(m)))) => vec![*m as u64],
        _ => Vec::new(),
    };
    let mut seen = Vec::with_capacity(mods.len());
    mods.retain(|m| {
        if seen.contains(m) {
            false
        } else {
            seen.push(*m);
            true
        }
    });
    if p.flags.contains(PropertyFlags::DONT_FIXATE) {
        Kind::Fixate(mods)
    } else {
        Kind::Dmabuf(mods.first().copied().unwrap_or(MOD_INVALID))
    }
}

/// Size of a cursor metadata block holding a `w`×`h` ARGB bitmap.
pub const fn cursor_meta_size(w: u32, h: u32) -> i32 {
    (std::mem::size_of::<s::spa_meta_cursor>() + std::mem::size_of::<s::spa_meta_bitmap>()) as i32
        + (w * h * 4) as i32
}

/// Largest cursor bitmap sent.
pub const CURSOR_MAX: u32 = 256;
/// Damage rectangles per frame; past that, their bounding box.
pub const DAMAGE_RECTS: i32 = 16;

/// Bytes per row of a shared-memory buffer.
pub fn shm_stride(width: u32) -> u32 {
    (width * 4).next_multiple_of(16)
}

/// `Buffers` and `Meta` params for a settled format.
pub fn buffer_params(n: &Negotiated, planes: u32, cursor: bool) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    let mut buffers = vec![prop(s::SPA_PARAM_BUFFERS_buffers, int_range(4, 2, 8))];
    match n.kind {
        Kind::Shm => {
            let stride = shm_stride(n.width);
            buffers.push(prop(s::SPA_PARAM_BUFFERS_blocks, Value::Int(1)));
            buffers.push(prop(
                s::SPA_PARAM_BUFFERS_size,
                Value::Int((stride * n.height) as i32),
            ));
            buffers.push(prop(s::SPA_PARAM_BUFFERS_stride, Value::Int(stride as i32)));
            buffers.push(prop(s::SPA_PARAM_BUFFERS_align, Value::Int(16)));
            buffers.push(prop(
                s::SPA_PARAM_BUFFERS_dataType,
                int_flags(1 << s::SPA_DATA_MemFd),
            ));
        }
        Kind::Dmabuf(_) | Kind::Fixate(_) => {
            buffers.push(prop(s::SPA_PARAM_BUFFERS_blocks, Value::Int(planes as i32)));
            buffers.push(prop(
                s::SPA_PARAM_BUFFERS_dataType,
                int_flags(1 << s::SPA_DATA_DmaBuf),
            ));
        }
    }
    v.push(Object {
        type_: s::SPA_TYPE_OBJECT_ParamBuffers,
        id: s::SPA_PARAM_Buffers,
        properties: buffers,
    });
    let meta = |t: u32, size: Value| Object {
        type_: s::SPA_TYPE_OBJECT_ParamMeta,
        id: s::SPA_PARAM_Meta,
        properties: vec![
            prop(s::SPA_PARAM_META_type, Value::Id(Id(t))),
            prop(s::SPA_PARAM_META_size, size),
        ],
    };
    v.push(meta(
        s::SPA_META_Header,
        Value::Int(std::mem::size_of::<s::spa_meta_header>() as i32),
    ));
    let region = std::mem::size_of::<s::spa_meta_region>() as i32;
    v.push(meta(
        s::SPA_META_VideoDamage,
        int_range(region * DAMAGE_RECTS, region, region * DAMAGE_RECTS),
    ));
    if cursor {
        v.push(meta(
            s::SPA_META_Cursor,
            int_range(
                cursor_meta_size(64, 64),
                cursor_meta_size(1, 1),
                cursor_meta_size(CURSOR_MAX, CURSOR_MAX),
            ),
        ));
    }
    v.into_iter().map(to_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourccs_match_spa_byte_order() {
        assert_eq!(XRGB8888, 0x3432_5258);
        assert_eq!(spa_format(XRGB8888), Some(s::SPA_VIDEO_FORMAT_BGRx));
        assert_eq!(drm_format(s::SPA_VIDEO_FORMAT_RGBA), Some(ABGR8888));
        assert_eq!(spa_format(fourcc(b"NV12")), None);
    }

    #[test]
    fn formats_parse_back() {
        let fixed = format_object(
            s::SPA_PARAM_Format,
            XRGB8888,
            Modifier::Fixed(0x0300_0000_0000_0014),
            1920,
            1080,
            60,
        )
        .unwrap();
        let bytes = to_bytes(fixed);
        let n = parse_format(as_pod(&bytes)).unwrap();
        assert_eq!(
            n,
            Negotiated {
                fourcc: XRGB8888,
                width: 1920,
                height: 1080,
                max_fps: 60,
                kind: Kind::Dmabuf(0x0300_0000_0000_0014)
            }
        );

        let shm = to_bytes(
            format_object(s::SPA_PARAM_Format, ABGR8888, Modifier::None, 640, 480, 30).unwrap(),
        );
        assert_eq!(parse_format(as_pod(&shm)).unwrap().kind, Kind::Shm);

        let mods = [MOD_LINEAR, 0x0300_0000_0000_0014];
        let choose = to_bytes(
            format_object(
                s::SPA_PARAM_Format,
                XRGB8888,
                Modifier::Choose(&mods),
                64,
                64,
                60,
            )
            .unwrap(),
        );
        assert_eq!(
            parse_format(as_pod(&choose)).unwrap().kind,
            Kind::Fixate(mods.to_vec())
        );
    }

    #[test]
    fn dmabuf_formats_come_first() {
        let formats = [
            Format {
                fourcc: XRGB8888,
                modifiers: vec![MOD_LINEAR],
            },
            Format {
                fourcc: ARGB8888,
                modifiers: vec![],
            },
        ];
        let list = enum_formats(&formats, 100, 100, 60, None);
        assert_eq!(list.len(), 3, "one DMA-BUF offer, two shared-memory ones");
        let kinds: Vec<Kind> = list
            .iter()
            .map(|b| parse_format(as_pod(b)).unwrap().kind)
            .collect();
        assert_eq!(
            kinds,
            [Kind::Fixate(vec![MOD_LINEAR]), Kind::Shm, Kind::Shm]
        );
        assert!(!buffer_params(&parse_format(as_pod(&list[0])).unwrap(), 1, true).is_empty());
    }
}

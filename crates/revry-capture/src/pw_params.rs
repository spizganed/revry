//! SPA pods for PipeWire stream negotiation.

use pipewire::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::VideoFormat;
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

use crate::formats::{DmaBufFormats, OFFERED_FOURCCS};

/// Formats Revry offers, best first. All are packed 32-bit RGB. Item `i`
/// is the SPA name of `OFFERED_FOURCCS[i]`.
pub const OFFERED_FORMATS: [VideoFormat; 4] = [
    VideoFormat::BGRx,
    VideoFormat::BGRA,
    VideoFormat::RGBx,
    VideoFormat::RGBA,
];

fn id_choice(values: &[u32]) -> Value {
    Value::Choice(ChoiceValue::Id(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Enum {
            default: Id(values[0]),
            alternatives: values.iter().map(|&v| Id(v)).collect(),
        },
    )))
}

/// One EnumFormat object.
///
/// With `modifiers`, the object asks for DMA-BUF in `formats[0]` only: the
/// modifier property is mandatory and its choice is not fixated by
/// PipeWire (`DONT_FIXATE`), so the producer selects the modifier that it
/// can allocate. Without `modifiers`, it is an SHM object for all `formats`.
/// `fps` is the maximum frame rate.
pub fn enum_format(formats: &[VideoFormat], modifiers: Option<&[u64]>, fps: u32) -> Object {
    let fps = fps.max(1);
    let raw: Vec<u32> = formats.iter().map(|f| f.as_raw()).collect();
    let format_value = match modifiers {
        Some(_) => Value::Id(Id(raw[0])),
        None => id_choice(&raw),
    };
    let mut properties = vec![
        Property::new(
            FormatProperties::MediaType.as_raw(),
            Value::Id(Id(MediaType::Video.as_raw())),
        ),
        Property::new(
            FormatProperties::MediaSubtype.as_raw(),
            Value::Id(Id(MediaSubtype::Raw.as_raw())),
        ),
        Property::new(FormatProperties::VideoFormat.as_raw(), format_value),
        Property::new(
            FormatProperties::VideoSize.as_raw(),
            Value::Choice(ChoiceValue::Rectangle(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Rectangle {
                        width: 1920,
                        height: 1080,
                    },
                    min: Rectangle {
                        width: 1,
                        height: 1,
                    },
                    max: Rectangle {
                        width: 8192,
                        height: 8192,
                    },
                },
            ))),
        ),
        // `framerate` 0/1 asks for a variable rate: the producer sends a
        // frame when the screen changes. `maxFramerate` caps that rate, so
        // the compositor does not send frames faster than `fps` (OBS and
        // gpu-screen-recorder do the same).
        Property::new(
            FormatProperties::VideoFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction { num: 0, denom: 1 },
                    min: Fraction { num: 0, denom: 1 },
                    max: Fraction {
                        num: 1000,
                        denom: 1,
                    },
                },
            ))),
        ),
        Property::new(
            FormatProperties::VideoMaxFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction { num: fps, denom: 1 },
                    min: Fraction { num: 0, denom: 1 },
                    max: Fraction { num: fps, denom: 1 },
                },
            ))),
        ),
    ];
    if let Some(mods) = modifiers.filter(|m| !m.is_empty()) {
        let longs: Vec<i64> = mods.iter().map(|&m| m as i64).collect();
        properties.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: longs[0],
                    alternatives: longs,
                },
            ))),
        });
    }
    Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties,
    }
}

/// Buffers param after format negotiation. A format with a modifier gets
/// DMA-BUF buffers. Else MemFd or MemPtr buffers.
pub fn buffers_param(dmabuf: bool) -> Object {
    let mask: i32 = if dmabuf {
        1 << spa::sys::SPA_DATA_DmaBuf
    } else {
        (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr)
    };
    Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![Property::new(
            spa::sys::SPA_PARAM_BUFFERS_dataType,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags {
                    default: mask,
                    flags: vec![],
                },
            ))),
        )],
    }
}

/// Buffers param for DMA-BUF buffers with explicit sync. The buffers then
/// carry `SPA_META_SyncTimeline` and two `SPA_DATA_SyncObj` blocks after
/// the planes: the acquire and the release timeline.
pub fn buffers_param_sync_timeline() -> Object {
    let mask: i32 = 1 << spa::sys::SPA_DATA_DmaBuf;
    Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_BUFFERS_dataType,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: mask,
                        flags: vec![],
                    },
                ))),
            ),
            Property {
                key: spa::sys::SPA_PARAM_BUFFERS_metaType,
                flags: PropertyFlags::MANDATORY,
                value: Value::Int(1 << spa::sys::SPA_META_SyncTimeline),
            },
        ],
    }
}

/// Meta param that asks for `spa_meta_header` (it carries the PTS).
pub fn meta_header_param() -> Object {
    Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_META_type,
                Value::Id(Id(spa::sys::SPA_META_Header)),
            ),
            Property::new(
                spa::sys::SPA_PARAM_META_size,
                Value::Int(std::mem::size_of::<spa::sys::spa_meta_header>() as i32),
            ),
        ],
    }
}

/// Meta param that asks for `spa_meta_sync_timeline` (the acquire and
/// release points of explicit sync).
pub fn meta_sync_timeline_param() -> Object {
    Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_META_type,
                Value::Id(Id(spa::sys::SPA_META_SyncTimeline)),
            ),
            Property::new(
                spa::sys::SPA_PARAM_META_size,
                Value::Int(std::mem::size_of::<spa::sys::spa_meta_sync_timeline>() as i32),
            ),
        ],
    }
}

/// Serializes an object to pod bytes.
pub fn serialize(obj: Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("serializing a pod to a Vec cannot fail")
        .0
        .into_inner()
}

/// All EnumFormat params, best first: one DMA-BUF object for each format
/// that has modifiers in `dmabuf`, then one SHM object for all formats.
/// An empty `dmabuf` gives the SHM object only. `fps` is the maximum
/// frame rate.
pub fn enum_formats(dmabuf: &DmaBufFormats, fps: u32) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (format, fourcc) in OFFERED_FORMATS.iter().zip(OFFERED_FOURCCS) {
        let mods = dmabuf.modifiers(fourcc);
        if !mods.is_empty() {
            out.push(serialize(enum_format(&[*format], Some(mods), fps)));
        }
    }
    out.push(serialize(enum_format(&OFFERED_FORMATS, None, fps)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use spa::pod::Pod;
    use spa::pod::deserialize::PodDeserializer;

    fn roundtrip(bytes: &[u8]) -> Object {
        assert!(Pod::from_bytes(bytes).is_some());
        match PodDeserializer::deserialize_any_from(bytes).unwrap().1 {
            Value::Object(o) => o,
            other => panic!("not an object: {other:?}"),
        }
    }

    fn modifier_prop(o: &Object) -> Option<&Property> {
        o.properties
            .iter()
            .find(|p| p.key == FormatProperties::VideoModifier.as_raw())
    }

    #[test]
    fn dmabuf_format_has_mandatory_modifier() {
        let o = roundtrip(&serialize(enum_format(
            &[VideoFormat::BGRx],
            Some(&[0, 5]),
            60,
        )));
        let m = modifier_prop(&o).expect("modifier property");
        assert!(m.flags.contains(PropertyFlags::MANDATORY));
        assert!(m.flags.contains(PropertyFlags::DONT_FIXATE));
        match &m.value {
            Value::Choice(ChoiceValue::Long(Choice(_, ChoiceEnum::Enum { alternatives, .. }))) => {
                assert_eq!(alternatives, &[0, 5]);
            }
            other => panic!("not an enum: {other:?}"),
        }
    }

    #[test]
    fn shm_format_has_no_modifier() {
        let o = roundtrip(&serialize(enum_format(&OFFERED_FORMATS, None, 60)));
        assert!(modifier_prop(&o).is_none());
        assert_eq!(o.id, ParamType::EnumFormat.as_raw());
    }

    #[test]
    fn enum_formats_puts_dmabuf_first_and_shm_last() {
        let only_shm = enum_formats(&DmaBufFormats::default(), 60);
        assert_eq!(only_shm.len(), 1);
        assert!(modifier_prop(&roundtrip(&only_shm[0])).is_none());

        let mut dmabuf = DmaBufFormats::query(|f| {
            if f == crate::frame::drm::XRGB8888 {
                vec![1, 2]
            } else if f == crate::frame::drm::XBGR8888 {
                vec![1]
            } else {
                Vec::new()
            }
        });
        let all = enum_formats(&dmabuf, 60);
        assert_eq!(all.len(), 3);
        assert!(modifier_prop(&roundtrip(&all[0])).is_some());
        assert!(modifier_prop(&roundtrip(&all[1])).is_some());
        assert!(modifier_prop(&roundtrip(&all[2])).is_none());

        // An import failure of modifier 1 leaves one DMA-BUF format.
        dmabuf.remove(1);
        assert_eq!(enum_formats(&dmabuf, 60).len(), 2);
    }

    #[test]
    fn max_framerate_is_capped_at_fps() {
        let o = roundtrip(&serialize(enum_format(&OFFERED_FORMATS, None, 60)));
        let max = o
            .properties
            .iter()
            .find(|p| p.key == FormatProperties::VideoMaxFramerate.as_raw())
            .expect("maxFramerate property");
        match &max.value {
            Value::Choice(ChoiceValue::Fraction(Choice(
                _,
                ChoiceEnum::Range { default, max, .. },
            ))) => {
                assert_eq!((default.num, default.denom), (60, 1));
                assert_eq!((max.num, max.denom), (60, 1));
            }
            other => panic!("not a range: {other:?}"),
        }
    }

    #[test]
    fn buffers_and_meta_serialize() {
        let b = roundtrip(&serialize(buffers_param(false)));
        assert_eq!(b.id, ParamType::Buffers.as_raw());
        let m = roundtrip(&serialize(meta_header_param()));
        assert_eq!(m.id, ParamType::Meta.as_raw());
    }

    #[test]
    fn explicit_sync_buffers_and_meta_serialize() {
        let b = roundtrip(&serialize(buffers_param_sync_timeline()));
        assert_eq!(b.id, ParamType::Buffers.as_raw());
        let meta = b
            .properties
            .iter()
            .find(|p| p.key == spa::sys::SPA_PARAM_BUFFERS_metaType)
            .expect("metaType property");
        assert!(meta.flags.contains(PropertyFlags::MANDATORY));
        assert_eq!(meta.value, Value::Int(1 << spa::sys::SPA_META_SyncTimeline));
        let m = roundtrip(&serialize(meta_sync_timeline_param()));
        assert_eq!(m.id, ParamType::Meta.as_raw());
    }
}

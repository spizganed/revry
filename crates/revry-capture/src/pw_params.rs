//! SPA pods for PipeWire stream negotiation.

use pipewire::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::VideoFormat;
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

use crate::frame::drm;

/// Formats Revry offers, best first. All are packed 32-bit RGB.
pub const OFFERED_FORMATS: [VideoFormat; 4] = [
    VideoFormat::BGRx,
    VideoFormat::BGRA,
    VideoFormat::RGBx,
    VideoFormat::RGBA,
];

/// Modifiers Revry offers for DMA-BUF. Revry has no EGL context to query
/// driver modifiers, so it offers LINEAR (CPU-mappable) first. It also
/// offers `DRM_FORMAT_MOD_INVALID` so that an implicit-modifier producer
/// still negotiates and the diagnostics show it.
pub const OFFERED_MODIFIERS: [u64; 2] = [drm::MOD_LINEAR, drm::MOD_INVALID];

fn id_choice(values: &[u32]) -> Value {
    Value::Choice(ChoiceValue::Id(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Enum {
            default: Id(values[0]),
            alternatives: values.iter().map(|&v| Id(v)).collect(),
        },
    )))
}

/// One EnumFormat object. With `modifiers`, the format asks for DMA-BUF
/// (the modifier property is mandatory). Without, it is an SHM format.
pub fn enum_format(modifiers: Option<&[u64]>) -> Object {
    let formats: Vec<u32> = OFFERED_FORMATS.iter().map(|f| f.as_raw()).collect();
    let mut properties = vec![
        Property::new(
            FormatProperties::MediaType.as_raw(),
            Value::Id(Id(MediaType::Video.as_raw())),
        ),
        Property::new(
            FormatProperties::MediaSubtype.as_raw(),
            Value::Id(Id(MediaSubtype::Raw.as_raw())),
        ),
        Property::new(FormatProperties::VideoFormat.as_raw(), id_choice(&formats)),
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
        Property::new(
            FormatProperties::VideoFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction { num: 60, denom: 1 },
                    min: Fraction { num: 0, denom: 1 },
                    max: Fraction {
                        num: 1000,
                        denom: 1,
                    },
                },
            ))),
        ),
    ];
    if let Some(mods) = modifiers.filter(|m| !m.is_empty()) {
        let longs: Vec<i64> = mods.iter().map(|&m| m as i64).collect();
        properties.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY,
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

/// Serializes an object to pod bytes.
pub fn serialize(obj: Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("serializing a pod to a Vec cannot fail")
        .0
        .into_inner()
}

/// EnumFormat params for the first connect: DMA-BUF first, SHM second.
pub fn initial_formats() -> Vec<Vec<u8>> {
    vec![
        serialize(enum_format(Some(&OFFERED_MODIFIERS))),
        serialize(enum_format(None)),
    ]
}

/// EnumFormat params for the SHM fallback: SHM first. DMA-BUF stays second
/// so that a DMA-BUF-only producer still negotiates.
pub fn shm_first_formats() -> Vec<Vec<u8>> {
    vec![
        serialize(enum_format(None)),
        serialize(enum_format(Some(&OFFERED_MODIFIERS))),
    ]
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

    #[test]
    fn dmabuf_format_has_mandatory_modifier() {
        let o = roundtrip(&serialize(enum_format(Some(&OFFERED_MODIFIERS))));
        let m = o
            .properties
            .iter()
            .find(|p| p.key == FormatProperties::VideoModifier.as_raw())
            .expect("modifier property");
        assert!(m.flags.contains(PropertyFlags::MANDATORY));
    }

    #[test]
    fn shm_format_has_no_modifier() {
        let o = roundtrip(&serialize(enum_format(None)));
        assert!(
            o.properties
                .iter()
                .all(|p| p.key != FormatProperties::VideoModifier.as_raw())
        );
        assert_eq!(o.id, ParamType::EnumFormat.as_raw());
    }

    #[test]
    fn format_order() {
        let first = roundtrip(&initial_formats()[0]);
        assert!(first.properties.len() > roundtrip(&initial_formats()[1]).properties.len());
        let first = roundtrip(&shm_first_formats()[0]);
        assert!(first.properties.len() < roundtrip(&shm_first_formats()[1]).properties.len());
    }

    #[test]
    fn buffers_and_meta_serialize() {
        let b = roundtrip(&serialize(buffers_param(false)));
        assert_eq!(b.id, ParamType::Buffers.as_raw());
        let m = roundtrip(&serialize(meta_header_param()));
        assert_eq!(m.id, ParamType::Meta.as_raw());
    }
}

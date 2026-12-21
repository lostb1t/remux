//! Checks that the hand-written `JsonSchema` impls describe what the types
//! actually serialise to. `#[derive(JsonSchema)]` follows serde attributes
//! only, so enums that serialise through strum or a manual `Serialize` impl
//! need an explicit schema; these tests catch a schema that drifts from the
//! wire format.

use super::codecs::*;
use super::*;
use schemars::{JsonSchema, generate::SchemaSettings};
use serde_json::Value;
use strum::IntoEnumIterator;

fn schema_of<T: JsonSchema>() -> Value {
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    generator
        .root_schema_for::<T>()
        .to_value()
}

fn assert_valid<T: JsonSchema + Serialize + std::fmt::Debug>(value: &T) {
    let schema = schema_of::<T>();
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    let json = serde_json::to_value(value).unwrap();
    assert!(
        validator.is_valid(&json),
        "{value:?} serialises to {json}, which its schema rejects: {schema}"
    );
}

/// Every variant of an open string enum, plus an unrecognised value, must
/// serialise to a string the schema accepts, and every known variant must be
/// listed in the schema's `examples`.
fn check_open_string_enum<T>(is_other: fn(&T) -> bool)
where
    T: JsonSchema + Serialize + IntoEnumIterator + std::fmt::Debug + std::str::FromStr,
{
    let examples: Vec<String> = schema_of::<T>()["examples"]
        .as_array()
        .expect("open string enums list their known values as examples")
        .iter()
        .map(|v| {
            v.as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    for variant in T::iter() {
        assert_valid(&variant);
        if !is_other(&variant) {
            let wire = serde_json::to_value(&variant).unwrap();
            assert!(
                examples.contains(
                    &wire
                        .as_str()
                        .unwrap()
                        .to_string()
                ),
                "{variant:?} serialises to {wire}, missing from examples {examples:?}"
            );
        }
    }
    let other = "x-unrecognised"
        .parse::<T>()
        .unwrap_or_else(|_| {
            panic!("unrecognised values parse into the catch-all variant")
        });
    assert!(is_other(&other));
    assert_valid(&other);
}

#[test]
fn video_codec_schema_matches_wire_format() {
    check_open_string_enum::<VideoCodec>(|v| matches!(v, VideoCodec::Other(_)));
    assert_eq!(serde_json::to_value(VideoCodec::H264).unwrap(), "h264");
    assert!(
        schema_of::<VideoCodec>()["examples"]
            .as_array()
            .unwrap()
            .contains(&Value::from("h264"))
    );
}

#[test]
fn audio_codec_schema_matches_wire_format() {
    check_open_string_enum::<AudioCodec>(|v| matches!(v, AudioCodec::Other(_)));
}

#[test]
fn container_and_protocol_schemas_match_wire_format() {
    check_open_string_enum::<VideoContainer>(|v| matches!(v, VideoContainer::Other(_)));
    check_open_string_enum::<TranscodingProtocol>(|v| {
        matches!(v, TranscodingProtocol::Other(_))
    });
    check_open_string_enum::<DlnaProfileType>(|v| {
        matches!(v, DlnaProfileType::Other(_))
    });
    check_open_string_enum::<CodecProfileType>(|v| {
        matches!(v, CodecProfileType::Other(_))
    });
}

#[test]
fn profile_condition_schemas_match_wire_format() {
    check_open_string_enum::<ProfileConditionType>(|v| {
        matches!(v, ProfileConditionType::Other(_))
    });
    check_open_string_enum::<ProfileConditionProperty>(|v| {
        matches!(v, ProfileConditionProperty::Other(_))
    });
    assert_valid(&ProfileCondition {
        condition: Some(ProfileConditionType::EqualsAny),
        property: Some(ProfileConditionProperty::VideoCodecTag),
        value: Some("hvc1".into()),
        is_required: Some(true),
    });
}

#[test]
fn transcode_reasons_schema_matches_wire_format() {
    let all = TranscodeReasons(
        TranscodeReasonKind::iter()
            .map(|kind| {
                strum::EnumMessage::get_serializations(&kind)[0]
                    .parse::<TranscodeReason>()
                    .unwrap()
            })
            .collect(),
    );
    assert_valid(&all);
    assert_valid(&TranscodeReasons::default());

    let schema = schema_of::<TranscodeReasons>();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(!validator.is_valid(&serde_json::json!(["NotAReason"])));
}

#[test]
fn dto_uuids_are_described_as_dashless() {
    // `#[dto]` serialises UUIDs without dashes; `format: uuid` would reject that.
    let dto = RecommendationDto {
        category_id: Some(Uuid::nil()),
        baseline_item_id: Some(Uuid::nil()),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(&dto).unwrap()["CategoryId"],
        "00000000000000000000000000000000"
    );
    assert_valid(&dto);
    assert_valid(&RecommendationDto::default());
}

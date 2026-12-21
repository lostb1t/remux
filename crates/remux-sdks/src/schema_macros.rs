/// `JsonSchema` for a strum enum that is (de)serialised as a plain string and
/// has a catch-all `Other(String)` variant.
///
/// `#[derive(JsonSchema)]` only follows serde attributes, so for these enums it
/// would describe variant names (`"H264"`) and an `Other` object, while the
/// wire format is the strum `Display` string (`"h264"`, or any other string).
/// The schema is therefore an open string whose `examples` are the canonical
/// strings of the known variants, taken from the enum itself so they can't
/// drift. The enum must derive `strum::EnumIter`.
macro_rules! open_string_enum_schema {
    ($ty:ident, $other:ident, $description:literal) => {
        impl ::schemars::JsonSchema for $ty {
            fn schema_name() -> ::std::borrow::Cow<'static, str> {
                stringify!($ty).into()
            }

            fn json_schema(_: &mut ::schemars::SchemaGenerator) -> ::schemars::Schema {
                use ::strum::IntoEnumIterator as _;
                let known: Vec<String> = <$ty>::iter()
                    .filter(|v| !matches!(v, $ty::$other(_)))
                    .map(|v| v.to_string())
                    .collect();
                ::schemars::json_schema!({
                    "type": "string",
                    "description": $description,
                    "examples": known,
                })
            }
        }
    };
}

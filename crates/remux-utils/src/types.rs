use nutype::nutype;

/// Text with something in it: empty or whitespace-only text is rejected, as
/// addons and TMDB send `""` or `" "` for a field they have nothing for.
/// The text itself is kept as is, not trimmed.
#[nutype(
    validate(predicate = |s| !s.trim().is_empty()),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Serialize,
        Deserialize,
        AsRef,
        Deref,
        Into
    )
)]
pub struct NonEmptyString(String);

// A column read back as text must still be non-empty, so an empty string
// stored before this type existed fails loudly instead of slipping through.
#[cfg(feature = "sqlx")]
mod sqlx_impls {
    use super::NonEmptyString;

    impl<DB> sqlx::Type<DB> for NonEmptyString
    where
        DB: sqlx::Database,
        String: sqlx::Type<DB>,
    {
        fn type_info() -> DB::TypeInfo {
            String::type_info()
        }
        fn compatible(ty: &DB::TypeInfo) -> bool {
            String::compatible(ty)
        }
    }

    impl<'r, DB> sqlx::Decode<'r, DB> for NonEmptyString
    where
        DB: sqlx::Database,
        String: sqlx::Decode<'r, DB>,
    {
        fn decode(
            value: <DB as sqlx::Database>::ValueRef<'r>,
        ) -> Result<Self, sqlx::error::BoxDynError> {
            Ok(NonEmptyString::try_new(String::decode(value)?)?)
        }
    }

    impl<'q, DB> sqlx::Encode<'q, DB> for NonEmptyString
    where
        DB: sqlx::Database,
        String: sqlx::Encode<'q, DB>,
    {
        fn encode_by_ref(
            &self,
            buf: &mut <DB as sqlx::Database>::ArgumentBuffer<'q>,
        ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
            <String as sqlx::Encode<'q, DB>>::encode_by_ref(&**self, buf)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NonEmptyString;

    #[test]
    fn blank_text_is_empty_and_real_text_is_kept_as_is() {
        for blank in ["", " ", "\t\n", "\u{a0}"] {
            assert!(NonEmptyString::try_new(blank).is_err(), "{blank:?}");
        }
        assert_eq!(
            NonEmptyString::try_new(" A film. ")
                .unwrap()
                .as_ref() as &str,
            " A film. "
        );
        assert!(serde_json::from_str::<NonEmptyString>("\" \"").is_err());
    }
}

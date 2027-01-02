use std::{fmt, str::FromStr};

/// A normalized metadata language tag: a 2-3 letter ISO 639 code with an
/// optional region/script subtag, lowercased (`"es"`, `"pt-br"`, `"zh-hant"`).
/// `_` is accepted as a separator and normalized to `-`.
///
/// Only ASCII letters, digits and a single `-` can appear in the inner
/// string, so it is safe to embed as a SQL string literal.
#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde_with::SerializeDisplay,
    serde_with::DeserializeFromStr,
    ::schemars::JsonSchema,
)]
pub struct MetadataLanguage(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid metadata language tag: {0:?}")]
pub struct InvalidMetadataLanguage(pub String);

impl MetadataLanguage {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The primary language subtag: `"pt"` for `"pt-br"`, itself otherwise.
    pub fn base(&self) -> &str {
        self.0
            .split_once('-')
            .map_or(
                self.0
                    .as_str(),
                |(base, _)| base,
            )
    }

    /// The other code TMDB files the same language under. Bokmål is `nb`, but
    /// most of TMDB's is under the older `no`. Nynorsk (`nn`) is its own.
    pub fn other_code(&self) -> Option<&'static str> {
        match self.base() {
            "nb" => Some("no"),
            "no" => Some("nb"),
            _ => None,
        }
    }

    /// Tags to try in order when looking up a translation: the full tag,
    /// then the primary language subtag when there is a region/script, then
    /// the language's [other code](Self::other_code).
    pub fn fallbacks(&self) -> Vec<&str> {
        let base = self.base();
        std::iter::once(self.as_str())
            .chain((base != self.0).then_some(base))
            .chain(self.other_code())
            .collect()
    }

    /// Whether text stored in `default` already serves a reader of this
    /// language: the same tag, or a bare language (`en`) whose regional
    /// variant (`en-us`) is the default.
    pub fn is_covered_by(&self, default: &MetadataLanguage) -> bool {
        self == default
            || (self.base() == self.as_str() && self.base() == default.base())
    }

    /// Deserialize an optional tag where an empty string, like `null`,
    /// means unset. Any other value must be a valid tag.
    pub fn deserialize_optional<'de, D>(
        deserializer: D,
    ) -> Result<Option<Self>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let tag: Option<String> = serde::Deserialize::deserialize(deserializer)?;
        tag.filter(|t| {
            !t.trim()
                .is_empty()
        })
        .map(|t| {
            t.parse()
                .map_err(serde::de::Error::custom)
        })
        .transpose()
    }
}

impl FromStr for MetadataLanguage {
    type Err = InvalidMetadataLanguage;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s
            .trim()
            .to_ascii_lowercase()
            .replace('_', "-");
        let mut parts = normalized.split('-');
        let base_ok = parts
            .next()
            .is_some_and(|b| {
                (2..=3).contains(&b.len())
                    && b.bytes()
                        .all(|c| c.is_ascii_lowercase())
            });
        let rest: Vec<&str> = parts.collect();
        let rest_ok = match rest.as_slice() {
            [] => true,
            [sub] => {
                (2..=8).contains(&sub.len())
                    && sub
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric())
            }
            _ => false,
        };
        if base_ok && rest_ok {
            Ok(Self(normalized))
        } else {
            Err(InvalidMetadataLanguage(s.to_string()))
        }
    }
}

impl fmt::Display for MetadataLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lang(s: &str) -> MetadataLanguage {
        s.parse()
            .unwrap()
    }

    #[test]
    fn bare_language_is_covered_by_its_regional_default() {
        assert!(lang("en").is_covered_by(&lang("en-US")));
        assert!(lang("en-us").is_covered_by(&lang("en-US")));
        assert!(!lang("en-gb").is_covered_by(&lang("en-US")));
        assert!(!lang("en-us").is_covered_by(&lang("en")));
        assert!(!lang("es").is_covered_by(&lang("en")));
    }

    #[test]
    fn parses_and_normalizes() {
        assert_eq!(lang("es").as_str(), "es");
        assert_eq!(lang("pt-BR").as_str(), "pt-br");
        assert_eq!(lang(" pt_BR ").as_str(), "pt-br");
        assert_eq!(lang("zh-Hant").as_str(), "zh-hant");
        assert_eq!(lang("fil").as_str(), "fil");
    }

    #[test]
    fn rejects_malformed_tags() {
        for bad in [
            "", " ", "e", "english", "es-", "-es", "es-mx-x", "es'", "es;--", "e1",
        ] {
            assert!(
                bad.parse::<MetadataLanguage>()
                    .is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn fallbacks_include_base_for_regional_tags() {
        assert_eq!(lang("pt-br").fallbacks(), vec!["pt-br", "pt"]);
        assert_eq!(lang("es").fallbacks(), vec!["es"]);
    }

    #[test]
    fn fallbacks_end_with_the_languages_other_code() {
        assert_eq!(lang("nb").fallbacks(), vec!["nb", "no"]);
        assert_eq!(lang("nb-no").fallbacks(), vec!["nb-no", "nb", "no"]);
        assert_eq!(lang("no").fallbacks(), vec!["no", "nb"]);
        assert_eq!(lang("nn").fallbacks(), vec!["nn"]);
    }

    #[derive(Debug, serde::Deserialize)]
    struct Pref {
        #[serde(default, deserialize_with = "MetadataLanguage::deserialize_optional")]
        language: Option<MetadataLanguage>,
    }

    fn pref(json: &str) -> Result<Option<MetadataLanguage>, serde_json::Error> {
        serde_json::from_str::<Pref>(json).map(|p| p.language)
    }

    #[test]
    fn optional_tag_treats_empty_as_unset_and_rejects_invalid() {
        assert_eq!(pref("{}").unwrap(), None);
        assert_eq!(pref(r#"{"language": null}"#).unwrap(), None);
        assert_eq!(pref(r#"{"language": ""}"#).unwrap(), None);
        assert_eq!(
            pref(r#"{"language": "pt-BR"}"#).unwrap(),
            Some(lang("pt-br"))
        );
        assert!(pref(r#"{"language": "english"}"#).is_err());
    }

    #[test]
    fn serializes_as_the_normalized_tag() {
        assert_eq!(serde_json::to_string(&lang("pt-BR")).unwrap(), r#""pt-br""#);
    }
}

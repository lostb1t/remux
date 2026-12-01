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

    /// Tags to try in order when looking up a translation: the full tag,
    /// then the primary language subtag when there is a region/script.
    pub fn fallbacks(&self) -> Vec<&str> {
        let base = self.base();
        if base == self.0 {
            vec![
                self.0
                    .as_str(),
            ]
        } else {
            vec![
                self.0
                    .as_str(),
                base,
            ]
        }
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

/// A metadata language for requests made to one address, for the requests
/// that carry no user to read a language from, such as a client's bare
/// `/Items/{id}/Images/Primary` poster request. A household can then add the
/// server in each person's client under their language's address.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MetadataLanguageHost {
    /// A host name such as `es.example.com`. A scheme, port or path is
    /// ignored, and so is case.
    pub host: String,
    pub language: MetadataLanguage,
}

impl MetadataLanguageHost {
    /// The language of the first entry whose host is `host` (a request's
    /// `Host`, which may carry a port).
    pub fn find<'a>(entries: &'a [Self], host: &str) -> Option<&'a MetadataLanguage> {
        let host = normalize_host(host);
        if host.is_empty() {
            return None;
        }
        entries
            .iter()
            .find(|e| normalize_host(&e.host) == host)
            .map(|e| &e.language)
    }
}

impl MetadataLanguageHost {
    /// Parse the dashboard's `host=language, host=language` list. Blank
    /// entries are skipped; a malformed entry is an error naming it.
    pub fn parse_list(list: &str) -> Result<Vec<Self>, String> {
        list.split([',', '\n'])
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(|entry| {
                let (host, language) = entry
                    .split_once('=')
                    .ok_or_else(|| format!("{entry:?} is not host=language"))?;
                let host = host.trim();
                if normalize_host(host).is_empty() {
                    return Err(format!("{entry:?} has no host"));
                }
                let language = language
                    .parse()
                    .map_err(|e: InvalidMetadataLanguage| e.to_string())?;
                Ok(Self {
                    host: host.to_string(),
                    language,
                })
            })
            .collect()
    }

    /// The inverse of [`Self::parse_list`].
    pub fn format_list(entries: &[Self]) -> String {
        entries
            .iter()
            .map(|e| format!("{}={}", e.host, e.language))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// `host` lowercased, without a scheme, path, port or trailing dot.
fn normalize_host(host: &str) -> String {
    let host = host.trim();
    let host = host
        .split_once("://")
        .map_or(host, |(_, rest)| rest);
    let host = host
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host = match host.strip_prefix('[') {
        // An IPv6 literal: `[::1]:8096`.
        Some(v6) => v6
            .split_once(']')
            .map_or(v6, |(addr, _)| addr),
        None => host
            .split_once(':')
            .map_or(host, |(name, _)| name),
    };
    host.trim_end_matches('.')
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lang(s: &str) -> MetadataLanguage {
        s.parse()
            .unwrap()
    }

    fn host(host: &str, language: &str) -> MetadataLanguageHost {
        MetadataLanguageHost {
            host: host.to_string(),
            language: lang(language),
        }
    }

    #[test]
    fn host_language_matches_the_request_host() {
        let entries = [
            host("es.example.com", "es"),
            host("https://PT.example.com/", "pt-BR"),
        ];
        let find = |h: &str| {
            MetadataLanguageHost::find(&entries, h).map(MetadataLanguage::as_str)
        };
        assert_eq!(find("es.example.com"), Some("es"));
        assert_eq!(find("ES.Example.com:8096"), Some("es"));
        assert_eq!(find("es.example.com."), Some("es"));
        assert_eq!(find("pt.example.com"), Some("pt-br"));
        assert_eq!(find("example.com"), None);
        assert_eq!(find("www.es.example.com"), None);
        assert_eq!(find(""), None);
        assert_eq!(MetadataLanguageHost::find(&[], "es.example.com"), None);
    }

    #[test]
    fn host_language_strips_ports_from_ipv6_and_ipv4_hosts() {
        let entries = [host("[fd00::2]", "es"), host("192.168.1.20:8096", "fr")];
        let find = |h: &str| {
            MetadataLanguageHost::find(&entries, h).map(MetadataLanguage::as_str)
        };
        assert_eq!(find("[fd00::2]:8096"), Some("es"));
        assert_eq!(find("192.168.1.20"), Some("fr"));
        assert_eq!(find("192.168.1.21:8096"), None);
    }

    #[test]
    fn host_language_list_round_trips() {
        let parsed = MetadataLanguageHost::parse_list(
            " es.example.com = es,, pt.example.com=pt-BR \n",
        )
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                host("es.example.com", "es"),
                host("pt.example.com", "pt-br")
            ]
        );
        assert_eq!(
            MetadataLanguageHost::format_list(&parsed),
            "es.example.com=es, pt.example.com=pt-br"
        );
        assert_eq!(MetadataLanguageHost::parse_list("  "), Ok(vec![]));
        for bad in ["es.example.com", "=es", "es.example.com=spanish"] {
            assert!(MetadataLanguageHost::parse_list(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn host_language_rejects_an_invalid_language() {
        let bad: Result<MetadataLanguageHost, _> =
            serde_json::from_str(r#"{"Host":"es.example.com","Language":"spanish"}"#);
        assert!(bad.is_err());
        let ok: MetadataLanguageHost =
            serde_json::from_str(r#"{"Host":"es.example.com","Language":"es"}"#)
                .unwrap();
        assert_eq!(ok, host("es.example.com", "es"));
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

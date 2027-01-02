use serde::{Deserialize, Serialize};

use crate::{Endpoint, remux::MetadataLanguage};

#[cfg(test)]
use super::TranslationData;
use super::{Translation, Translations};

fn non_empty(s: Option<&String>) -> Option<String> {
    s.map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Home region for a bare language: its code uppercased (`es` → `ES`),
/// except where TMDB's main region uses another code (`en` → `US`).
fn default_region(base: &str) -> String {
    match base {
        "en" => "US",
        "zh" => "CN",
        "ar" => "SA",
        other => return other.to_ascii_uppercase(),
    }
    .to_string()
}

impl Translations {
    /// Translations in `base` (ISO 639-1). With `region`, only that
    /// country's; without, the language's home country first, then the rest
    /// in TMDB's order.
    pub(super) fn in_language<'a>(
        &'a self,
        base: &'a str,
        region: Option<&'a str>,
    ) -> impl Iterator<Item = &'a Translation> + 'a {
        let home = default_region(base);
        let mut same_language: Vec<&Translation> = self
            .translations
            .iter()
            .filter(|t| {
                t.iso_639_1
                    .eq_ignore_ascii_case(base)
                    && region.is_none_or(|r| {
                        t.iso_3166_1
                            .eq_ignore_ascii_case(r)
                    })
            })
            .collect();
        same_language.sort_by_key(|t| {
            !t.iso_3166_1
                .eq_ignore_ascii_case(&home)
        });
        same_language.into_iter()
    }

    /// Title and overview for `language`. A region-tagged language
    /// (`pt-br`) wants that exact region; a bare one (`es`) takes each field
    /// from the language's home region, else from any region.
    pub fn text_for(
        &self,
        language: &MetadataLanguage,
    ) -> (Option<String>, Option<String>) {
        let base = language.base();
        let region = language
            .as_str()
            .get(base.len() + 1..);
        let title = self
            .in_language(base, region)
            .find_map(|t| {
                non_empty(
                    t.data
                        .title
                        .as_ref(),
                )
                .or_else(|| {
                    non_empty(
                        t.data
                            .name
                            .as_ref(),
                    )
                })
            });
        let overview = self
            .in_language(base, region)
            .find_map(|t| {
                non_empty(
                    t.data
                        .overview
                        .as_ref(),
                )
            });
        (title, overview)
    }
}

/// TMDB's `language` query parameter for a metadata language: `es`, `pt-BR`.
pub fn language_param(language: &MetadataLanguage) -> String {
    let base = language.base();
    if base == language.as_str() {
        base.to_string()
    } else {
        format!(
            "{base}-{}",
            language.as_str()[base.len() + 1..].to_ascii_uppercase()
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum GenreListKind {
    #[default]
    Movie,
    Tv,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenreListEndpoint {
    #[serde(skip)]
    pub kind: GenreListKind,
    pub language: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GenreList {
    /// Only the genres that have a name: in a language nobody translated them
    /// into, such as Norwegian or Croatian, TMDB sends every name as `null`.
    #[serde(default, deserialize_with = "named_genres")]
    pub genres: Vec<super::Genre>,
}

fn named_genres<'de, D>(deserializer: D) -> Result<Vec<super::Genre>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Entry {
        id: u64,
        name: Option<String>,
    }
    Ok(Vec::<Entry>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|g| {
            non_empty(
                g.name
                    .as_ref(),
            )
            .map(|name| super::Genre { id: g.id, name })
        })
        .collect())
}

impl Endpoint for GenreListEndpoint {
    type Output = GenreList;

    fn path(&self) -> String {
        match self.kind {
            GenreListKind::Movie => "genre/movie/list".to_string(),
            GenreListKind::Tv => "genre/tv/list".to_string(),
        }
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_genre_without_a_name_is_left_out_of_the_list() {
        let list: GenreList = serde_json::from_value(serde_json::json!({ "genres": [
            { "id": 28, "name": null },
            { "id": 12, "name": "" },
            { "id": 16, "name": "Animasjon" }
        ] }))
        .unwrap();
        let genres: Vec<_> = list
            .genres
            .into_iter()
            .map(|g| (g.id, g.name))
            .collect();
        assert_eq!(genres, [(16, "Animasjon".to_string())]);
    }

    fn lang(s: &str) -> MetadataLanguage {
        s.parse()
            .unwrap()
    }

    fn tr(lang: &str, region: &str, title: &str, overview: &str) -> Translation {
        Translation {
            iso_639_1: lang.into(),
            iso_3166_1: region.into(),
            data: TranslationData {
                title: Some(title.into()),
                name: None,
                overview: Some(overview.into()),
            },
        }
    }

    fn sample() -> Translations {
        Translations {
            translations: vec![
                tr("es", "MX", "El viaje de Chihiro (MX)", "MX overview"),
                tr("es", "ES", "El viaje de Chihiro", "ES overview"),
                tr("pt", "BR", "A Viagem de Chihiro", "BR overview"),
                tr("ja", "JP", "千と千尋の神隠し", ""),
            ],
        }
    }

    #[test]
    fn bare_language_prefers_home_region() {
        assert_eq!(
            sample().text_for(&lang("es")),
            (
                Some("El viaje de Chihiro".into()),
                Some("ES overview".into())
            )
        );
    }

    #[test]
    fn bare_english_prefers_us() {
        let translations = Translations {
            translations: vec![
                tr("en", "GB", "Spirited Away (GB)", "GB overview"),
                tr("en", "US", "Spirited Away", "US overview"),
            ],
        };
        assert_eq!(
            translations.text_for(&lang("en")),
            (Some("Spirited Away".into()), Some("US overview".into()))
        );
    }

    #[test]
    fn bare_language_falls_back_to_any_region() {
        assert_eq!(
            sample().text_for(&lang("pt")),
            (
                Some("A Viagem de Chihiro".into()),
                Some("BR overview".into())
            )
        );
    }

    #[test]
    fn region_tagged_language_wants_that_region() {
        assert_eq!(
            sample().text_for(&lang("es-mx")),
            (
                Some("El viaje de Chihiro (MX)".into()),
                Some("MX overview".into())
            )
        );
        assert_eq!(sample().text_for(&lang("pt-pt")), (None, None));
    }

    #[test]
    fn empty_fields_come_back_as_none() {
        assert_eq!(
            sample().text_for(&lang("ja")),
            (Some("千と千尋の神隠し".into()), None)
        );
        assert_eq!(sample().text_for(&lang("fr")), (None, None));
    }

    #[test]
    fn series_name_is_used_as_title() {
        let t = Translations {
            translations: vec![Translation {
                iso_639_1: "fr".into(),
                iso_3166_1: "FR".into(),
                data: TranslationData {
                    title: None,
                    name: Some("Le Bureau".into()),
                    overview: None,
                },
            }],
        };
        assert_eq!(
            t.text_for(&lang("fr"))
                .0
                .as_deref(),
            Some("Le Bureau")
        );
    }

    #[test]
    fn language_param_uppercases_region() {
        assert_eq!(language_param(&lang("pt-br")), "pt-BR");
        assert_eq!(language_param(&lang("es")), "es");
    }
}

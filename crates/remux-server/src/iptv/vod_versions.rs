//! How an Xtream add-on's VOD copies of a library movie or episode are
//! offered as versions: which are left out, what they are called, which
//! near-identical copies collapse into one and in what order they come.
//!
//! Everything is read from the provider's own metadata (the names, the time a
//! copy was added, the panel's media info); no file is opened or probed.

use std::{collections::HashMap, sync::LazyLock};

use crate::{
    addons::{AddonOption, AddonOptionType},
    db::IptvVersion,
};

/// The admin's choices for one Xtream add-on, read from its config.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VodVersions {
    /// Leave out cam and telesync copies.
    hide_cam: bool,
    /// Leave out copies with one of these tags, as [`tag_key`] writes them.
    hide_tags: Vec<String>,
    /// Clean names, one version per audio and resolution, ranked.
    clean: bool,
    /// Preferred audio languages, best first (`es-419`, `es`, `en`).
    audio_order: Vec<String>,
}

impl Default for VodVersions {
    fn default() -> Self {
        Self {
            hide_cam: true,
            hide_tags: Vec::new(),
            clean: false,
            audio_order: Vec::new(),
        }
    }
}

impl VodVersions {
    pub(crate) fn options() -> Vec<AddonOption> {
        vec![
            AddonOption {
                id: "vod_hide_cam".to_string(),
                name: "Hide cam and telesync copies".to_string(),
                description: Some(
                    "Leave out VOD copies whose name marks them as a cinema \
                     recording (CAM, HDCAM, TS, HDTS, telesync)."
                        .to_string(),
                ),
                required: false,
                default: Some(serde_json::Value::Bool(true)),
                kind: AddonOptionType::Boolean,
            },
            AddonOption {
                id: "vod_hide_tags".to_string(),
                name: "Hide VOD copies tagged".to_string(),
                description: Some(
                    "Leave out VOD copies with one of these tags in brackets in \
                     their name, e.g. `PL` for \"Titanic (1997) [PL]\". The \
                     whole tag has to match: `PL` keeps \"[PL 4K]\"."
                        .to_string(),
                ),
                required: false,
                default: None,
                kind: AddonOptionType::StringList,
            },
            AddonOption {
                id: "vod_clean_versions".to_string(),
                name: "Tidy VOD versions".to_string(),
                description: Some(
                    "Name each VOD version by title, resolution and audio \
                     language read from the provider's tags (e.g. \"(Lat)\", \
                     \"[4K]\") instead of the raw name, keep only the newest of \
                     copies with the same audio and resolution, and list them by \
                     preferred audio language, then resolution, then newest."
                        .to_string(),
                ),
                required: false,
                default: Some(serde_json::Value::Bool(false)),
                kind: AddonOptionType::Boolean,
            },
            AddonOption {
                id: "vod_audio_languages".to_string(),
                name: "Preferred VOD audio languages".to_string(),
                description: Some(
                    "With Tidy VOD versions on, versions in these audio languages \
                     come first, in this order, e.g. `es-419`, `es`, `en`. `es` \
                     also matches `es-419` and `es-ES`."
                        .to_string(),
                ),
                required: false,
                default: None,
                kind: AddonOptionType::StringList,
            },
        ]
    }

    pub(crate) fn from_cfg(cfg: &serde_json::Value) -> Self {
        let audio_order = cfg["vod_audio_languages"]
            .as_array()
            .map(|langs| {
                langs
                    .iter()
                    .filter_map(|l| l.as_str())
                    .map(|l| {
                        l.trim()
                            .to_ascii_lowercase()
                    })
                    .filter(|l| !l.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let hide_tags = cfg["vod_hide_tags"]
            .as_array()
            .map(|tags| {
                tags.iter()
                    .filter_map(|t| t.as_str())
                    .map(tag_key)
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            hide_tags,
            hide_cam: cfg["vod_hide_cam"]
                .as_bool()
                .unwrap_or(true),
            clean: cfg["vod_clean_versions"]
                .as_bool()
                .unwrap_or(false),
            audio_order,
        }
    }

    /// The versions to offer, in order.
    pub(crate) fn apply(
        &self,
        versions: Vec<IptvVersion>,
    ) -> Vec<crate::stream::StreamInfo> {
        let mut copies: Vec<(IptvVersion, Tags)> = versions
            .into_iter()
            .filter(|v| !self.hides_tag_of(v))
            .map(|v| {
                let tags = Tags::of(&v);
                (v, tags)
            })
            .filter(|(_, tags)| !(self.hide_cam && tags.cam))
            .collect();
        if !self.clean {
            return copies
                .into_iter()
                .map(|(v, _)| stream(v.url, v.name))
                .collect();
        }

        // Newest first, so the first copy of each (audio, resolution) is kept.
        copies.sort_by_key(|(v, _)| std::cmp::Reverse(v.added));
        let mut seen = std::collections::HashSet::new();
        copies.retain(|(_, tags)| {
            seen.insert((
                tags.audio
                    .clone(),
                tags.resolution,
            ))
        });
        copies.sort_by_key(|(v, tags)| {
            (
                self.audio_rank(&tags.audio),
                std::cmp::Reverse(tags.resolution),
                std::cmp::Reverse(v.added),
            )
        });
        copies
            .into_iter()
            .map(|(v, tags)| {
                let name = tags.label();
                stream(v.url, name)
            })
            .collect()
    }

    /// Whether the copy's name, or its series' name, has a hidden tag.
    fn hides_tag_of(&self, v: &IptvVersion) -> bool {
        !self
            .hide_tags
            .is_empty()
            && [
                Some(
                    v.name
                        .as_str(),
                ),
                v.series_name
                    .as_deref(),
            ]
            .into_iter()
            .flatten()
            .flat_map(|name| TAG.captures_iter(name))
            .any(|tag| {
                self.hide_tags
                    .contains(&tag_key(&tag[1]))
            })
    }

    /// Position of the first preferred language the copy has; copies with
    /// none of them come after all that do.
    fn audio_rank(&self, audio: &Audio) -> usize {
        self.audio_order
            .iter()
            .position(|want| {
                audio
                    .languages
                    .iter()
                    .any(|have| {
                        let have = have.to_ascii_lowercase();
                        have == *want
                            || have
                                .strip_prefix(want.as_str())
                                .is_some_and(|rest| rest.starts_with('-'))
                    })
            })
            .unwrap_or(
                self.audio_order
                    .len(),
            )
    }
}

/// A tag without its brackets, case and outer spaces, to compare it by.
fn tag_key(tag: &str) -> String {
    tag.trim_matches(|c: char| c.is_whitespace() || "()[]".contains(c))
        .to_lowercase()
}

fn stream(url: String, name: String) -> crate::stream::StreamInfo {
    crate::stream::StreamInfo {
        descriptor: crate::stream::StreamDescriptor::http(url),
        name: Some(name),
        ..Default::default()
    }
}

/// The audio a copy's tags claim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
struct Audio {
    /// BCP 47 tags, in the order the name gives them.
    languages: Vec<String>,
    /// "Dual" / "Multi": more than one audio track.
    dual: bool,
    /// Original audio with subtitles.
    subtitled: bool,
}

/// What a copy's name (and, for an episode, its series' name and the panel's
/// media info) says about it.
#[derive(Debug, Clone, PartialEq)]
struct Tags {
    /// The name with the recognised tags taken out.
    title: String,
    audio: Audio,
    /// Frame height class, e.g. 1080.
    resolution: Option<u32>,
    cam: bool,
}

/// One recognised word of a tag.
enum Word {
    Language(&'static str),
    Dual,
    Subtitled,
    Resolution(u32),
    Cam,
    /// A word that only qualifies the others ("audio" in "Dual Audio").
    Filler,
}

/// A whole tag that names a language, matched before it is split into words.
fn whole_tag_language(tag: &str) -> Option<&'static str> {
    Some(match tag {
        "es-419" | "es_419" | "es-mx" | "es-la" => "es-419",
        "es-es" | "es_es" => "es-ES",
        "pt-br" | "pt_br" => "pt-BR",
        _ => return None,
    })
}

fn word(w: &str) -> Option<Word> {
    use Word::*;
    Some(match w {
        "lat" | "latino" | "latina" | "latam" | "latinoamerica" | "latinoamericano"
        | "mx" | "mex" | "mexico" | "méxico" => Language("es-419"),
        "cast" | "castellano" | "castilian" | "españa" | "spain" => Language("es-ES"),
        "es" | "esp" | "spa" | "español" | "espanol" | "spanish" => Language("es"),
        "en" | "eng" | "english" | "ingles" | "inglés" => Language("en"),
        "pt" | "por" | "portugues" | "português" | "portuguese" => Language("pt"),
        "dublado" | "br" => Language("pt-BR"),
        "fr" | "fre" | "fra" | "french" | "francais" | "français" | "vf" | "vff" => {
            Language("fr")
        }
        "de" | "ger" | "deu" | "german" | "deutsch" => Language("de"),
        "it" | "ita" | "italian" | "italiano" => Language("it"),
        "ja" | "jap" | "jpn" | "japanese" => Language("ja"),
        "ko" | "kor" | "korean" => Language("ko"),
        "ru" | "rus" | "russian" => Language("ru"),
        "ar" | "ara" | "arabic" => Language("ar"),
        "tr" | "tur" | "turkish" => Language("tr"),
        "hi" | "hin" | "hindi" => Language("hi"),
        "nl" | "dut" | "nld" | "dutch" => Language("nl"),
        "pl" | "pol" | "polish" => Language("pl"),
        "dual" | "duali" | "multi" | "multiaudio" => Dual,
        "sub" | "subs" | "subbed" | "subtitulado" | "subtitulada" | "subtitled"
        | "vose" | "vos" => Subtitled,
        "4k" | "uhd" | "2160" | "2160p" => Resolution(2160),
        "fhd" | "1080" | "1080p" => Resolution(1080),
        "720" | "720p" => Resolution(720),
        "576" | "576p" | "480" | "480p" | "sd" => Resolution(480),
        "cam" | "hdcam" | "camrip" | "ts" | "hdts" | "tsrip" | "telesync" => Cam,
        "audio" | "rip" | "hd" => Filler,
        _ => return None,
    })
}

/// Bracketed tags: "(Lat)", "[4K]".
static TAG: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[(\[]([^()\[\]]{1,30})[)\]]").unwrap());
/// Release-style words that are unambiguous outside brackets too.
static BARE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)(?:^|[\s._|-])(2160p|1080p|720p|480p|4k|uhd|hdcam|camrip|hdts|telesync)(?:$|[\s._|-])")
        .unwrap()
});
static SPACES: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\s{2,}").unwrap());

impl Tags {
    fn of(v: &IptvVersion) -> Self {
        let mut tags = Self::parse(&v.name);
        if let Some(series) = v
            .series_name
            .as_deref()
        {
            let series = Self::parse(series);
            for lang in series
                .audio
                .languages
            {
                if !tags
                    .audio
                    .languages
                    .contains(&lang)
                {
                    tags.audio
                        .languages
                        .push(lang);
                }
            }
            tags.audio
                .dual |= series
                .audio
                .dual;
            tags.audio
                .subtitled |= series
                .audio
                .subtitled;
            tags.resolution = tags
                .resolution
                .or(series.resolution);
            tags.cam |= series.cam;
        }
        // The panel's media info beats a tag.
        if let Some(height) = v
            .width
            .and_then(|w| u32::try_from(w).ok())
            .and_then(crate::db::stream_group::resolution_class_for_width)
            .and_then(|class| {
                class
                    .trim_end_matches('p')
                    .parse()
                    .ok()
            })
        {
            tags.resolution = Some(height);
        }
        tags
    }

    fn parse(name: &str) -> Self {
        let mut audio = Audio::default();
        let mut resolution = None;
        let mut cam = false;
        let mut apply = |w: Word| match w {
            Word::Language(l) => {
                if !audio
                    .languages
                    .iter()
                    .any(|have| have == l)
                {
                    audio
                        .languages
                        .push(l.to_string());
                }
            }
            Word::Dual => audio.dual = true,
            Word::Subtitled => audio.subtitled = true,
            Word::Resolution(r) => resolution = resolution.max(Some(r)),
            Word::Cam => cam = true,
            Word::Filler => {}
        };

        let mut title = name.to_string();
        // A tag is taken out of the title only when every word of it is
        // recognised, so "(Director's Cut)" or "(2017)" stay.
        for m in TAG
            .captures_iter(name)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let tag = m[1]
                .trim()
                .to_lowercase();
            let words: Option<Vec<Word>> = match whole_tag_language(&tag) {
                Some(l) => Some(vec![Word::Language(l)]),
                None => tag
                    .split(|c: char| c.is_whitespace() || "-/_+,.&".contains(c))
                    .filter(|w| !w.is_empty())
                    .map(word)
                    .collect(),
            };
            let Some(words) = words.filter(|w| !w.is_empty()) else {
                continue;
            };
            words
                .into_iter()
                .for_each(&mut apply);
            let whole = m
                .get(0)
                .unwrap()
                .range();
            title.replace_range(whole, " ");
        }
        let bare: Vec<_> = BARE
            .captures_iter(&title)
            .map(|c| {
                c.get(1)
                    .unwrap()
            })
            .map(|m| {
                (
                    m.range(),
                    m.as_str()
                        .to_lowercase(),
                )
            })
            .collect();
        for (range, w) in bare
            .into_iter()
            .rev()
        {
            if let Some(w) = word(&w) {
                apply(w);
                title.replace_range(range, " ");
            }
        }
        let title = SPACES
            .replace_all(&title, " ")
            .trim_matches(|c: char| c.is_whitespace() || "-|._".contains(c))
            .to_string();
        Self {
            title: if title.is_empty() {
                name.trim()
                    .to_string()
            } else {
                title
            },
            audio,
            resolution,
            cam,
        }
    }

    /// The version's name, in the "title - quality - detail" form other
    /// add-ons' versions use, e.g. "Coco (2017) - 1080p - Spanish (Latin
    /// America), English".
    fn label(&self) -> String {
        let mut parts = vec![
            self.title
                .clone(),
        ];
        if let Some(r) = self.resolution {
            parts.push(format!("{r}p"));
        }
        let audio = self
            .audio
            .label();
        if !audio.is_empty() {
            parts.push(audio);
        }
        parts.join(" - ")
    }
}

impl Audio {
    fn label(&self) -> String {
        let mut parts: Vec<String> = self
            .languages
            .iter()
            .map(|l| language_name(l))
            .collect();
        if self.dual
            && self
                .languages
                .len()
                < 2
        {
            parts.push("Dual audio".to_string());
        }
        if self.subtitled {
            parts.push("Subtitled".to_string());
        }
        parts.join(", ")
    }
}

/// An English name for a BCP 47 tag: the regional Spanish and Portuguese
/// variants by hand, anything else from ISO 639.
fn language_name(tag: &str) -> String {
    static REGIONAL: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
        HashMap::from([
            ("es-419", "Spanish (Latin America)"),
            ("es-ES", "Spanish (Spain)"),
            ("pt-BR", "Portuguese (Brazil)"),
        ])
    });
    if let Some(name) = REGIONAL.get(tag) {
        return (*name).to_string();
    }
    let base = tag
        .split('-')
        .next()
        .unwrap_or(tag);
    isolang::Language::from_639_1(base)
        .map(|l| {
            l.to_name()
                .to_string()
        })
        .unwrap_or_else(|| tag.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn version(name: &str, added: Option<i64>) -> IptvVersion {
        IptvVersion::for_test(
            name,
            &format!("http://p/{name}/{added:?}"),
            added,
            None,
            None,
        )
    }

    fn url(stream: &crate::stream::StreamInfo) -> Option<&str> {
        match &stream.descriptor {
            crate::stream::StreamDescriptor::Http { url, .. } => Some(url),
            _ => None,
        }
    }

    fn names(streams: &[crate::stream::StreamInfo]) -> Vec<&str> {
        streams
            .iter()
            .filter_map(|s| {
                s.name
                    .as_deref()
            })
            .collect()
    }

    #[test]
    fn provider_tags_become_structured_fields() {
        let t = Tags::parse("Coco (Dual Lat) [4K] (2017)");
        assert_eq!(t.title, "Coco (2017)");
        assert_eq!(
            t.audio
                .languages,
            ["es-419"]
        );
        assert!(
            t.audio
                .dual
        );
        assert_eq!(t.resolution, Some(2160));
        assert!(!t.cam);

        let t = Tags::parse("Dune (Lat-Eng) 1080p");
        assert_eq!(t.title, "Dune");
        assert_eq!(
            t.audio
                .languages,
            ["es-419", "en"]
        );
        assert_eq!(t.resolution, Some(1080));

        // Unrecognised tags and the year stay in the title.
        let t = Tags::parse("Blade Runner (Director's Cut) (1982)");
        assert_eq!(t.title, "Blade Runner (Director's Cut) (1982)");
        assert_eq!(t.audio, Audio::default());
        assert_eq!(t.resolution, None);
    }

    #[test]
    fn cam_copies_are_recognised_by_name_only_where_unambiguous() {
        assert!(Tags::parse("Oppenheimer (CAM)").cam);
        assert!(Tags::parse("Oppenheimer [HDTS] (2023)").cam);
        assert!(Tags::parse("Oppenheimer 2023 HDCAM").cam);
        assert!(Tags::parse("Oppenheimer (Telesync)").cam);
        // A film called "Cam" is not a cam copy.
        assert!(!Tags::parse("Cam (2018)").cam);
    }

    #[test]
    fn labels_read_like_other_versions() {
        assert_eq!(
            Tags::parse("Coco (Dual) (2017)").label(),
            "Coco (2017) - Dual audio"
        );
        assert_eq!(
            Tags::parse("Coco (Lat) [1080p]").label(),
            "Coco - 1080p - Spanish (Latin America)"
        );
        assert_eq!(
            Tags::parse("Amélie (French) (Sub)").label(),
            "Amélie - French, Subtitled"
        );
    }

    #[test]
    fn an_episode_takes_the_series_tags_and_the_panel_width() {
        let ep = IptvVersion::for_test(
            "Friends - S01E01 - Pilot",
            "http://p/1",
            Some(1),
            Some(1920),
            Some("Friends (Lat)"),
        );
        let t = Tags::of(&ep);
        assert_eq!(t.title, "Friends - S01E01 - Pilot");
        assert_eq!(
            t.audio
                .languages,
            ["es-419"]
        );
        assert_eq!(t.resolution, Some(1080));
    }

    #[test]
    fn cam_copies_are_hidden_unless_the_filter_is_off() {
        let copies = || vec![version("Dune (CAM)", Some(1)), version("Dune", Some(2))];
        let on = VodVersions::from_cfg(&json!({}));
        assert_eq!(names(&on.apply(copies())), ["Dune"]);
        let off = VodVersions::from_cfg(&json!({ "vod_hide_cam": false }));
        assert_eq!(names(&off.apply(copies())), ["Dune (CAM)", "Dune"]);
    }

    #[test]
    fn copies_with_a_hidden_tag_are_left_out() {
        let v =
            VodVersions::from_cfg(&json!({ "vod_hide_tags": ["pl", "[ex-YU]", ""] }));
        let out = v.apply(vec![
            version("Titanic (1997) [PL]", Some(1)),
            version("Titanic (STR) [ex-YU]", Some(1)),
            version("Titanic (1997)", Some(1)),
            version("PL (1997) [PL 4K]", Some(1)),
        ]);
        assert_eq!(names(&out), ["Titanic (1997)", "PL (1997) [PL 4K]"]);

        let episode = |series| {
            IptvVersion::for_test("S01E01", "http://p/1", None, None, Some(series))
        };
        assert!(
            v.apply(vec![episode("Friends [PL]")])
                .is_empty()
        );
        assert_eq!(
            v.apply(vec![episode("Friends")])
                .len(),
            1
        );
    }

    #[test]
    fn without_tidying_every_copy_keeps_its_name_and_order() {
        let v = VodVersions::from_cfg(&json!({}));
        let out = v.apply(vec![
            version("Coco (Dual)", Some(1)),
            version("Coco (Dual)", Some(5)),
        ]);
        assert_eq!(names(&out), ["Coco (Dual)", "Coco (Dual)"]);
        assert_eq!(url(&out[0]), Some("http://p/Coco (Dual)/Some(1)"));
    }

    #[test]
    fn tidying_keeps_the_newest_copy_per_audio_and_resolution() {
        let v = VodVersions::from_cfg(&json!({ "vod_clean_versions": true }));
        let out = v.apply(vec![
            version("Coco (Lat)", Some(1)),
            version("Coco (Lat)", Some(9)),
            version("Coco [Latino]", Some(4)),
            version("Coco (Lat) [4K]", Some(2)),
        ]);
        assert_eq!(
            names(&out),
            [
                "Coco - 2160p - Spanish (Latin America)",
                "Coco - Spanish (Latin America)"
            ]
        );
        assert_eq!(url(&out[1]), Some("http://p/Coco (Lat)/Some(9)"));
    }

    #[test]
    fn tidying_ranks_by_audio_preference_then_resolution_then_newest() {
        let v = VodVersions::from_cfg(&json!({
            "vod_clean_versions": true,
            "vod_audio_languages": ["es-419", "es", "en"],
        }));
        let out = v.apply(vec![
            version("Coco (Eng) [4K]", Some(1)),
            version("Coco (Cast) [1080p]", Some(2)),
            version("Coco (Lat) [720p]", Some(3)),
            version("Coco (Ita) [4K]", Some(4)),
            version("Coco (Lat) [1080p]", Some(5)),
            version("Coco (Cast) [720p]", Some(6)),
        ]);
        assert_eq!(
            names(&out),
            [
                "Coco - 1080p - Spanish (Latin America)",
                "Coco - 720p - Spanish (Latin America)",
                "Coco - 1080p - Spanish (Spain)",
                "Coco - 720p - Spanish (Spain)",
                "Coco - 2160p - English",
                "Coco - 2160p - Italian",
            ]
        );
    }

    #[test]
    fn the_options_default_to_hiding_cam_copies_only() {
        assert_eq!(VodVersions::from_cfg(&json!({})), VodVersions::default());
        let options = VodVersions::options();
        let default = |id: &str| {
            options
                .iter()
                .find(|o| o.id == id)
                .and_then(|o| {
                    o.default
                        .clone()
                })
        };
        assert_eq!(default("vod_hide_cam"), Some(json!(true)));
        assert_eq!(default("vod_clean_versions"), Some(json!(false)));
        assert_eq!(default("vod_audio_languages"), None);
    }
}

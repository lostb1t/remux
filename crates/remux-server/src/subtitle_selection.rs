//! Select external subtitles for a particular video release. Keep this independent
//! of API responses so playback, subtitle downloads, and future item responses
//! use the same ordering and stream indexes.

use crate::addons::SubtitleInfo;

fn filename_stem(name: &str) -> &str {
    let basename = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name);
    basename
        .rsplit_once('.')
        .filter(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase()
                    .as_str(),
                "srt"
                    | "vtt"
                    | "ass"
                    | "ssa"
                    | "sub"
                    | "sup"
                    | "mkv"
                    | "mp4"
                    | "m4v"
                    | "avi"
                    | "mov"
                    | "ts"
                    | "m2ts"
                    | "wmv"
                    | "webm"
                    | "strm"
            )
        })
        .map_or(basename, |(stem, _)| stem)
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, strum_macros::Display, strum_macros::EnumString,
)]
#[strum(serialize_all = "PascalCase", ascii_case_insensitive)]
pub(crate) enum SubtitleMarker {
    Forced,
    Sdh,
    Hi,
}

pub(crate) fn has_subtitle_marker(name: Option<&str>, marker: SubtitleMarker) -> bool {
    name.is_some_and(|name| {
        name.split(|c: char| !c.is_alphanumeric())
            .any(|token| {
                token
                    .parse::<SubtitleMarker>()
                    .is_ok_and(|found| found == marker)
            })
    })
}

/// A subtitle's hearing-impaired flag from raw addon metadata (filename/title).
/// The bare token "hi" is ambiguous with the ISO 639-1 Hindi language code, so
/// it's only honored as a hearing-impaired marker when the subtitle itself
/// isn't tagged Hindi — otherwise a plain Hindi translation named
/// `Movie.hi.srt` gets mislabeled as hearing-impaired.
pub(crate) fn has_hi_marker(name: Option<&str>, lang: Option<&str>) -> bool {
    has_subtitle_marker(name, SubtitleMarker::Sdh)
        || (normalized_language(lang) != "hi"
            && has_subtitle_marker(name, SubtitleMarker::Hi))
}

fn subtitle_hint(sub: &SubtitleInfo) -> &str {
    if let Some(filename) = sub
        .filename
        .as_deref()
    {
        return filename;
    }
    match &sub.url {
        Some(crate::stream::StreamDescriptor::Http { url, .. }) => url.as_str(),
        Some(crate::stream::StreamDescriptor::Local(path)) => path
            .to_str()
            .unwrap_or(""),
        Some(crate::stream::StreamDescriptor::Opendal { path, .. }) => path.as_str(),
        _ => "",
    }
}

pub(crate) fn normalized_language(lang: Option<&str>) -> String {
    lang.and_then(remux_sdks::remux::lang_to_two_letter)
        .unwrap_or_else(|| {
            lang.unwrap_or("und")
                .trim()
                .to_ascii_lowercase()
        })
}

fn language(sub: &SubtitleInfo) -> String {
    normalized_language(
        sub.lang
            .as_deref(),
    )
}

/// How a provider subtitle's name relates to the video being played, best
/// first. Many subtitle addons send no usable name at all, so "can't tell"
/// ([`Self::Unknown`]) is common and ranks above a name that clearly belongs
/// to another release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ReleaseFit {
    /// Named for this release: the same file name, or the same release group
    /// with no conflicting source or edition.
    Match,
    /// The name says nothing either way (no release group, a random id, a
    /// language), so the addon's own order decides.
    Unknown,
    /// Named for another release of the same title (another group, source or
    /// edition), so probably out of sync.
    OtherRelease,
    /// Named for another episode: the wrong content, never a default.
    OtherEpisode,
}

/// The subtitle's name without its extension and trailing language and flag
/// tags (`Movie.WEB-DL-GRP.en.forced.srt` → `Movie.WEB-DL-GRP`), which the
/// release parser would otherwise read as the release group.
fn release_stem(name: &str) -> &str {
    let mut stem = filename_stem(name);
    while let Some((head, tag)) = stem.rsplit_once('.') {
        let tag_lower = tag.to_ascii_lowercase();
        let is_flag = matches!(
            tag_lower.as_str(),
            "forced" | "sdh" | "hi" | "cc" | "default"
        );
        if is_flag || remux_sdks::remux::lang_to_two_letter(&tag_lower).is_some() {
            stem = head;
        } else {
            break;
        }
    }
    stem
}

/// Whether two parsed values conflict: both present and different.
fn conflicts(a: Option<&str>, b: Option<&str>) -> bool {
    a.zip(b)
        .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
}

/// [`ReleaseFit`] of `sub` for the video named `source_filename`, from the
/// release parser (hunch) on both names.
pub(crate) fn release_fit(
    sub: &SubtitleInfo,
    source_filename: Option<&str>,
) -> ReleaseFit {
    let video = source_filename.map(ParsedVideo::new);
    release_fit_for(sub, video.as_ref())
}

/// A video's file name with its parse, made once per source and compared with
/// every subtitle.
struct ParsedVideo<'a> {
    stem: &'a str,
    parsed: hunch::HunchResult,
}

impl<'a> ParsedVideo<'a> {
    fn new(filename: &'a str) -> Self {
        let stem = filename_stem(filename);
        Self {
            stem,
            parsed: hunch::hunch(stem),
        }
    }
}

fn release_fit_for(sub: &SubtitleInfo, video: Option<&ParsedVideo>) -> ReleaseFit {
    let (Some(subtitle), Some(video)) = (
        sub.filename
            .as_deref(),
        video,
    ) else {
        return ReleaseFit::Unknown;
    };
    if filename_stem(subtitle).eq_ignore_ascii_case(video.stem) {
        return ReleaseFit::Match;
    }
    // In a provider's release name a slash is no folder ("S01E02.720p/1080p"),
    // and what is before it may name the episode.
    let provider_name =
        matches!(sub.url, Some(crate::stream::StreamDescriptor::Http { .. }))
            .then(|| subtitle.replace(['/', '\\'], " "));
    let subtitle = provider_name
        .as_deref()
        .unwrap_or(subtitle);
    // The video's own name, with or without language and flag tags
    // (`Movie.WEB-DL.en.srt` for `Movie.WEB-DL.mkv`), also without a group.
    let stem = release_stem(subtitle);
    if !stem.is_empty()
        && (stem.eq_ignore_ascii_case(video.stem)
            || filename_stem(subtitle).eq_ignore_ascii_case(video.stem))
    {
        return ReleaseFit::Match;
    }
    release_fit_parsed(&hunch::hunch(stem), &video.parsed)
}

fn release_fit_parsed(
    subtitle: &hunch::HunchResult,
    video: &hunch::HunchResult,
) -> ReleaseFit {
    let other_episode = subtitle
        .episode()
        .zip(video.episode())
        .is_some_and(|(a, b)| a != b)
        || subtitle
            .season()
            .zip(video.season())
            .is_some_and(|(a, b)| a != b);
    if other_episode {
        return ReleaseFit::OtherEpisode;
    }
    if conflicts(subtitle.release_group(), video.release_group())
        || conflicts(subtitle.source(), video.source())
        || conflicts(subtitle.edition(), video.edition())
    {
        return ReleaseFit::OtherRelease;
    }
    let same_group = subtitle
        .release_group()
        .zip(video.release_group())
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
    if !same_group {
        return ReleaseFit::Unknown;
    }
    // Same group: a different cut (Extended, IMAX) is a different timeline.
    let same_edition = match (subtitle.edition(), video.edition()) {
        (None, None) => true,
        (a, b) => !conflicts(a, b) && a.is_some() && b.is_some(),
    };
    if same_edition {
        ReleaseFit::Match
    } else {
        ReleaseFit::OtherRelease
    }
}

/// A subtitle file sitting next to the library file: on the server's own disk,
/// or on a WebDAV share the library is indexed from (an opendal addon's sidecar). Someone put it there for this video, so it
/// outranks anything a provider offers; no release-name guessing is needed.
///
/// The local addon returns every sidecar indexed for the episode or movie, so
/// a sidecar only gets the boost when it belongs to the video being played:
/// the video's name followed by language/flag suffixes only
/// (`Movie.WEB-DL.mkv` owns `Movie.WEB-DL.en.forced.srt`, not
/// `Movie.BluRay.en.srt`). With no source filename there is nothing to tell
/// them apart, so every sidecar counts.
pub(crate) fn is_local_sidecar(
    sub: &SubtitleInfo,
    source_filename: Option<&str>,
) -> bool {
    if !matches!(
        sub.url,
        Some(
            crate::stream::StreamDescriptor::Local(_)
                | crate::stream::StreamDescriptor::Opendal { .. }
        )
    ) {
        return false;
    }
    let Some(video) = source_filename else {
        return true;
    };
    let subtitle = filename_stem(subtitle_hint(sub));
    let video = filename_stem(video);
    if video.is_empty()
        || subtitle.len() < video.len()
        || !subtitle.is_char_boundary(video.len())
    {
        return false;
    }
    let (head, tail) = subtitle.split_at(video.len());
    head.eq_ignore_ascii_case(video)
        && tail
            .strip_prefix('.')
            .map_or(tail.is_empty(), |suffix| {
                suffix
                    .split('.')
                    .all(is_sidecar_suffix_token)
            })
}

/// A language code (`en`, `eng`, `pt-BR`) or a subtitle flag.
fn is_sidecar_suffix_token(token: &str) -> bool {
    matches!(
        token
            .to_ascii_lowercase()
            .as_str(),
        "forced" | "hi" | "sdh" | "cc" | "default"
    ) || (!token.is_empty()
        && token
            .split(['-', '_'])
            .all(|part| {
                (2..=4).contains(&part.len())
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphabetic())
            }))
}

/// Ranks candidates release-aware and by language preference, without
/// deduping to one-per-language. `select_external_subtitles` reduces this to
/// its public one-per-language contract; kept separate so tests can inspect
/// full ranking order.
fn ranked_external_subtitles<'a>(
    subs: &'a [SubtitleInfo],
    preferred_languages: &[String],
    source_filename: Option<&str>,
) -> Vec<&'a SubtitleInfo> {
    let preferred: Vec<String> = preferred_languages
        .iter()
        .map(|lang| normalized_language(Some(lang)))
        .collect();
    let video = source_filename.map(ParsedVideo::new);
    let mut candidates: Vec<_> = subs
        .iter()
        .enumerate()
        .filter_map(|(position, sub)| {
            let lang = language(sub);
            let rank = preferred
                .iter()
                .position(|preferred| preferred == &lang);
            let local = is_local_sidecar(sub, source_filename);
            // The language preference only narrows what providers offer. A
            // subtitle file the user put next to the video is always listed,
            // as Jellyfin does: `Movie.srt` has no language to match.
            if !preferred.is_empty() && rank.is_none() && !local {
                return None;
            }
            Some((
                sub,
                lang,
                rank.unwrap_or(usize::MAX),
                local,
                release_fit_for(sub, video.as_ref()),
                position,
            ))
        })
        .collect();

    // Ties keep the input order: addons are queried in order and each ranks
    // its own results for the file name and size it was sent, so that order
    // is the best guess for subtitles whose names tell nothing.
    candidates.sort_by(
        |(a, lang_a, rank_a, local_a, fit_a, pos_a),
         (b, lang_b, rank_b, local_b, fit_b, pos_b)| {
            rank_a
                .cmp(rank_b)
                .then_with(|| lang_a.cmp(lang_b))
                .then_with(|| local_b.cmp(local_a))
                .then_with(|| fit_a.cmp(fit_b))
                .then_with(|| {
                    a.is_forced
                        .cmp(&b.is_forced)
                })
                .then_with(|| {
                    a.is_hi
                        .cmp(&b.is_hi)
                })
                .then_with(|| {
                    a.ai_translated
                        .unwrap_or(false)
                        .cmp(
                            &b.ai_translated
                                .unwrap_or(false),
                        )
                })
                .then_with(|| {
                    b.from_trusted
                        .unwrap_or(false)
                        .cmp(
                            &a.from_trusted
                                .unwrap_or(false),
                        )
                })
                .then_with(|| pos_a.cmp(pos_b))
        },
    );

    candidates
        .into_iter()
        .map(|(sub, ..)| sub)
        .collect()
}

/// Returns the top `max_per_language` release-aware subtitle choices for each
/// language (in rank order). Pass `1` for the pre-existing "one stable choice
/// per language" behavior.
pub(crate) fn select_external_subtitles<'a>(
    subs: &'a [SubtitleInfo],
    preferred_languages: &[String],
    source_filename: Option<&str>,
    max_per_language: usize,
) -> Vec<&'a SubtitleInfo> {
    let mut counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    ranked_external_subtitles(subs, preferred_languages, source_filename)
        .into_iter()
        .filter(|sub| {
            let count = counts
                .entry(language(sub))
                .or_insert(0);
            if *count < max_per_language {
                *count += 1;
                true
            } else {
                false
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(id: &str, filename: &str, language: &str) -> SubtitleInfo {
        SubtitleInfo {
            id: id.into(),
            url: None,
            lang: Some(language.into()),
            is_forced: false,
            is_hi: false,
            filename: Some(filename.into()),
            from_trusted: None,
            ai_translated: None,
        }
    }

    #[test]
    fn local_sidecar_without_language_survives_a_language_preference() {
        let local = |id: &str, filename: &str, lang: Option<&str>| {
            let mut s = sub(id, filename, "");
            s.lang = lang.map(Into::into);
            s.url = Some(crate::stream::StreamDescriptor::Local(
                format!("/library/{filename}").into(),
            ));
            s
        };
        let subs = [
            local("plain", "Movie.srt", None),
            local("french", "Movie.fr.srt", Some("fr")),
            local("other", "Another.srt", None),
            sub("provider", "Movie.de.srt", "ger"),
        ];
        let ids = |selected: Vec<&SubtitleInfo>| {
            selected
                .iter()
                .map(|s| {
                    s.id.clone()
                })
                .collect::<Vec<_>>()
        };
        // Local files of this video stay; other videos' files and providers
        // outside the preferred languages go.
        assert_eq!(
            ids(select_external_subtitles(
                &subs,
                &["en".into()],
                Some("Movie.strm"),
                1
            )),
            vec!["french", "plain"],
        );
    }

    #[test]
    fn sidecar_on_a_remote_share_survives_a_language_preference_like_a_local_one() {
        let remote = |id: &str, filename: &str, lang: Option<&str>| {
            let mut s = sub(id, filename, "");
            s.lang = lang.map(Into::into);
            s.url = Some(crate::stream::StreamDescriptor::Opendal {
                addon_id: uuid::Uuid::nil(),
                path: format!("/movies/{filename}"),
            });
            s
        };
        let video = "1917.2019.UHD.BluRay.2160p.REMUX-FraMeSToR.strm";
        let subs = [
            remote(
                "plain",
                "1917.2019.UHD.BluRay.2160p.REMUX-FraMeSToR.srt",
                None,
            ),
            remote(
                "portuguese",
                "1917.2019.UHD.BluRay.2160p.REMUX-FraMeSToR.pt.srt",
                Some("pt"),
            ),
            remote("other", "Another.Film.srt", None),
        ];
        let selected = select_external_subtitles(&subs, &["en".into()], Some(video), 1);
        assert_eq!(
            selected
                .iter()
                .map(|s| s
                    .id
                    .as_str())
                .collect::<Vec<_>>(),
            vec!["portuguese", "plain"],
            "the video's own subtitle files stay, another video's go"
        );
    }

    #[test]
    fn matching_release_discards_other_releases_and_prefers_human_trusted() {
        let mut trusted = sub("trusted", "MOVIE.2026.1080p.WEB-DL.SRT", "eng");
        trusted.from_trusted = Some(true);
        let mut ai = sub("ai", "Movie.2026.1080p.WEB-DL.srt", "eng");
        ai.ai_translated = Some(true);
        let other = sub("other", "Movie.2026.1080p.BluRay.srt", "eng");
        let subs = [other, ai, trusted];
        let selected = select_external_subtitles(
            &subs,
            &["en".into()],
            Some("Movie.2026.1080p.WEB-DL.mkv"),
            1,
        );
        assert_eq!(
            selected
                .iter()
                .map(|s| s
                    .id
                    .as_str())
                .collect::<Vec<_>>(),
            vec!["trusted"]
        );
    }

    #[test]
    fn without_a_release_match_the_addon_order_decides() {
        let subs = [
            sub("b", "Movie.2026.WEBRip.srt", "eng"),
            sub("a", "Movie.2026.WEBRip.srt", "eng"),
            sub("c", "Movie.2026.TELESYNC.srt", "eng"),
        ];
        let selected =
            select_external_subtitles(&subs, &[], Some("Movie.2026.BluRay.mkv"), 1);
        assert_eq!(
            selected
                .iter()
                .map(|s| s
                    .id
                    .as_str())
                .collect::<Vec<_>>(),
            vec!["b"]
        );
    }

    #[test]
    fn regular_subtitle_wins_when_no_other_variant_matches() {
        let regular = sub("regular", "Movie.2026.1080p.WEB-DL.srt", "eng");
        let mut forced = sub("forced", "Movie.2026.1080p.WEB-DL.en.forced.srt", "eng");
        forced.is_forced = true;
        let mut sdh = sub("sdh", "Movie.2026.1080p.WEB-DL (SDH).srt", "eng");
        sdh.is_hi = true;
        let subs = [regular, forced, sdh];
        let selected = select_external_subtitles(
            &subs,
            &[],
            Some("Movie.2026.1080p.WEB-DL.mkv"),
            1,
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "regular");
    }

    #[test]
    fn max_per_language_above_one_returns_multiple_ranked_candidates() {
        let regular = sub("regular", "Movie.2026.1080p.WEB-DL.srt", "eng");
        let mut forced = sub("forced", "Movie.2026.1080p.WEB-DL.en.forced.srt", "eng");
        forced.is_forced = true;
        let dutch = sub("dutch", "Movie.2026.1080p.WEB-DL.srt", "dut");
        let subs = [regular, forced, dutch];
        let selected = select_external_subtitles(
            &subs,
            &[],
            Some("Movie.2026.1080p.WEB-DL.mkv"),
            2,
        );
        // Two English candidates (regular ranks first) plus the one Dutch —
        // Dutch never had a second candidate to add, so it's still just one.
        assert_eq!(
            selected
                .iter()
                .map(|s| s
                    .id
                    .as_str())
                .collect::<Vec<_>>(),
            vec!["regular", "forced", "dutch"]
        );
    }

    #[test]
    fn the_same_file_name_matches_regardless_of_extension_and_case() {
        let subtitle = sub("title", "movie.2026.SRT", "eng");
        assert_eq!(
            release_fit(&subtitle, Some("Movie.2026.mkv")),
            ReleaseFit::Match
        );
        // Without a release group the parser can't tell, so it is no match.
        let punctuation = sub("punctuation", "Movie.2026.WEBDL.srt", "eng");
        assert_eq!(
            release_fit(&punctuation, Some("Movie.2026.WEB-DL.mkv")),
            ReleaseFit::Unknown
        );
    }

    #[test]
    fn the_release_parser_matches_group_source_and_edition() {
        let fit = |subtitle: &str, video: &str| {
            release_fit(&sub("s", subtitle, "eng"), Some(video))
        };
        let video = "Movie.2026.1080p.AMZN.WEB-DL.DDP5.1.H.264-FLUX.mkv";
        for same in [
            "Movie.2026.1080p.AMZN.WEB-DL.DDP5.1.H.264-FLUX.en.srt",
            "Movie.2026.2160p.WEBRip.x265-FLUX.eng.forced.srt",
            "movie_2026_720p_web-dl-flux.srt",
        ] {
            assert_eq!(fit(same, video), ReleaseFit::Match, "{same}");
        }
        for other in [
            "Movie.2026.1080p.WEB-DL.H.264-NTb.srt",
            "Movie.2026.1080p.BluRay.x264-FLUX.srt",
            "Movie.2026.1080p.BluRay.srt",
        ] {
            assert_eq!(fit(other, video), ReleaseFit::OtherRelease, "{other}");
        }
        assert_eq!(
            fit(
                "Movie.2026.Extended.1080p.BluRay.x264-SPARKS.srt",
                "Movie.2026.1080p.BluRay.x264-SPARKS.mkv"
            ),
            ReleaseFit::OtherRelease,
            "another cut of the same group"
        );
        for unknown in ["English", "12345678.srt", "subtitles.srt", "Movie.2026.srt"] {
            assert_eq!(fit(unknown, video), ReleaseFit::Unknown, "{unknown}");
        }
        assert_eq!(
            release_fit(&sub("s", "x.srt", "eng"), None),
            ReleaseFit::Unknown
        );
    }

    #[test]
    fn the_video_name_with_language_tags_matches_without_a_group() {
        let video = Some("Movie.2026.1080p.WEB-DL.mkv");
        for name in [
            "Movie.2026.1080p.WEB-DL.en.srt",
            "Movie.2026.1080p.WEB-DL.eng.forced.srt",
        ] {
            assert_eq!(
                release_fit(&sub("s", name, "eng"), video),
                ReleaseFit::Match,
                "{name}"
            );
        }
    }

    #[test]
    fn a_conflicting_edition_is_another_release_even_without_a_group() {
        assert_eq!(
            release_fit(
                &sub("s", "Movie.2026.Extended.1080p.BluRay.srt", "eng"),
                Some("Movie.2026.IMAX.1080p.BluRay.mkv")
            ),
            ReleaseFit::OtherRelease
        );
    }

    #[test]
    fn a_subtitle_for_another_episode_is_its_own_tier() {
        let video = Some("Show.S01E04.2160p.WEB-DL.IMAX.AV1-POOTLED.mkv");
        for other in [
            "Show.S01E05.2160p.WEB-DL.IMAX.AV1-POOTLED.srt",
            "Show.S02E04.1080p.WEB-DL-POOTLED.en.srt",
        ] {
            assert_eq!(
                release_fit(&sub("s", other, "eng"), video),
                ReleaseFit::OtherEpisode,
                "{other}"
            );
        }
        assert_eq!(
            release_fit(
                &sub(
                    "s",
                    "Show.S01E04.1080p.WEB-DL.AV1-POOTLED.IMAX.tr.srt",
                    "tur"
                ),
                video
            ),
            ReleaseFit::Match
        );
    }

    #[test]
    fn names_that_tell_nothing_rank_between_a_match_and_another_release() {
        let video = Some("Movie.2026.1080p.WEB-DL.AV1-GROUP.mkv");
        let subs = [
            sub("other", "Movie.2026.1080p.BluRay.x264-SPARKS.srt", "eng"),
            sub("first", "4821733.srt", "eng"),
            sub("match", "Movie.2026.1080p.WEB-DL.AV1-GROUP.en.srt", "eng"),
            sub("second", "English", "eng"),
        ];
        let ranked: Vec<_> = ranked_external_subtitles(&subs, &[], video)
            .iter()
            .map(|s| {
                s.id.as_str()
            })
            .collect();
        assert_eq!(ranked, vec!["match", "first", "second", "other"]);
    }

    #[test]
    fn local_sidecar_outranks_provider_subtitles_even_with_a_release_match() {
        let mut local = sub("local", "Movie.2026.1080p.WEB-DL.en.srt", "eng");
        local.url = Some(crate::stream::StreamDescriptor::Local(
            "/media/Movie.2026.1080p.WEB-DL.en.srt".into(),
        ));
        let mut exact = sub("exact", "Movie.2026.1080p.WEB-DL.srt", "eng");
        exact.from_trusted = Some(true);
        let mut other_lang = sub("other_lang", "Movie.2026.1080p.WEB-DL.srt", "fra");
        other_lang.from_trusted = Some(true);
        let subs = [exact, other_lang, local];
        let ranked =
            ranked_external_subtitles(&subs, &[], Some("Movie.2026.1080p.WEB-DL.mkv"));
        let ids: Vec<_> = ranked
            .iter()
            .map(|s| {
                s.id.as_str()
            })
            .collect();
        // Within a language the sidecar goes first; languages stay ordered.
        assert_eq!(ids, vec!["local", "exact", "other_lang"]);
    }

    #[test]
    fn a_sidecar_of_another_release_does_not_outrank_an_exact_provider_match() {
        let mut bluray = sub("bluray", "Movie.2026.1080p.BluRay.en.srt", "eng");
        bluray.url = Some(crate::stream::StreamDescriptor::Local(
            "/media/Movie.2026.1080p.BluRay.en.srt".into(),
        ));
        let mut exact = sub("exact", "Movie.2026.1080p.WEB-DL.srt", "eng");
        exact.from_trusted = Some(true);
        let subs = [bluray, exact];
        let chosen = select_external_subtitles(
            &subs,
            &[],
            Some("Movie.2026.1080p.WEB-DL.mkv"),
            1,
        );
        assert_eq!(chosen[0].id, "exact");
    }

    #[test]
    fn sidecar_ownership_allows_only_language_and_flag_suffixes() {
        let local = |name: &str| {
            let mut s = sub("local", name, "eng");
            s.url = Some(crate::stream::StreamDescriptor::Local(
                format!("/media/{name}").into(),
            ));
            s
        };
        let video = Some("Show.S01E01.WEB-DL.mkv");
        for owned in [
            "Show.S01E01.WEB-DL.srt",
            "Show.S01E01.WEB-DL.en.srt",
            "Show.S01E01.WEB-DL.eng.forced.srt",
            "Show.S01E01.WEB-DL.pt-BR.sdh.srt",
            "show.s01e01.web-dl.EN.srt",
        ] {
            assert!(is_local_sidecar(&local(owned), video), "{owned}");
        }
        for foreign in [
            "Show.S01E01.BluRay.en.srt",
            "Show.S01E01.WEB-DL.REPACK.en.srt",
            "Show.S01E01.WEB-DL-extra.en.srt",
            "Show.S01E02.WEB-DL.en.srt",
        ] {
            assert!(!is_local_sidecar(&local(foreign), video), "{foreign}");
        }
        // No source filename: nothing to compare, so every sidecar counts.
        assert!(is_local_sidecar(&local("Anything.en.srt"), None));
        // Providers never get the sidecar boost.
        assert!(!is_local_sidecar(
            &sub("p", "Show.S01E01.WEB-DL.en.srt", "eng"),
            video
        ));
    }

    #[test]
    fn language_and_flag_tags_are_not_read_as_the_release_group() {
        let video = Some("Movie.2026.1080p.WEB-DL.AV1-GROUP.mkv");
        for name in [
            "Movie.2026.1080p.WEB-DL.AV1-GROUP.tr.srt",
            "Movie.2026.1080p.WEB-DL.AV1-GROUP.tur.sdh.srt",
            "Movie.2026.1080p.WEB-DL.AV1-GROUP.forced.tr.srt",
        ] {
            assert_eq!(
                release_fit(&sub("s", name, "tur"), video),
                ReleaseFit::Match,
                "{name}"
            );
        }
    }

    #[test]
    fn stremio_release_metadata_deserializes() {
        let sub: remux_sdks::stremio::Subtitle = serde_json::from_str(
            r#"{"id":"42","url":"https://example.test/sub.vtt","lang":"eng","subtitleFileName":"Movie.2026.en.srt","from_trusted":true,"ai_translated":false}"#,
        )
        .unwrap();
        assert_eq!(
            sub.subtitle_file_name
                .as_deref(),
            Some("Movie.2026.en.srt")
        );
        assert_eq!(sub.from_trusted, Some(true));
        assert_eq!(sub.ai_translated, Some(false));
    }

    #[test]
    fn a_slash_in_a_providers_release_name_keeps_the_episode() {
        let mut other = sub("a", "Show.S01E02.720p/1080p.WEB-DL.H.264-GRP", "eng");
        other.url = Some(crate::stream::StreamDescriptor::http("http://x/1"));
        assert_eq!(
            release_fit(&other, Some("Show.S01E01.1080p.WEB-DL.H.264-GRP.mkv")),
            ReleaseFit::OtherEpisode
        );
    }
}

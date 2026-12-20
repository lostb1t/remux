//! Metadata a media file carries itself: its container's format tags and its
//! embedded cover art.

use std::collections::HashMap;

use chrono::{Datelike, NaiveDate};

use super::{LocalMeta, nfo};

/// The value of the first of `keys` the tags hold, matched case-insensitively
/// (MKV writes `TITLE`, MP4 `title`).
fn tag<'a>(tags: &'a HashMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| {
            tags.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v.trim())
                .filter(|v| !v.is_empty())
        })
}

/// A date tag: `YYYY-MM-DD` (with anything after it), or a bare year.
fn date(text: &str) -> Option<NaiveDate> {
    nfo::parse_date(text)
        .or_else(|| {
            text.trim()
                .parse::<i32>()
                .ok()
                .and_then(|y| NaiveDate::from_ymd_opt(y, 1, 1))
        })
        .filter(|d| d.year() > 1800)
}

/// A release or file name (`Formula.1.2026x78.R14.SpanishGP…`), which some
/// tools write into the title tag; the file name says it better.
fn is_release_name(text: &str) -> bool {
    !text.contains(' ')
        && text
            .matches(['.', '_'])
            .count()
            >= 2
}

/// Metadata from a file's format tags. An episode's `show` tag becomes its
/// series title.
pub fn from_tags(tags: &HashMap<String, String>, is_episode: bool) -> LocalMeta {
    let mut genres: Vec<String> = Vec::new();
    for genre in tag(tags, &["genre"])
        .into_iter()
        .flat_map(|g| g.split([';', '/']))
        .map(str::trim)
        .filter(|g| !g.is_empty())
    {
        if !genres
            .iter()
            .any(|g| g.eq_ignore_ascii_case(genre))
        {
            genres.push(genre.to_string());
        }
    }
    let series = tag(tags, &["show"])
        .filter(|_| is_episode)
        .map(|show| {
            Box::new(LocalMeta {
                title: Some(show.to_string()),
                ..Default::default()
            })
        });
    LocalMeta {
        title: tag(tags, &["title"])
            .filter(|t| !is_release_name(t))
            .map(str::to_string),
        overview: tag(tags, &["synopsis", "description", "summary", "comment"])
            .map(str::to_string),
        premiered: tag(tags, &["date_released", "date", "date_recorded"])
            .and_then(date),
        genres,
        series,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn reads_mkv_and_mp4_tag_spellings() {
        let mkv = from_tags(
            &tags(&[
                ("TITLE", "Monaco GP"),
                ("DESCRIPTION", "short"),
                ("SYNOPSIS", "Race day"),
                ("DATE_RECORDED", "2026-06-07"),
                ("GENRE", "Motorsport; Formula 1"),
                ("ENCODER", "Lavf61.7.103"),
            ]),
            false,
        );
        assert_eq!(
            mkv.title
                .as_deref(),
            Some("Monaco GP")
        );
        assert_eq!(
            mkv.overview
                .as_deref(),
            Some("Race day"),
            "synopsis beats description"
        );
        assert_eq!(mkv.premiered, NaiveDate::from_ymd_opt(2026, 6, 7));
        assert_eq!(mkv.genres, vec!["Motorsport", "Formula 1"]);
        assert!(
            mkv.series
                .is_none()
        );

        let mp4 = from_tags(
            &tags(&[
                ("title", "Qualifying"),
                ("show", "Formula 1"),
                ("date", "2026"),
                ("creation_time", "2026-06-08T10:00:00.000000Z"),
            ]),
            true,
        );
        assert_eq!(mp4.premiered, NaiveDate::from_ymd_opt(2026, 1, 1));
        assert_eq!(
            mp4.series
                .and_then(|s| s.title)
                .as_deref(),
            Some("Formula 1")
        );
    }

    #[test]
    fn a_release_name_in_the_title_tag_is_ignored() {
        let meta = from_tags(
            &tags(&[(
                "title",
                "Formula.1.2026x78.R14.SpanishGP.Qualifying.F1TV.4K.HLG.2160p.SS",
            )]),
            true,
        );
        assert_eq!(meta.title, None);
        let meta = from_tags(&tags(&[("title", "Dr. Who & Mr. Smith")]), false);
        assert_eq!(
            meta.title
                .as_deref(),
            Some("Dr. Who & Mr. Smith")
        );
    }

    #[test]
    fn a_file_with_only_muxer_tags_says_nothing() {
        let meta = from_tags(
            &tags(&[
                ("ENCODER", "Lavf61.7.103"),
                ("creation_time", "2026-06-08T10:00:00.000000Z"),
                ("title", "  "),
            ]),
            true,
        );
        assert!(meta.is_empty());
    }
}

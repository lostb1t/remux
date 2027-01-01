//! The tags inside music files, read with ffprobe when a library is scanned.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::has_words;

/// What a song's tags say, as stored in `opendal_files.tags`.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct SongTags {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) track: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) disc: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artist: Option<String>,
    // Not shown yet. Stored now, so that showing them won't need every file read again.
    #[serde(skip_serializing_if = "Option::is_none")]
    album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    album_artist: Option<String>,
}

impl SongTags {
    /// `tags` as ffprobe names them, with keys in lower case.
    pub(super) fn from_ffprobe(tags: &HashMap<String, String>) -> Self {
        let text = |key: &str| {
            tags.get(key)
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        // `3` or `3/12`. Like in Jellyfin, 0 means that there is no number.
        let number = |key: &str| {
            tags.get(key)?
                .split('/')
                .next()?
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
        };
        Self {
            title: text("title"),
            track: number("track"),
            disc: number("disc"),
            artist: text("artist"),
            album: text("album"),
            album_artist: text("album_artist"),
        }
    }

    /// The title to show for a song that its file name calls `name`.
    pub(super) fn title_or(&self, name: &str) -> String {
        let Some(title) = &self.title else {
            return name.to_string();
        };
        // On a compilation, `name` starts with the performer (see `parse_song`), who is
        // shown nowhere else.
        let Some((by, _)) = name.split_once(" - ") else {
            return title.clone();
        };
        let is_performer = match &self.artist {
            Some(artist) => has_words(artist, by) || has_words(by, artist),
            None => !has_words(title, by),
        };
        if is_performer && !title.starts_with(&format!("{by} - ")) {
            format!("{by} - {title}")
        } else {
            title.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(pairs: &[(&str, &str)]) -> SongTags {
        SongTags::from_ffprobe(
            &pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn numbers_are_read_with_and_without_a_total() {
        let numbers = |track, disc| {
            let t = tags(&[("track", track), ("disc", disc)]);
            (t.track, t.disc)
        };
        assert_eq!(numbers("3", "2"), (Some(3), Some(2)));
        assert_eq!(numbers("03/12", "1/2"), (Some(3), Some(1)));
        assert_eq!(numbers("0", "0/0"), (None, None));
        assert_eq!(numbers("A1", ""), (None, None));
    }

    #[test]
    fn the_title_tag_wins_over_the_name() {
        let title = |pairs: &[(&str, &str)], name| tags(pairs).title_or(name);
        assert_eq!(title(&[], "Night Ferry"), "Night Ferry");
        assert_eq!(title(&[("title", "  ")], "Night Ferry"), "Night Ferry");
        assert_eq!(
            title(&[("title", "Night Ferry (Live)")], "night_ferry"),
            "Night Ferry (Live)"
        );
        // The performer on a compilation stays.
        let by = ("artist", "Paper Lanterns");
        for (tag, name, shown) in [
            (
                "Night Ferry",
                "Paper Lanterns - night_ferry",
                "Paper Lanterns - Night Ferry",
            ),
            (
                "Paper Lanterns' Ferry",
                "Paper Lanterns - Ferry",
                "Paper Lanterns - Paper Lanterns' Ferry",
            ),
            (
                "Paper Lanterns - Ferry",
                "Paper Lanterns - Ferry",
                "Paper Lanterns - Ferry",
            ),
            (
                "Night Ferry",
                "Paper Lanterns feat. Marlow - Night Ferry",
                "Paper Lanterns feat. Marlow - Night Ferry",
            ),
            // Not a performer.
            ("Night Ferry", "Night Ferry - Live", "Night Ferry"),
        ] {
            assert_eq!(title(&[("title", tag), by], name), shown);
        }
        // Without an artist in the tags, the name decides.
        let song = [("title", "Night Ferry")];
        assert_eq!(title(&song, "Marlow - Night Ferry"), "Marlow - Night Ferry");
        assert_eq!(title(&song, "Night Ferry - Live"), "Night Ferry");
    }
}

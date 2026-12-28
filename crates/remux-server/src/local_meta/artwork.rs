//! Which image files next to a movie or show are its artwork, by Jellyfin's
//! naming. Names compare case-insensitively; the first candidate found for an
//! image kind wins.
//!
//! Remux has no slot for banners, disc art, clear art or theme music, so those
//! names are not looked for.

use crate::db::ImageKind;

/// Picture extensions read, in the order they are tried.
pub const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];

pub fn is_image_ext(ext: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&ext)
}

/// What the artwork belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtLevel {
    Movie,
    Series,
    Season(i64),
    Episode,
}

/// Folders a level's artwork can live in, operator-relative.
#[derive(Debug, Clone, Copy)]
pub struct ArtDirs<'a> {
    /// The movie's or episode's own folder.
    pub file_dir: &'a str,
    pub series_dir: Option<&'a str>,
    /// The season folder, when episodes sit in one below the series folder.
    pub season_dir: Option<&'a str>,
}

/// One place an image may be: `{dir}/{base}.{ext}` for any image extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtCandidate {
    pub kind: ImageKind,
    pub dir: String,
    pub base: String,
}

const MOVIE_ART: &[(ImageKind, &[&str])] = &[
    (
        ImageKind::Primary,
        &["poster", "folder", "cover", "default", "movie"],
    ),
    (
        ImageKind::Backdrop,
        &["fanart", "backdrop", "background", "art"],
    ),
    (ImageKind::Logo, &["logo", "clearlogo"]),
    (ImageKind::Thumb, &["landscape", "thumb"]),
];

const SERIES_ART: &[(ImageKind, &[&str])] = &[
    (
        ImageKind::Primary,
        &["poster", "folder", "cover", "default", "show"],
    ),
    (
        ImageKind::Backdrop,
        &["fanart", "backdrop", "background", "art"],
    ),
    (ImageKind::Logo, &["logo", "clearlogo"]),
    (ImageKind::Thumb, &["landscape", "thumb"]),
];

/// Artwork inside a season folder.
const SEASON_FOLDER_ART: &[(ImageKind, &[&str])] = &[
    (
        ImageKind::Primary,
        &["poster", "folder", "cover", "default"],
    ),
    (ImageKind::Backdrop, &["fanart", "backdrop", "background"]),
];

/// Artwork named after a season (`season01-poster`) in the series folder.
const SEASON_NAMED_ART: &[(ImageKind, &str)] = &[
    (ImageKind::Primary, "poster"),
    (ImageKind::Backdrop, "fanart"),
    (ImageKind::Thumb, "landscape"),
];

/// Where the artwork of `level` may be, best first. `stem` is the video file
/// name without its extension (unused for series and seasons).
pub fn candidates(level: ArtLevel, stem: &str, dirs: ArtDirs<'_>) -> Vec<ArtCandidate> {
    let mut out = Vec::new();
    let mut add = |kind: ImageKind, dir: &str, base: String| {
        out.push(ArtCandidate {
            kind,
            dir: dir.to_string(),
            base,
        })
    };

    match level {
        ArtLevel::Movie => {
            for (kind, names) in MOVIE_ART {
                for name in *names {
                    add(*kind, dirs.file_dir, format!("{stem}-{name}"));
                }
                for name in *names {
                    add(*kind, dirs.file_dir, name.to_string());
                }
            }
        }
        ArtLevel::Series => {
            if let Some(dir) = dirs.series_dir {
                for (kind, names) in SERIES_ART {
                    for name in *names {
                        add(*kind, dir, name.to_string());
                    }
                }
            }
        }
        ArtLevel::Season(number) => {
            if let Some(dir) = dirs.series_dir {
                for (kind, suffix) in SEASON_NAMED_ART {
                    for season in season_names(number) {
                        add(*kind, dir, format!("{season}-{suffix}"));
                    }
                }
            }
            if let Some(dir) = dirs.season_dir {
                for (kind, names) in SEASON_FOLDER_ART {
                    for name in *names {
                        add(*kind, dir, name.to_string());
                    }
                }
            }
        }
        ArtLevel::Episode => {
            let metadata = if dirs
                .file_dir
                .is_empty()
            {
                "metadata".to_string()
            } else {
                format!("{}/metadata", dirs.file_dir)
            };
            add(ImageKind::Primary, dirs.file_dir, format!("{stem}-thumb"));
            add(ImageKind::Primary, dirs.file_dir, stem.to_string());
            add(ImageKind::Primary, &metadata, stem.to_string());
        }
    }
    out
}

/// Ways a season is written in artwork names: two-digit padded first, then
/// unpadded, and `season-specials` for season 0.
fn season_names(number: i64) -> Vec<String> {
    let mut names = vec![format!("season{number:02}")];
    if number < 10 {
        names.push(format!("season{number}"));
    }
    if number == 0 {
        names.push("season-specials".to_string());
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHOW: ArtDirs<'static> = ArtDirs {
        file_dir: "Show/Season 01",
        series_dir: Some("Show"),
        season_dir: Some("Show/Season 01"),
    };

    /// `{dir}/{base}` of the candidates for `kind`, in order.
    fn places(
        level: ArtLevel,
        stem: &str,
        dirs: ArtDirs<'_>,
        kind: ImageKind,
    ) -> Vec<String> {
        candidates(level, stem, dirs)
            .into_iter()
            .filter(|c| c.kind == kind)
            .map(|c| format!("{}/{}", c.dir, c.base))
            .collect()
    }

    #[test]
    fn a_movie_prefers_its_own_poster_to_the_folders() {
        let dirs = ArtDirs {
            file_dir: "Films",
            series_dir: None,
            season_dir: None,
        };
        let posters = places(ArtLevel::Movie, "Film (2020)", dirs, ImageKind::Primary);
        assert_eq!(posters[0], "Films/Film (2020)-poster");
        assert_eq!(posters[5], "Films/poster");
    }

    #[test]
    fn season_posters_are_in_the_series_or_season_folder() {
        assert_eq!(
            places(ArtLevel::Season(1), "", SHOW, ImageKind::Primary),
            [
                "Show/season01-poster",
                "Show/season1-poster",
                "Show/Season 01/poster",
                "Show/Season 01/folder",
                "Show/Season 01/cover",
                "Show/Season 01/default",
            ]
        );
        assert!(
            places(ArtLevel::Season(0), "", SHOW, ImageKind::Primary)
                .contains(&"Show/season-specials-poster".to_string())
        );
        assert_eq!(
            places(ArtLevel::Season(2026), "", SHOW, ImageKind::Thumb),
            ["Show/season2026-landscape"]
        );
    }

    #[test]
    fn episode_images_are_beside_the_file_or_in_its_metadata_folder() {
        assert_eq!(
            places(ArtLevel::Episode, "Show - S01E01", SHOW, ImageKind::Primary),
            [
                "Show/Season 01/Show - S01E01-thumb",
                "Show/Season 01/Show - S01E01",
                "Show/Season 01/metadata/Show - S01E01",
            ]
        );
    }
}

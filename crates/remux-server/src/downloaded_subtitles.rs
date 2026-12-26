//! Subtitles a user picked in subtitle search, kept as files under the data
//! folder: the video usually has no folder of ours to put them next to.
//!
//! They are listed right after the files next to the video (see
//! `api::subtitles::local_sidecars`), at the same indexes on the item and in
//! PlaybackInfo, so an app finds one wherever it looks after a download.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{addons::SubtitleInfo, stream::StreamDescriptor};

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::IntoStaticStr,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub(crate) enum SubtitleFormat {
    Srt,
    Vtt,
    Ass,
}

impl SubtitleFormat {
    /// By content: providers serve subtitles from links without an extension.
    /// `None` when it isn't a subtitle, such as an error page.
    pub fn detect(bytes: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(bytes);
        let text = text
            .trim_start_matches('\u{feff}')
            .trim_start();
        if text.starts_with("[Script Info]") {
            return text
                .contains("Dialogue:")
                .then_some(Self::Ass);
        }
        if !text.contains("-->") {
            return None;
        }
        Some(if text.starts_with("WEBVTT") {
            Self::Vtt
        } else {
            Self::Srt
        })
    }
}

/// What is stored next to a subtitle's own file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    id: Uuid,
    /// The file name shown to apps, unique within the item.
    name: String,
    lang: Option<String>,
    is_forced: bool,
    is_hi: bool,
    format: SubtitleFormat,
    /// File name of the release it was picked for, if known.
    release: Option<String>,
    added_ms: i64,
}

/// Where they are listed on a source that isn't probed yet, whose own tracks
/// are still a guess. High enough to never be one of those once it is;
/// PlaybackInfo turns such an index into the final one.
pub(crate) const UNPROBED_START: i64 = 1000;

/// The position among the item's downloaded subtitles `index` stands for on
/// an unprobed source.
pub(crate) fn unprobed_offset(index: i64) -> Option<usize> {
    index
        .checked_sub(UNPROBED_START)
        .and_then(|offset| usize::try_from(offset).ok())
}

pub(crate) struct DownloadedSubtitle {
    pub id: Uuid,
    pub info: SubtitleInfo,
    /// Picked for another release of the title, or an unknown one, so it may be
    /// out of sync: listed, but never selected automatically.
    pub other_release: bool,
}

/// Holds a folder per item, named by its id. The daily cache task removes those
/// whose item is gone.
pub(crate) fn root_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("downloaded-subtitles")
}

fn item_dir(data_dir: &Path, item_id: Uuid) -> PathBuf {
    root_dir(data_dir).join(item_id.to_string())
}

/// Serializes changes, so two downloads at once don't take the same name.
static CHANGES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn records(dir: &Path) -> Vec<Record> {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return Vec::new();
    };
    let mut records = Vec::new();
    while let Ok(Some(entry)) = entries
        .next_entry()
        .await
    {
        let path = entry.path();
        if path
            .extension()
            .is_none_or(|ext| ext != "json")
        {
            continue;
        }
        let Ok(bytes) = tokio::fs::read(&path).await else {
            continue;
        };
        match serde_json::from_slice::<Record>(&bytes) {
            Ok(record) => records.push(record),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "unreadable downloaded subtitle")
            }
        }
    }
    records.sort_by_key(|r| (r.added_ms, r.id));
    records
}

fn content_path(dir: &Path, id: Uuid, format: SubtitleFormat) -> PathBuf {
    dir.join(format!("{id}.{format}"))
}

/// An item's downloaded subtitles as read from disk once, to list them for each
/// of its releases.
pub(crate) struct ItemDownloads {
    dir: PathBuf,
    records: Vec<Record>,
}

pub(crate) async fn read(data_dir: &Path, item_id: Uuid) -> ItemDownloads {
    let dir = item_dir(data_dir, item_id);
    let records = records(&dir).await;
    ItemDownloads { dir, records }
}

impl ItemDownloads {
    /// Oldest first, for the release named `source_filename`.
    pub fn for_release(
        &self,
        source_filename: Option<&str>,
    ) -> Vec<DownloadedSubtitle> {
        self.records
            .iter()
            .cloned()
            .map(|r| DownloadedSubtitle {
                id: r.id,
                other_release: r
                    .release
                    .as_deref()
                    != source_filename
                    && source_filename.is_some(),
                info: SubtitleInfo {
                    id: r
                        .id
                        .to_string(),
                    url: Some(StreamDescriptor::Local(content_path(
                        &self.dir, r.id, r.format,
                    ))),
                    lang: r.lang,
                    is_forced: r.is_forced,
                    is_hi: r.is_hi,
                    filename: Some(r.name),
                    from_trusted: None,
                    ai_translated: None,
                },
            })
            .collect()
    }
}

/// [`ItemDownloads::for_release`] for a single release.
pub(crate) async fn list(
    data_dir: &Path,
    item_id: Uuid,
    source_filename: Option<&str>,
) -> Vec<DownloadedSubtitle> {
    read(data_dir, item_id)
        .await
        .for_release(source_filename)
}

/// Keeps `bytes` as a subtitle of the item, listed as `name`. The same
/// subtitle picked again for the same release replaces the earlier copy.
pub(crate) async fn save(
    data_dir: &Path,
    item_id: Uuid,
    subtitle: &SubtitleInfo,
    name: &str,
    release: Option<&str>,
    bytes: &[u8],
) -> anyhow::Result<()> {
    let format = SubtitleFormat::detect(bytes)
        .ok_or_else(|| anyhow::anyhow!("the provider did not send a subtitle"))?;
    let _guard = CHANGES
        .lock()
        .await;
    let dir = item_dir(data_dir, item_id);
    tokio::fs::create_dir_all(&dir).await?;
    let existing = records(&dir).await;

    let key = format!("{}\n{}", subtitle.id, release.unwrap_or_default());
    let id = Uuid::new_v5(&item_id, key.as_bytes());
    let taken = |name: &str| {
        existing
            .iter()
            .any(|r| r.id != id && r.name == name)
    };
    let mut unique = format!("{name}.{format}");
    let mut n = 2;
    while taken(&unique) {
        unique = format!("{name} ({n}).{format}");
        n += 1;
    }
    let record = Record {
        id,
        name: unique,
        lang: subtitle
            .lang
            .clone(),
        is_forced: subtitle.is_forced,
        is_hi: subtitle.is_hi,
        format,
        release: release.map(str::to_owned),
        added_ms: existing
            .iter()
            .find(|r| r.id == id)
            .map_or_else(|| chrono::Utc::now().timestamp_millis(), |r| r.added_ms),
    };
    // The record goes last: it is what lists the subtitle.
    write(&content_path(&dir, id, format), bytes).await?;
    write(
        &dir.join(format!("{id}.json")),
        &serde_json::to_vec(&record)?,
    )
    .await?;
    Ok(())
}

/// Writes through a temp file, so a reader never sees half of it.
async fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await
}

/// Whether there was such a subtitle to delete.
pub(crate) async fn delete(
    data_dir: &Path,
    item_id: Uuid,
    id: Uuid,
) -> std::io::Result<bool> {
    let _guard = CHANGES
        .lock()
        .await;
    let dir = item_dir(data_dir, item_id);
    let Some(record) = records(&dir)
        .await
        .into_iter()
        .find(|r| r.id == id)
    else {
        return Ok(false);
    };
    tokio::fs::remove_file(dir.join(format!("{id}.json"))).await?;
    tokio::fs::remove_file(content_path(&dir, id, record.format)).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRT: &[u8] = b"1\n00:00:01,000 --> 00:00:02,000\nHi\n";

    fn sub(id: &str) -> SubtitleInfo {
        SubtitleInfo {
            id: id.into(),
            url: None,
            lang: Some("eng".into()),
            is_forced: false,
            is_hi: false,
            filename: None,
            from_trusted: None,
            ai_translated: None,
        }
    }

    #[test]
    fn the_format_comes_from_the_content() {
        let detect = |s: &str| SubtitleFormat::detect(s.as_bytes());
        assert_eq!(SubtitleFormat::detect(SRT), Some(SubtitleFormat::Srt));
        assert_eq!(
            detect("\u{feff}WEBVTT\n\n00:01.000 --> 00:02.000\nHi"),
            Some(SubtitleFormat::Vtt)
        );
        assert_eq!(
            detect("[Script Info]\n[Events]\nDialogue: 0,0:00:01.00"),
            Some(SubtitleFormat::Ass)
        );
        assert_eq!(detect("<html>Too many requests</html>"), None);
        assert_eq!(detect(""), None);
    }

    #[tokio::test]
    async fn saves_lists_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let item = Uuid::new_v4();
        // Swiftfin downloads several at once, and names repeat.
        let (a, b, c) = (sub("1"), sub("2"), sub("3"));
        let (a, b, c) = tokio::join!(
            save(dir.path(), item, &a, "Film-GRP", Some("Film-GRP.mkv"), SRT),
            save(dir.path(), item, &b, "Film-GRP", Some("Film-GRP.mkv"), SRT),
            save(dir.path(), item, &c, "../../etc/x", None, SRT),
        );
        a.unwrap();
        b.unwrap();
        c.unwrap();
        // The same one again adds nothing.
        save(
            dir.path(),
            item,
            &sub("1"),
            "Film-GRP",
            Some("Film-GRP.mkv"),
            SRT,
        )
        .await
        .unwrap();
        let listed = list(dir.path(), item, Some("Film-OTHER.mkv")).await;
        let mut names: Vec<_> = listed
            .iter()
            .map(|d| {
                (
                    d.info
                        .filename
                        .clone()
                        .unwrap(),
                    d.other_release,
                )
            })
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                ("../../etc/x.srt".to_string(), true),
                ("Film-GRP (2).srt".to_string(), true),
                ("Film-GRP.srt".to_string(), true),
            ]
        );
        for d in &listed {
            let Some(StreamDescriptor::Local(path)) = &d
                .info
                .url
            else {
                panic!("a local file")
            };
            assert!(path.starts_with(item_dir(dir.path(), item)));
            assert_eq!(std::fs::read(path).unwrap(), SRT);
        }
        assert!(
            delete(dir.path(), item, listed[0].id)
                .await
                .unwrap()
        );
        assert!(
            !delete(dir.path(), item, listed[0].id)
                .await
                .unwrap()
        );
        assert_eq!(
            list(dir.path(), item, None)
                .await
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn an_error_page_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let item = Uuid::new_v4();
        save(dir.path(), item, &sub("1"), "Film", None, b"<html></html>")
            .await
            .unwrap_err();
        assert!(
            list(dir.path(), item, None)
                .await
                .is_empty()
        );
    }
}

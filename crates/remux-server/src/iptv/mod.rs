pub mod m3u;
pub mod vod_versions;
pub mod xmltv;
pub mod xtream;

pub use m3u::{M3uChannel, parse_m3u_stream};
pub use xmltv::{EpgChannel, XmltvItem, parse_xmltv};
pub use xtream::{
    EpisodeEntry, SeriesEntry, VodEntry, fetch_max_connections, fetch_series_entries,
    fetch_series_episodes, fetch_series_list, fetch_vod_entries, fetch_vod_streams,
    fetch_vod_tmdb, fetch_xtream_categories, fetch_xtream_channels,
};

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::Result;
use chrono::Utc;
use futures::{Stream, TryStreamExt};
use tokio_util::io::{StreamReader, SyncIoBridge};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

use crate::{AppContext, db, db::ProgramKind};

/// Lowercase, drop accents, keep letters and digits, and collapse everything
/// else into single spaces, so "CNN HD" and "cnn-hd" compare equal, and so do
/// "Canal Película" and "CANAL PELICULA".
fn normalize_channel_name(name: &str) -> String {
    name.nfkd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Guide channels generated as filler ("Movie", "24/7 Programming") rather
/// than a real schedule. They often share a real channel's display name.
fn is_placeholder_guide_id(id: &str) -> bool {
    let id = id.to_lowercase();
    id.contains(".dummy.") || id.starts_with("evt.") || id.starts_with("247.")
}

/// Which guide channels feed which channels, from `match_guide_channels`.
#[derive(Debug, Default)]
struct GuideMatch {
    /// Guide channel id -> the channels that take its programmes.
    by_id: HashMap<String, Vec<Uuid>>,
    /// Names shared by several guide channels: settled by the programmes,
    /// since a guide channel without any can't be the one meant.
    shared_names: Vec<SharedName>,
    /// Guide channel id -> indexes into `shared_names`.
    shared_by_id: HashMap<String, Vec<usize>>,
}

#[derive(Debug, Default)]
struct SharedName {
    channels: Vec<Uuid>,
    /// The first candidate seen with programmes, and those programmes.
    source: Option<String>,
    programmes: Vec<xmltv::EpgProgram>,
    /// A second candidate had programmes too: the name stays unmatched.
    ambiguous: bool,
}

impl GuideMatch {
    /// Add the rows of one programme to `out`, one per channel it feeds. A
    /// programme of a shared name's candidate is held until the guide is read.
    fn push_rows(&mut self, prog: xmltv::EpgProgram, out: &mut Vec<db::Media>) {
        for &i in self
            .shared_by_id
            .get(&prog.channel_id)
            .into_iter()
            .flatten()
        {
            let shared = &mut self.shared_names[i];
            if shared.ambiguous {
                continue;
            }
            match &shared.source {
                Some(source) if *source != prog.channel_id => {
                    shared.ambiguous = true;
                    shared.programmes = Vec::new();
                }
                _ => {
                    shared.source = Some(
                        prog.channel_id
                            .clone(),
                    );
                    shared
                        .programmes
                        .push(prog.clone());
                }
            }
        }
        // Clone only for the extra targets; the last one takes the programme.
        let Some((&last, rest)) = self
            .by_id
            .get(&prog.channel_id)
            .and_then(|targets| targets.split_last())
        else {
            return;
        };
        for &channel_id in rest {
            out.push(programme_media(channel_id, prog.clone()));
        }
        out.push(programme_media(last, prog));
    }

    /// Rows for the shared names that exactly one candidate had programmes for.
    fn finish(self) -> Vec<db::Media> {
        let mut rows = Vec::new();
        for shared in self
            .shared_names
            .into_iter()
            .filter(|s| !s.ambiguous)
        {
            for prog in shared.programmes {
                for &channel_id in &shared.channels {
                    rows.push(programme_media(channel_id, prog.clone()));
                }
            }
        }
        rows
    }
}

/// Map each guide channel id to the channels that take its programmes.
///
/// A channel matches by its `tvg_id`: exactly, or else case-insensitively when
/// that points at a single guide channel. A channel whose `tvg_id` is empty or
/// not in the guide falls back to its name, when the normalised name equals a
/// `<display-name>` of one guide channel. Placeholder schedules don't count
/// when a real guide channel has the name too, and when several real ones
/// share it, the one that turns out to carry programmes wins. Names still
/// ambiguous stay unmatched. Without `<channel>` elements only the exact
/// `tvg_id` match runs.
fn match_guide_channels(
    channels: &[(Uuid, Option<String>, String)],
    guide: &[EpgChannel],
) -> GuideMatch {
    let guide_ids: HashSet<&str> = guide
        .iter()
        .map(|c| {
            c.id.as_str()
        })
        .collect();
    let mut by_lower: HashMap<String, HashSet<&str>> = HashMap::new();
    let mut by_name: HashMap<String, HashSet<&str>> = HashMap::new();
    for c in guide {
        by_lower
            .entry(c.id.to_lowercase())
            .or_default()
            .insert(&c.id);
        for name in &c.display_names {
            let key = normalize_channel_name(name);
            if !key.is_empty() {
                by_name
                    .entry(key)
                    .or_default()
                    .insert(&c.id);
            }
        }
    }
    for ids in by_name.values_mut() {
        if ids
            .iter()
            .any(|id| !is_placeholder_guide_id(id))
        {
            ids.retain(|id| !is_placeholder_guide_id(id));
        }
    }
    let unique = |ids: Option<&HashSet<&str>>| {
        ids.filter(|ids| ids.len() == 1)
            .and_then(|ids| {
                ids.iter()
                    .next()
                    .map(|id| id.to_string())
            })
    };

    let mut matched = GuideMatch::default();
    let mut shared_index: HashMap<String, usize> = HashMap::new();
    for (id, tvg, title) in channels {
        // The exact tvg_id always matches, as before, even when the guide
        // lists no <channel> elements.
        if let Some(t) = tvg
            .as_deref()
            .filter(|t| !t.is_empty())
        {
            matched
                .by_id
                .entry(t.to_string())
                .or_default()
                .push(*id);
            if guide.is_empty() || guide_ids.contains(t) {
                continue;
            }
        }
        let name = normalize_channel_name(title);
        let fallback = tvg
            .as_deref()
            .and_then(|t| {
                unique(
                    by_lower.get(
                        &t.trim()
                            .to_lowercase(),
                    ),
                )
            })
            .or_else(|| unique(by_name.get(&name)));
        if let Some(guide_id) = fallback {
            matched
                .by_id
                .entry(guide_id)
                .or_default()
                .push(*id);
        } else if let Some(ids) = by_name
            .get(&name)
            .filter(|ids| ids.len() > 1)
        {
            let i = *shared_index
                .entry(name)
                .or_insert_with(|| {
                    for guide_id in ids {
                        matched
                            .shared_by_id
                            .entry(guide_id.to_string())
                            .or_default()
                            .push(
                                matched
                                    .shared_names
                                    .len(),
                            );
                    }
                    matched
                        .shared_names
                        .push(SharedName::default());
                    matched
                        .shared_names
                        .len()
                        - 1
                });
            matched.shared_names[i]
                .channels
                .push(*id);
        }
    }
    matched
}

/// How long a guide download may send nothing before it is given up. A guide
/// can be large, so there is no limit on the whole download.
const GUIDE_IDLE_LIMIT: Duration = Duration::from_secs(60);

fn guide_stalled(limit: Duration) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("no guide data for {} seconds", limit.as_secs()),
    )
}

/// `stream`, ending in an error once a read waits longer than `limit`. Only the
/// wait for data counts, not the time the reader spends between reads.
fn fail_when_idle<T>(
    stream: impl Stream<Item = std::io::Result<T>>,
    limit: Duration,
) -> impl Stream<Item = std::io::Result<T>> {
    futures::stream::try_unfold(Box::pin(stream), move |mut stream| async move {
        let item = tokio::time::timeout(limit, stream.try_next())
            .await
            .map_err(|_| guide_stalled(limit))??;
        Ok(item.map(|item| (item, stream)))
    })
}

/// Stream-parse an XMLTV EPG, match each programme to channels by tvg_id or
/// display name (see `match_guide_channels`), and upsert in batches of 500.
pub async fn stream_import_epg(
    client: &reqwest::Client,
    url: &str,
    channels: &[(Uuid, Option<String>, String)],
    ctx: &AppContext,
) -> Result<usize> {
    import_epg(client, url, channels, ctx, false).await
}

/// As [`stream_import_epg`], for a guide that is one of several: a channel it
/// doesn't have keeps the programmes another guide gave it.
pub async fn stream_import_one_epg_of_several(
    client: &reqwest::Client,
    url: &str,
    channels: &[(Uuid, Option<String>, String)],
    ctx: &AppContext,
) -> Result<usize> {
    import_epg(client, url, channels, ctx, true).await
}

async fn import_epg(
    client: &reqwest::Client,
    url: &str,
    channels: &[(Uuid, Option<String>, String)],
    ctx: &AppContext,
    keep_missing: bool,
) -> Result<usize> {
    if channels.is_empty() {
        return Ok(0);
    }

    let request = client
        .get(url)
        .send();
    let resp = tokio::time::timeout(GUIDE_IDLE_LIMIT, request)
        .await
        .map_err(|_| guide_stalled(GUIDE_IDLE_LIMIT))??
        .error_for_status()?;
    let is_gzip = resp
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .and_then(|v| {
            v.to_str()
                .ok()
        })
        .map(|s| s.contains("gzip"))
        .unwrap_or(false)
        || url
            .to_lowercase()
            .ends_with(".gz");
    let byte_stream = resp
        .bytes_stream()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e));
    let async_reader =
        StreamReader::new(Box::pin(fail_when_idle(byte_stream, GUIDE_IDLE_LIMIT)));
    let handle = tokio::runtime::Handle::current();

    let (tx, mut rx) = tokio::sync::mpsc::channel::<XmltvItem>(500);

    let parse_handle = tokio::task::spawn_blocking(move || -> Result<()> {
        let sync_reader = SyncIoBridge::new_with_handle(async_reader, handle);
        if is_gzip {
            let gz = flate2::read::GzDecoder::new(sync_reader);
            let buf_reader = std::io::BufReader::with_capacity(256 * 1024, gz);
            parse_xmltv(buf_reader, |item| {
                tx.blocking_send(item)
                    .ok();
            })
        } else {
            let buf_reader = std::io::BufReader::with_capacity(256 * 1024, sync_reader);
            parse_xmltv(buf_reader, |item| {
                tx.blocking_send(item)
                    .ok();
            })
        }
    });

    // Record time before the first upsert so that any program not re-imported
    // during this run (updated_at will be older) can be pruned at the end.
    let import_start = Utc::now().naive_utc();

    let mut batch: Vec<db::Media> = Vec::with_capacity(500);
    let mut total = 0usize;

    // XMLTV lists every <channel> before the first <programme>, so the
    // channel map is built once, when the first programme arrives.
    let mut guide_channels: Vec<EpgChannel> = Vec::new();
    let mut channel_map: Option<GuideMatch> = None;

    while let Some(item) = rx
        .recv()
        .await
    {
        let prog = match item {
            XmltvItem::Channel(ch) => {
                if channel_map.is_none() {
                    guide_channels.push(ch);
                }
                continue;
            }
            XmltvItem::Programme(prog) => prog,
        };
        let before = batch.len();
        channel_map
            .get_or_insert_with(|| {
                match_guide_channels(channels, &std::mem::take(&mut guide_channels))
            })
            .push_rows(prog, &mut batch);
        total += batch.len() - before;

        if batch.len() >= 500 {
            db::Media::upsert(&ctx.db, &batch).await?;
            save_marks(&ctx.db, &batch).await?;
            batch.clear();
        }
    }

    // The guide is read: a name shared by several guide channels goes to the
    // one that had programmes.
    let held = channel_map
        .map(GuideMatch::finish)
        .unwrap_or_default();
    total += held.len();
    batch.extend(held);
    for chunk in batch.chunks(500) {
        db::Media::upsert(&ctx.db, chunk).await?;
        save_marks(&ctx.db, chunk).await?;
    }
    drop(batch);

    parse_handle.await??;

    // Delete programs for these channels that were not re-imported in this run.
    // Programs upserted above have updated_at >= import_start; stale ones do not.
    // A guide that matched nothing (empty or broken response) prunes nothing.
    if total > 0 {
        for chunk in channels.chunks(200) {
            let mut qb = sqlx::QueryBuilder::new(
                "DELETE FROM media WHERE kind = 'tv_program' AND updated_at < ",
            );
            qb.push_bind(import_start);
            qb.push(" AND parent_id IN (");
            let mut sep = qb.separated(", ");
            for (id, ..) in chunk {
                sep.push_bind(*id);
            }
            qb.push(")");
            if keep_missing {
                qb.push(
                    " AND parent_id IN (SELECT parent_id FROM media \
                     WHERE kind = 'tv_program' AND updated_at >= ",
                );
                qb.push_bind(import_start);
                qb.push(" AND parent_id IN (");
                let mut sep = qb.separated(", ");
                for (id, ..) in chunk {
                    sep.push_bind(*id);
                }
                qb.push("))");
            }
            qb.build()
                .execute(&ctx.db)
                .await?;
        }
    }

    sqlx::query(
        "UPDATE media SET program_kind = (
            SELECT c.program_kind FROM media c WHERE c.id = media.parent_id
        )
        WHERE kind = 'tv_program' AND program_kind IS NULL",
    )
    .execute(&ctx.db)
    .await?;

    for chunk in channels.chunks(200) {
        let mut qb = sqlx::QueryBuilder::new(
            "DELETE FROM media WHERE kind = 'tv_program' AND live_end < datetime('now', '-1 day') AND parent_id IN (",
        );
        let mut sep = qb.separated(", ");
        for (id, ..) in chunk {
            sep.push_bind(*id);
        }
        qb.push(")");
        qb.build()
            .execute(&ctx.db)
            .await?;
    }

    Ok(total)
}

/// The tags a guide programme's flags become (`EpgProgram::marks`).
const MARKS: [&str; 3] = ["Live", "Repeat", "Premiere"];

/// A guide programme's `<category>` is kept as a tag with this in front, and
/// sent back as one of its `Genres` (`api::models`), as Jellyfin does.
pub const GENRE_TAG: &str = "xmltv-genre:";

/// A guide programme's `<sub-title>` is kept as a tag with this in front, and
/// sent back as its `EpisodeTitle` (`api::models`).
pub const SUB_TITLE_TAG: &str = "xmltv-sub-title:";

/// A guide programme's `<sub-title>`. None for a movie, as in Jellyfin.
pub fn sub_title(media: &db::Media) -> Option<&str> {
    if media.kind != db::MediaKind::TvProgram
        || media.program_kind == Some(ProgramKind::Movie)
    {
        return None;
    }
    media
        .tags
        .iter()
        .find_map(|tag| tag.strip_prefix(SUB_TITLE_TAG))
}

/// SQL for a `media_tags` row that isn't such a carrier, for the tag lists.
pub const LISTED_TAG_SQL: &str =
    "tag NOT GLOB 'xmltv-genre:*' AND tag NOT GLOB 'xmltv-sub-title:*'";

/// Whether `tag` is one the guide sets on its programmes: a mark, a genre or
/// its sub-title.
fn guide_tag(tag: &str) -> bool {
    MARKS.contains(&tag) || tag.starts_with(GENRE_TAG) || tag.starts_with(SUB_TITLE_TAG)
}

/// Write the guide's live, repeat and premiere marks of `rows` as their tags,
/// as Jellyfin keeps them, so the API can send them (`IsLive`, `IsRepeat`,
/// `IsPremiere`); a mark a programme no longer carries goes. The bulk upsert
/// writes no tags.
async fn save_marks(db: &sqlx::SqlitePool, rows: &[db::Media]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = db
        .begin()
        .await?;
    let mut qb = sqlx::QueryBuilder::new("DELETE FROM media_tags WHERE (tag IN (");
    let mut sep = qb.separated(", ");
    for mark in MARKS {
        sep.push_bind(mark);
    }
    qb.push(") OR tag LIKE ");
    qb.push_bind(format!("{GENRE_TAG}%"));
    qb.push(" OR tag LIKE ");
    qb.push_bind(format!("{SUB_TITLE_TAG}%"));
    qb.push(") AND media_id IN (");
    let mut sep = qb.separated(", ");
    for row in rows {
        sep.push_bind(row.id);
    }
    qb.push(")");
    qb.build()
        .execute(&mut *tx)
        .await?;
    let marked: Vec<(Uuid, &String)> = rows
        .iter()
        .flat_map(|row| {
            row.tags
                .iter()
                .filter(|tag| guide_tag(tag))
                .map(move |tag| (row.id, tag))
        })
        .collect();
    if !marked.is_empty() {
        let mut qb = sqlx::QueryBuilder::new(
            "INSERT OR IGNORE INTO media_tags (media_id, tag) ",
        );
        qb.push_values(marked, |mut b, (id, tag)| {
            b.push_bind(id)
                .push_bind(tag.clone());
        });
        qb.build()
            .execute(&mut *tx)
            .await?;
    }
    tx.commit()
        .await?;
    Ok(())
}

/// Build the `tv_program` row for one guide programme on one channel.
fn programme_media(channel_id: Uuid, prog: xmltv::EpgProgram) -> db::Media {
    let mut marks = prog.marks();
    marks.extend(
        prog.categories
            .iter()
            .map(|c| format!("{GENRE_TAG}{c}")),
    );
    marks.extend(
        prog.sub_title
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| format!("{SUB_TITLE_TAG}{s}")),
    );
    let prog_id = Uuid::new_v5(
        &channel_id,
        format!(
            "{}{}",
            prog.start
                .map(|d| d.to_string())
                .unwrap_or_default(),
            prog.title
        )
        .as_bytes(),
    );
    let mut media = db::Media {
        id: prog_id,
        title: prog.title,
        kind: db::MediaKind::TvProgram,
        parent_id: Some(channel_id),
        description: prog
            .description
            .and_then(|d| db::NonEmptyString::try_new(d).ok()),
        live_start: prog.start,
        live_end: prog.end,
        program_kind: prog.program_kind,
        parent_idx: prog.season,
        idx: prog.episode,
        tags: marks,
        ..Default::default()
    };
    if let Some(poster_url) = prog.poster {
        media.set_image(db::ImageKind::Primary, poster_url);
    }
    media
}

/// Map a free-text category/group string to a `ProgramKind`.
/// Used for both XMLTV `<category>` tags and M3U/Xtream group-title values.
pub fn parse_program_kind(category: &str) -> Option<ProgramKind> {
    let lower = category.to_lowercase();
    let rules: &[(&[&str], ProgramKind)] = &[
        (
            &[
                "movie", "film", "cinema", "cine", "vod", "pelicul", "filme", "kino",
            ],
            ProgramKind::Movie,
        ),
        (
            &[
                "series",
                "episode",
                "soap",
                "sitcom",
                "show",
                "telenovela",
                "serial",
                "miniseries",
            ],
            ProgramKind::Series,
        ),
        (
            &[
                "news",
                "info",
                "actualit",
                "journalism",
                "documentary",
                "current affairs",
                "noticias",
            ],
            ProgramKind::News,
        ),
        (
            &[
                "children", "kids", "youth", "cartoon", "enfant", "jeunesse", "family",
                "disney", "infantil", "kinder",
            ],
            ProgramKind::Kids,
        ),
        (
            &[
                "sport",
                "basketball",
                "baseball",
                "football",
                "soccer",
                "tennis",
                "cricket",
                "golf",
                "rugby",
                "hockey",
                "racing",
                "boxing",
                "wrestling",
                "fighting",
                "mma",
            ],
            ProgramKind::Sports,
        ),
    ];
    rules
        .iter()
        .find(|(terms, _)| {
            terms
                .iter()
                .any(|t| lower.contains(t))
        })
        .map(|(_, kind)| kind.clone())
}

#[cfg(test)]
mod junk_picture_tests {
    #[tokio::test]
    async fn the_migration_drops_pictures_stored_as_brackets() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mut channel = crate::db::Media {
            title: "Ch 1".into(),
            kind: crate::db::MediaKind::TvChannel,
            ..Default::default()
        };
        channel.set_image(crate::db::ImageKind::Primary, "[".into());
        let mut other = crate::db::Media {
            title: "Ch 2".into(),
            kind: crate::db::MediaKind::TvChannel,
            ..Default::default()
        };
        other.set_image(
            crate::db::ImageKind::Primary,
            "https://logos.example/2.png".into(),
        );
        crate::db::Media::upsert(db, &[channel, other])
            .await
            .unwrap();

        sqlx::raw_sql(include_str!(
            "../../migrations/202612110002_drop_bracket_pictures.sql"
        ))
        .execute(db)
        .await
        .unwrap();

        let paths: Vec<String> = sqlx::query_scalar("SELECT path FROM media_images")
            .fetch_all(db)
            .await
            .unwrap();
        assert_eq!(paths, ["https://logos.example/2.png"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn guide(title: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><tv><programme start="20990101120000 +0000" stop="20990101130000 +0000" channel="ch1"><title>{title}</title></programme></tv>"#
        )
    }

    /// Each programme's guide marks as (title, tag), by title.
    async fn marks(ctx: &AppContext) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT m.title, t.tag FROM media_tags t JOIN media m ON m.id = t.media_id \
             WHERE m.kind = 'tv_program' ORDER BY m.title",
        )
        .fetch_all(&ctx.db)
        .await
        .unwrap()
    }

    async fn programmes(ctx: &AppContext, channel: Uuid) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT title FROM media WHERE kind = 'tv_program' AND parent_id = ?",
        )
        .bind(channel)
        .fetch_all(&ctx.db)
        .await
        .unwrap()
    }

    /// Sport guides name the teams in the sub-title. The title stays as the
    /// guide has it, so what matches on it still does.
    #[test]
    fn a_sub_title_is_kept_apart_from_the_title() {
        let xml = r#"<tv>
<programme start="20261229201000 +0000" stop="20261229221500 +0000" channel="pl"><title>Premier League</title><sub-title>Everton - Manchester City</sub-title><sub-title>8782</sub-title></programme>
<programme start="20261229221500 +0000" stop="20261229224500 +0000" channel="pl"><title>News</title><sub-title> </sub-title></programme>
</tv>"#;
        let mut rows = Vec::new();
        parse_xmltv(xml.as_bytes(), |item| {
            if let XmltvItem::Programme(p) = item {
                let m = programme_media(Uuid::nil(), p);
                rows.push((m.title, m.tags));
            }
        })
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "Premier League".to_string(),
                    vec![format!("{SUB_TITLE_TAG}Everton - Manchester City")],
                ),
                ("News".to_string(), vec![]),
            ]
        );
    }

    /// A guide that stops sending ends in an error; one that is only read
    /// slowly does not.
    #[tokio::test]
    async fn a_guide_that_hangs_is_given_up() {
        let limit = Duration::from_millis(50);
        let sent = || futures::stream::iter([Ok(1), Ok(2)]);

        let mut hangs = Box::pin(fail_when_idle(
            sent().chain(futures::stream::pending()),
            limit,
        ));
        assert_eq!(
            hangs
                .try_next()
                .await
                .unwrap(),
            Some(1)
        );
        tokio::time::sleep(limit * 2).await;
        assert_eq!(
            hangs
                .try_next()
                .await
                .unwrap(),
            Some(2)
        );
        assert_eq!(
            hangs
                .try_next()
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::TimedOut
        );

        let whole: Vec<i32> = fail_when_idle(sent(), limit)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(whole, [1, 2]);
    }

    #[tokio::test]
    async fn a_failed_or_empty_guide_keeps_the_programmes() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let channel = Uuid::new_v4();
        db::Media::upsert(
            &ctx.db,
            &[db::Media {
                id: channel,
                title: "Channel 1".into(),
                kind: db::MediaKind::TvChannel,
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/first.xml");
            then.status(200)
                .body(guide("First"));
        });
        provider.mock(|when, then| {
            when.path("/error.xml");
            then.status(503)
                .body("<html><body>Service Unavailable</body></html>");
        });
        provider.mock(|when, then| {
            when.path("/empty.xml");
            then.status(200)
                .body("");
        });
        provider.mock(|when, then| {
            when.path("/second.xml");
            then.status(200)
                .body(guide("Second"));
        });
        let client = reqwest::Client::new();
        let channels =
            vec![(channel, Some("ch1".to_string()), "Channel 1".to_string())];
        let import = |path: &str| {
            let url = provider.url(path);
            let client = &client;
            let channels = &channels;
            async move { stream_import_epg(client, &url, channels, ctx).await }
        };

        assert_eq!(
            import("/first.xml")
                .await
                .unwrap(),
            1
        );
        assert_eq!(programmes(ctx, channel).await, vec!["First"]);

        // A provider error page must not wipe the guide.
        assert!(
            import("/error.xml")
                .await
                .is_err()
        );
        assert_eq!(programmes(ctx, channel).await, vec!["First"]);

        // Neither must an empty response.
        assert_eq!(
            import("/empty.xml")
                .await
                .unwrap(),
            0
        );
        assert_eq!(programmes(ctx, channel).await, vec!["First"]);

        // A real guide still replaces programmes that are no longer listed.
        assert_eq!(
            import("/second.xml")
                .await
                .unwrap(),
            1
        );
        assert_eq!(programmes(ctx, channel).await, vec!["Second"]);
    }

    fn channel(tvg: Option<&str>, title: &str) -> (Uuid, Option<String>, String) {
        (Uuid::new_v4(), tvg.map(str::to_string), title.to_string())
    }

    fn guide_channel(id: &str, names: &[&str]) -> EpgChannel {
        EpgChannel {
            id: id.to_string(),
            display_names: names
                .iter()
                .map(|n| n.to_string())
                .collect(),
        }
    }

    #[test]
    fn channels_without_a_known_tvg_id_match_by_display_name() {
        let guide = [
            guide_channel("cnn.us", &["CNN", "CNN US"]),
            guide_channel("Revolt.us", &["Revolt"]),
            guide_channel("bbcone.uk", &["BBC One"]),
            guide_channel("bbcone.hd.uk", &["BBC One"]),
            guide_channel("canaluno.co", &["Canal Uno"]),
        ];
        let exact = channel(Some("cnn.us"), "Anything");
        let no_tvg = channel(None, "CNN US");
        let empty_tvg = channel(Some(""), "canal-uno");
        let unknown_tvg = channel(Some("cnn2.us"), "cnn");
        let other_case = channel(Some("revolt.us"), "Something else");
        let ambiguous = channel(None, "BBC One");
        let no_match = channel(Some("nope.us"), "Nope");
        let channels = [
            exact.clone(),
            no_tvg.clone(),
            empty_tvg.clone(),
            unknown_tvg.clone(),
            other_case.clone(),
            ambiguous,
            no_match,
        ];

        let map = match_guide_channels(&channels, &guide).by_id;

        assert_eq!(map["cnn.us"], vec![exact.0, no_tvg.0, unknown_tvg.0]);
        assert_eq!(map["canaluno.co"], vec![empty_tvg.0]);
        assert_eq!(map["Revolt.us"], vec![other_case.0]);
        assert!(!map.contains_key("bbcone.uk") && !map.contains_key("bbcone.hd.uk"));
        // Unknown ids are still tried verbatim, like before.
        assert_eq!(map["nope.us"].len(), 1);
        assert_eq!(map.len(), 6);
    }

    #[test]
    fn a_guide_without_channel_elements_still_matches_exact_tvg_ids() {
        let exact = channel(Some("ch1"), "Channel 1");
        let map =
            match_guide_channels(&[exact.clone(), channel(None, "Channel 2")], &[])
                .by_id;
        assert_eq!(map.len(), 1);
        assert_eq!(map["ch1"], vec![exact.0]);
    }

    #[test]
    fn names_match_without_accents() {
        assert_eq!(
            normalize_channel_name("Canal Película HD"),
            normalize_channel_name("CANAL PELICULA hd")
        );
        let guide = [guide_channel("DePelicula.mx", &["De Película"])];
        let plain = channel(None, "DE PELICULA");
        let accented = channel(Some("unknown.mx"), "Télé Película");
        let map = match_guide_channels(&[plain.clone(), accented], &guide).by_id;
        assert_eq!(map["DePelicula.mx"], vec![plain.0]);
    }

    #[test]
    fn placeholder_schedules_dont_make_a_name_ambiguous() {
        let guide = [
            guide_channel("Canal12.sv", &["Canal 12"]),
            guide_channel("Movie.Dummy.us.identity.1", &["Canal 12"]),
            guide_channel("247.canal12", &["Canal 12"]),
            guide_channel("evt.filler.2", &["Filler"]),
        ];
        let real = channel(None, "Canal 12");
        let filler_only = channel(None, "Filler");
        let map = match_guide_channels(&[real.clone(), filler_only.clone()], &guide);
        assert_eq!(map.by_id["Canal12.sv"], vec![real.0]);
        // A placeholder that's the only one with the name still matches.
        assert_eq!(map.by_id["evt.filler.2"], vec![filler_only.0]);
        assert!(
            map.shared_names
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_shared_name_goes_to_the_guide_channel_with_programmes() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (news, sports) = (Uuid::new_v4(), Uuid::new_v4());
        let rows: Vec<db::Media> = [(news, "Canal 12"), (sports, "Deportes")]
            .into_iter()
            .map(|(id, title)| db::Media {
                id,
                title: title.into(),
                kind: db::MediaKind::TvChannel,
                ..Default::default()
            })
            .collect();
        db::Media::upsert(&ctx.db, &rows)
            .await
            .unwrap();
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/guide.xml");
            then.status(200)
                .body(
                    r#"<?xml version="1.0"?><tv>
<channel id="Canal12.sv"><display-name>Canal 12</display-name></channel>
<channel id="Canal12HD.sv"><display-name>Canal 12</display-name></channel>
<channel id="Deportes.mx"><display-name>Deportes</display-name></channel>
<channel id="Deportes.us"><display-name>Deportes</display-name></channel>
<programme start="20990101120000 +0000" stop="20990101130000 +0000" channel="Canal12.sv"><title>Noticias</title></programme>
<programme start="20990101120000 +0000" stop="20990101130000 +0000" channel="Deportes.mx"><title>Futbol</title></programme>
<programme start="20990101130000 +0000" stop="20990101140000 +0000" channel="Canal12.sv"><title>Novela</title></programme>
<programme start="20990101120000 +0000" stop="20990101130000 +0000" channel="Deportes.us"><title>Beisbol</title></programme>
</tv>"#,
                );
        });
        let channels = vec![
            (news, None, "Canal 12".to_string()),
            (sports, None, "Deportes".to_string()),
        ];

        let count = stream_import_epg(
            &reqwest::Client::new(),
            &provider.url("/guide.xml"),
            &channels,
            ctx,
        )
        .await
        .unwrap();

        // Canal12HD.sv has no programmes, so the name means Canal12.sv. Both
        // Deportes guide channels have programmes, so that name stays unmatched.
        assert_eq!(count, 2);
        let mut titles = programmes(ctx, news).await;
        titles.sort();
        assert_eq!(titles, vec!["Noticias", "Novela"]);
        assert!(
            programmes(ctx, sports)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn import_attaches_programmes_by_display_name() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let named = Uuid::new_v4();
        db::Media::upsert(
            &ctx.db,
            &[db::Media {
                id: named,
                title: "Telemundo 47 New York".into(),
                kind: db::MediaKind::TvChannel,
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/guide.xml");
            then.status(200)
                .body(
                    r#"<?xml version="1.0"?><tv>
<channel id="TelemundoWNJU.us"><display-name>WNJU</display-name><display-name>TELEMUNDO 47 NEW YORK</display-name></channel>
<programme start="20990101120000 +0000" stop="20990101130000 +0000" channel="TelemundoWNJU.us"><title>Noticias</title></programme>
</tv>"#,
                );
        });
        let channels = vec![(named, None, "Telemundo 47 New York".to_string())];

        let count = stream_import_epg(
            &reqwest::Client::new(),
            &provider.url("/guide.xml"),
            &channels,
            ctx,
        )
        .await
        .unwrap();

        assert_eq!(count, 1);
        assert_eq!(programmes(ctx, named).await, vec!["Noticias"]);
    }

    #[tokio::test]
    async fn the_guides_live_and_repeat_marks_are_kept_as_tags() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let channel = Uuid::new_v4();
        db::Media::upsert(
            &ctx.db,
            &[db::Media {
                id: channel,
                title: "Sport 1".into(),
                kind: db::MediaKind::TvChannel,
                tvg_id: Some("sport1.example".into()),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        let guide = |second: &str| {
            format!(
                r#"<?xml version="1.0"?><tv>
<channel id="sport1.example"><display-name>Sport 1</display-name></channel>
<programme start="20990101120000 +0000" stop="20990101140000 +0000" channel="sport1.example"><title>Home - Away</title><previously-shown/></programme>
<programme start="20990101200000 +0000" stop="20990101220000 +0000" channel="sport1.example"><title>North - South</title>{second}</programme>
</tv>"#
            )
        };
        let channels = vec![(
            channel,
            Some("sport1.example".to_string()),
            "Sport 1".to_string(),
        )];
        for (second, want) in [
            (
                "<live/>",
                vec![("Home - Away", "Repeat"), ("North - South", "Live")],
            ),
            // The next refresh: a mark the guide dropped goes.
            ("", vec![("Home - Away", "Repeat")]),
        ] {
            let provider = httpmock::MockServer::start();
            let body = guide(second);
            provider.mock(|when, then| {
                when.path("/guide.xml");
                then.status(200)
                    .body(body);
            });
            stream_import_epg(
                &reqwest::Client::new(),
                &provider.url("/guide.xml"),
                &channels,
                ctx,
            )
            .await
            .unwrap();
            let got = marks(ctx).await;
            let want: Vec<(String, String)> = want
                .into_iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect();
            assert_eq!(got, want);
        }
    }

    #[tokio::test]
    async fn a_guide_episode_number_is_kept_on_the_programme() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let channel = Uuid::new_v4();
        db::Media::upsert(
            &ctx.db,
            &[db::Media {
                id: channel,
                title: "Drama 1".into(),
                kind: db::MediaKind::TvChannel,
                tvg_id: Some("drama1.example".into()),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/guide.xml");
            then.status(200)
                .body(
                    r#"<?xml version="1.0"?><tv>
<channel id="drama1.example"><display-name>Drama 1</display-name></channel>
<programme start="20990101200000 +0000" stop="20990101210000 +0000" channel="drama1.example"><title>A Drama</title><episode-num system="xmltv_ns">1.4.</episode-num></programme>
</tv>"#,
                );
        });
        stream_import_epg(
            &reqwest::Client::new(),
            &provider.url("/guide.xml"),
            &[(
                channel,
                Some("drama1.example".to_string()),
                "Drama 1".to_string(),
            )],
            ctx,
        )
        .await
        .unwrap();

        let numbers: Vec<(Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT parent_idx, idx FROM media WHERE kind = 'tv_program'",
        )
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(numbers, [(Some(2), Some(5))]);
    }

    #[tokio::test]
    async fn one_guide_channel_feeds_every_matching_channel() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (hd, sd) = (Uuid::new_v4(), Uuid::new_v4());
        let rows: Vec<db::Media> = [(hd, "News HD"), (sd, "News SD")]
            .into_iter()
            .map(|(id, title)| db::Media {
                id,
                title: title.into(),
                kind: db::MediaKind::TvChannel,
                ..Default::default()
            })
            .collect();
        db::Media::upsert(&ctx.db, &rows)
            .await
            .unwrap();
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/guide.xml");
            then.status(200)
                .body(
                    r#"<?xml version="1.0"?><tv>
<programme start="20990101120000 +0000" stop="20990101130000 +0000" channel="News.us"><title>Morning</title></programme>
<programme start="20990101130000 +0000" stop="20990101140000 +0000" channel="News.us"><title>Noon</title></programme>
</tv>"#,
                );
        });
        let channels = vec![
            (hd, Some("News.us".to_string()), "News HD".to_string()),
            (sd, Some("News.us".to_string()), "News SD".to_string()),
        ];

        let count = stream_import_epg(
            &reqwest::Client::new(),
            &provider.url("/guide.xml"),
            &channels,
            ctx,
        )
        .await
        .unwrap();

        assert_eq!(count, 4);
        for channel in [hd, sd] {
            let mut titles = programmes(ctx, channel).await;
            titles.sort();
            assert_eq!(titles, vec!["Morning", "Noon"]);
        }
    }
}

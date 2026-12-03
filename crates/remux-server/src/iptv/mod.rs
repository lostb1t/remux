pub mod m3u;
pub mod vod_versions;
pub mod xmltv;
pub mod xtream;

pub use m3u::{M3uChannel, parse_m3u_stream};
pub use xmltv::{EpgChannel, XmltvItem, parse_xmltv};
pub use xtream::{
    EpisodeEntry, SeriesEntry, VodEntry, fetch_series_entries, fetch_series_episodes,
    fetch_series_list, fetch_vod_entries, fetch_vod_streams, fetch_vod_tmdb,
    fetch_xtream_categories, fetch_xtream_channels,
};

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use chrono::Utc;
use futures::TryStreamExt;
use tokio_util::io::{StreamReader, SyncIoBridge};
use uuid::Uuid;

use crate::{AppContext, db, db::ProgramKind};

/// Lowercase, keep letters and digits, and collapse everything else into
/// single spaces, so "CNN HD" and "cnn-hd" compare equal.
fn normalize_channel_name(name: &str) -> String {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Map each guide channel id to the channels that take its programmes.
///
/// A channel matches by its `tvg_id`: exactly, or else case-insensitively when
/// that points at a single guide channel. A channel whose `tvg_id` is empty or
/// not in the guide falls back to its name, when the normalised name equals a
/// `<display-name>` of exactly one guide channel. Ambiguous names stay
/// unmatched. Without `<channel>` elements only the exact `tvg_id` match runs.
fn match_guide_channels(
    channels: &[(Uuid, Option<String>, String)],
    guide: &[EpgChannel],
) -> HashMap<String, Vec<Uuid>> {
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
    let unique = |ids: Option<&HashSet<&str>>| {
        ids.filter(|ids| ids.len() == 1)
            .and_then(|ids| {
                ids.iter()
                    .next()
                    .map(|id| id.to_string())
            })
    };

    let mut map: HashMap<String, Vec<Uuid>> = HashMap::new();
    for (id, tvg, title) in channels {
        let mut push = |guide_id: String| {
            map.entry(guide_id)
                .or_default()
                .push(*id)
        };
        // The exact tvg_id always matches, as before, even when the guide
        // lists no <channel> elements.
        if let Some(t) = tvg
            .as_deref()
            .filter(|t| !t.is_empty())
        {
            push(t.to_string());
            if guide.is_empty() || guide_ids.contains(t) {
                continue;
            }
        }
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
            .or_else(|| unique(by_name.get(&normalize_channel_name(title))));
        if let Some(guide_id) = fallback {
            push(guide_id);
        }
    }
    map
}

/// Stream-parse an XMLTV EPG, match each programme to channels by tvg_id or
/// display name (see `match_guide_channels`), and upsert in batches of 500.
pub async fn stream_import_epg(
    client: &reqwest::Client,
    url: &str,
    channels: &[(Uuid, Option<String>, String)],
    ctx: &AppContext,
) -> Result<usize> {
    if channels.is_empty() {
        return Ok(0);
    }

    let resp = client
        .get(url)
        .send()
        .await?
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
    let async_reader = StreamReader::new(byte_stream);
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
    let mut channel_map: Option<HashMap<String, Vec<Uuid>>> = None;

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
        let channel_map = channel_map.get_or_insert_with(|| {
            match_guide_channels(channels, &std::mem::take(&mut guide_channels))
        });
        let Some(targets) = channel_map.get(&prog.channel_id) else {
            continue;
        };
        // Clone only for the extra targets; the last one takes the programme.
        let Some((&last, rest)) = targets.split_last() else {
            continue;
        };
        for &channel_id in rest {
            batch.push(programme_media(channel_id, prog.clone()));
        }
        batch.push(programme_media(last, prog));
        total += targets.len();

        if batch.len() >= 500 {
            db::Media::upsert(&ctx.db, &batch).await?;
            batch.clear();
        }
    }

    if !batch.is_empty() {
        db::Media::upsert(&ctx.db, &batch).await?;
        drop(batch);
    }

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

/// Build the `tv_program` row for one guide programme on one channel.
fn programme_media(channel_id: Uuid, prog: xmltv::EpgProgram) -> db::Media {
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
mod tests {
    use super::*;

    fn guide(title: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><tv><programme start="20990101120000 +0000" stop="20990101130000 +0000" channel="ch1"><title>{title}</title></programme></tv>"#
        )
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

        let map = match_guide_channels(&channels, &guide);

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
            match_guide_channels(&[exact.clone(), channel(None, "Channel 2")], &[]);
        assert_eq!(map.len(), 1);
        assert_eq!(map["ch1"], vec![exact.0]);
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

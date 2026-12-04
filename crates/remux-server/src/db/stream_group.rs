use anyhow::Result;
use chrono::Utc;
use remux_sdks::remux::{
    FilterMatchMode, NumericOp, SetOp, SortMediaSourcesMode, StreamCodec, StreamFilter,
    StreamGroupPick, StreamQuality, StreamResolution, StreamRule, format_bitrate_rule,
    format_size_rule, language_label, normalize_lang_code,
};
use sqlx::SqlitePool;
use std::collections::HashSet;
use uuid::Uuid;

use crate::{
    api::MediaStreamType,
    db::{Media, Settings, StreamGroupData},
    stream::StreamInfo,
};

const LEGACY_SETTINGS_KEY: &str = "remux:stream_groups";

#[derive(Debug, Clone)]
pub struct StreamGroup {
    pub id: Uuid,
    pub name: String,
    pub filter: StreamFilter,
    pub priority: i64,
    pub enabled: bool,
    pub hidden: bool,
    /// Set for a pick group, see [`StreamGroupPick`].
    pub pick: Option<StreamGroupPick>,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOutcome {
    Match,
    PassThrough,
    NoMatch,
}

fn bool_to_outcome(hit: bool) -> MatchOutcome {
    if hit {
        MatchOutcome::Match
    } else {
        MatchOutcome::NoMatch
    }
}

impl StreamGroup {
    pub fn display_name(&self) -> String {
        if !self
            .name
            .is_empty()
        {
            return self
                .name
                .clone();
        }
        auto_name(&self.filter)
    }

    fn from_media(m: Media) -> Option<Self> {
        let data = m.stream_group_data?;
        Some(Self {
            id: m.id,
            name: data.name,
            filter: data.filter,
            priority: data.priority,
            enabled: m.enabled,
            hidden: data.hidden,
            pick: data
                .pick
                .and_then(StreamGroupPick::normalized),
            created_at: data.created_at,
        })
    }

    async fn save(&self, db: &SqlitePool) -> Result<()> {
        let data = StreamGroupData {
            name: self
                .name
                .clone(),
            filter: self
                .filter
                .clone(),
            priority: self.priority,
            hidden: self.hidden,
            pick: self.pick,
            created_at: self
                .created_at
                .clone(),
        };
        let data_json = serde_json::to_string(&data)?;
        let now = Utc::now().naive_utc();
        sqlx::query(
            "INSERT INTO media (id, kind, title, enabled, stream_group_data, external_ids, locked_fields, created_at, updated_at)
             VALUES (?, 'stream_group', ?, ?, ?, '{}', '[]', ?, ?)
             ON CONFLICT (id) DO UPDATE SET
                 title = excluded.title,
                 enabled = excluded.enabled,
                 stream_group_data = excluded.stream_group_data,
                 external_ids = COALESCE(media.external_ids, excluded.external_ids),
                 locked_fields = COALESCE(media.locked_fields, '[]'),
                 updated_at = excluded.updated_at",
        )
        .bind(self.id)
        .bind(self.display_name())
        .bind(self.enabled)
        .bind(&data_json)
        .bind(now)
        .bind(now)
        .execute(db)
        .await?;
        Ok(())
    }

    /// One-time migration: reads groups from the legacy settings key and saves them
    /// as media rows. After migration, removes the settings key.
    pub async fn migrate_from_settings(db: &SqlitePool) {
        #[derive(serde::Deserialize)]
        struct Legacy {
            id: Uuid,
            #[serde(default)]
            name: String,
            filter: StreamFilter,
            #[serde(default)]
            priority: i64,
            #[serde(default = "default_true")]
            enabled: bool,
            #[serde(default)]
            hidden: bool,
            #[serde(default)]
            created_at: String,
        }
        fn default_true() -> bool {
            true
        }

        let json = match Settings::get(db, LEGACY_SETTINGS_KEY).await {
            Ok(Some(j)) => j,
            _ => return,
        };
        let legacy: Vec<Legacy> = match serde_json::from_str(&json) {
            Ok(v) => v,
            Err(_) => return,
        };
        for l in legacy {
            let group = StreamGroup {
                id: l.id,
                name: l.name,
                filter: l.filter,
                priority: l.priority,
                enabled: l.enabled,
                hidden: l.hidden,
                pick: None,
                created_at: l.created_at,
            };
            let _ = group
                .save(db)
                .await;
        }
        let _ = sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(LEGACY_SETTINGS_KEY)
            .execute(db)
            .await;
    }

    pub async fn list(db: &SqlitePool) -> Result<Vec<Self>> {
        let rows: Vec<Media> =
            sqlx::query_as("SELECT * FROM media WHERE kind = 'stream_group'")
                .fetch_all(db)
                .await?;
        let mut groups: Vec<Self> = rows
            .into_iter()
            .filter_map(Self::from_media)
            .collect();
        groups.sort_by_key(|g| g.priority);
        Ok(groups)
    }

    /// The groups that currently take part in grouping: none when groups are
    /// switched off in the server configuration, otherwise every group that is
    /// itself enabled.
    pub async fn list_enabled(db: &SqlitePool) -> Result<Vec<Self>> {
        let enabled = Settings::get_config_or_default(db)
            .await
            .stream_groups_enabled
            .unwrap_or(true);
        if !enabled {
            return Ok(vec![]);
        }
        Ok(Self::list(db)
            .await?
            .into_iter()
            .filter(|g| g.enabled)
            .collect())
    }

    pub async fn get_by_id(db: &SqlitePool, id: &Uuid) -> Result<Option<Self>> {
        let row: Option<Media> = sqlx::query_as(
            "SELECT * FROM media WHERE id = ? AND kind = 'stream_group'",
        )
        .bind(id)
        .fetch_optional(db)
        .await?;
        Ok(row.and_then(Self::from_media))
    }

    pub async fn create(
        db: &SqlitePool,
        name: &str,
        filter: StreamFilter,
        priority: i64,
    ) -> Result<Self> {
        Self::create_with_pick(db, name, filter, priority, None).await
    }

    pub async fn create_with_pick(
        db: &SqlitePool,
        name: &str,
        filter: StreamFilter,
        priority: i64,
        pick: Option<StreamGroupPick>,
    ) -> Result<Self> {
        let group = Self {
            id: Uuid::new_v4(),
            name: name.to_string(),
            filter,
            priority,
            enabled: true,
            hidden: false,
            pick: pick.and_then(StreamGroupPick::normalized),
            created_at: Utc::now()
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string(),
        };
        group
            .save(db)
            .await?;
        Ok(group)
    }

    pub async fn update(
        db: &SqlitePool,
        id: &Uuid,
        name: &str,
        filter: StreamFilter,
        priority: i64,
        enabled: bool,
        hidden: bool,
        pick: Option<StreamGroupPick>,
    ) -> Result<Self> {
        let existing = Self::get_by_id(db, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("stream group not found"))?;
        let group = Self {
            id: *id,
            name: name.to_string(),
            filter,
            priority,
            enabled,
            hidden,
            pick: pick.and_then(StreamGroupPick::normalized),
            created_at: existing.created_at,
        };
        group
            .save(db)
            .await?;
        Ok(group)
    }

    pub async fn delete(db: &SqlitePool, id: &Uuid) -> Result<()> {
        Media::delete(db, id).await
    }

    /// Filter a list of media sources by the enabled stream groups.
    ///
    /// Returns one representative source per matching group (the first
    /// match by priority order), plus any unmatched sources when
    /// `show_ungrouped` is true.  When no groups are enabled the original
    /// list is returned unchanged.
    pub async fn filter_sources(
        db: &SqlitePool,
        sources: Vec<Media>,
        show_ungrouped: bool,
    ) -> Vec<Media> {
        match Self::list_enabled(db).await {
            Ok(groups) => Self::lay_out(&groups, sources, &[], show_ungrouped),
            Err(_) => sources,
        }
    }

    fn matches(&self, source: &Media) -> bool {
        source
            .stream_info
            .as_ref()
            .map_or(false, |info| {
                self.match_outcome_with_runtime(
                    info,
                    source
                        .probe_data
                        .as_ref(),
                    source.runtime,
                ) == MatchOutcome::Match
            })
    }

    /// Lays `sources` (already in the list's order) out by `groups`, in
    /// priority order. A plain group lists one entry standing in for all its
    /// matches, which leave the list; a hidden one only removes them. A pick
    /// group lists its first matches themselves, ranked as in `orders` for its
    /// [`StreamGroupPick::order`] (the list's order when absent there), skips
    /// a source an earlier pick already listed or a hidden group removes, and
    /// leaves its other matches in the list. With `show_ungrouped` the sources
    /// no group took follow, in the list's order.
    pub fn lay_out(
        groups: &[StreamGroup],
        sources: Vec<Media>,
        orders: &[(SortMediaSourcesMode, Vec<Media>)],
        show_ungrouped: bool,
    ) -> Vec<Media> {
        if groups.is_empty() {
            return sources;
        }

        let hidden: HashSet<Uuid> = sources
            .iter()
            .filter(|s| {
                groups
                    .iter()
                    .any(|g| {
                        g.hidden
                            && g.pick
                                .is_none()
                            && g.matches(s)
                    })
            })
            .map(|s| s.id)
            .collect();
        let mut result: Vec<Media> = vec![];
        let mut taken: HashSet<Uuid> = HashSet::new();
        let mut picked: HashSet<Uuid> = HashSet::new();

        for group in groups {
            if let Some(pick) = group.pick {
                let ordered = pick
                    .order
                    .and_then(|mode| {
                        orders
                            .iter()
                            .find(|(m, _)| *m == mode)
                    })
                    .map_or(sources.as_slice(), |(_, v)| v.as_slice());
                let name = group.display_name();
                let chosen: Vec<&Media> = ordered
                    .iter()
                    .filter(|s| !hidden.contains(&s.id) && !picked.contains(&s.id))
                    .filter(|s| group.matches(s))
                    .take(usize::from(pick.count))
                    .collect();
                for s in chosen {
                    let mut listed = s.clone();
                    listed.title = format!("{name} · {}", s.title);
                    listed.pick_group = Some(group.id);
                    picked.insert(s.id);
                    taken.insert(s.id);
                    result.push(listed);
                }
                continue;
            }

            let matching: Vec<&Media> = sources
                .iter()
                .filter(|s| group.matches(s))
                .collect();

            if matching.is_empty() {
                continue;
            }

            for s in &matching {
                taken.insert(s.id);
            }

            if !group.hidden {
                // Only the first (highest-priority) match is shown.
                // group_id marks it as a group representative; the real stream
                // UUID stays in best.id so internal probe URLs stay correct.
                let mut best = matching[0].clone();
                best.title = group.display_name();
                best.group_id = Some(group.id);
                result.push(best);
            }
        }

        if show_ungrouped {
            result.extend(
                sources
                    .into_iter()
                    .filter(|s| !taken.contains(&s.id)),
            );
        }

        result
    }
}

/// Filter a list of source Media items using a `StreamFilter`.
/// Sources without `stream_info` (unparseable filename) are kept unchanged.
/// An empty filter (no rules) is a no-op.
pub fn apply_stream_filter(filter: &StreamFilter, sources: Vec<Media>) -> Vec<Media> {
    if filter
        .rules
        .is_empty()
    {
        return sources;
    }
    let temp = StreamGroup {
        id: Uuid::nil(),
        name: String::new(),
        filter: filter.clone(),
        priority: 0,
        enabled: true,
        hidden: false,
        pick: None,
        created_at: String::new(),
    };
    sources
        .into_iter()
        .filter(|s| {
            s.stream_info
                .as_ref()
                .map_or(true, |info| {
                    temp.match_outcome_with_runtime(
                        info,
                        s.probe_data
                            .as_ref(),
                        s.runtime,
                    ) != MatchOutcome::NoMatch
                })
        })
        .collect()
}

/// Language codes that say nothing about the track's actual language.
fn is_unspecified_language(code: &str) -> bool {
    matches!(code, "und" | "mis" | "zxx" | "mul")
}

/// Overall bitrate in bits per second: the probed one, else the stream's size
/// over its runtime (the probed runtime, else the item's `runtime_secs`).
fn effective_bitrate(
    info: &StreamInfo,
    probe_data: Option<&crate::api::MediaSourceInfo>,
    runtime_secs: Option<i64>,
) -> Option<i64> {
    if let Some(bitrate) = probe_data
        .and_then(|p| p.bitrate)
        .filter(|b| *b > 0)
    {
        return Some(bitrate);
    }
    let size = info
        .size
        .or_else(|| probe_data.and_then(|p| p.size))
        .filter(|s| *s > 0)?;
    // Fractional seconds matter for short media; don't truncate them.
    let secs = probe_data
        .and_then(|p| p.run_time_ticks)
        .map(|ticks| ticks as f64 / 10_000_000.0)
        .filter(|s| *s > 0.0)
        .or(runtime_secs
            .filter(|s| *s > 0)
            .map(|s| s as f64))?;
    Some(((size as f64 * 8.0) / secs).round() as i64)
}

impl StreamGroup {
    pub fn match_outcome(
        &self,
        info: &StreamInfo,
        probe_data: Option<&crate::api::MediaSourceInfo>,
    ) -> MatchOutcome {
        self.match_outcome_with_runtime(info, probe_data, None)
    }

    /// [`Self::match_outcome`] with the item's runtime in seconds, which lets
    /// the bitrate rule work out a bitrate for streams that were never probed.
    pub fn match_outcome_with_runtime(
        &self,
        info: &StreamInfo,
        probe_data: Option<&crate::api::MediaSourceInfo>,
        runtime_secs: Option<i64>,
    ) -> MatchOutcome {
        let filter = &self.filter;
        if filter
            .rules
            .is_empty()
        {
            return MatchOutcome::Match;
        }

        // Only the name-based rules need a release name; the others (size,
        // bitrate, cache state, languages, addon) can be judged without one.
        let quality = detect_stream_quality(info);

        let eval = |rule: &StreamRule| -> MatchOutcome {
            match rule {
                StreamRule::Resolution { op, values } => {
                    let Some((resolution, _, _)) = &quality else {
                        return MatchOutcome::PassThrough;
                    };
                    if *resolution == StreamResolution::Other
                        && !values.contains(&StreamResolution::Other)
                    {
                        return MatchOutcome::PassThrough;
                    }
                    let hit = values.contains(resolution);
                    bool_to_outcome(matches!(op, SetOp::In | SetOp::Is) == hit)
                }
                StreamRule::Quality { op, values } => {
                    let Some((_, source, _)) = &quality else {
                        return MatchOutcome::PassThrough;
                    };
                    if *source == StreamQuality::Other
                        && !values.contains(&StreamQuality::Other)
                    {
                        return MatchOutcome::PassThrough;
                    }
                    let hit = values.contains(source);
                    bool_to_outcome(matches!(op, SetOp::In | SetOp::Is) == hit)
                }
                StreamRule::Codec { op, values } => {
                    let Some((_, _, codec)) = &quality else {
                        return MatchOutcome::PassThrough;
                    };
                    if *codec == StreamCodec::Other
                        && !values.contains(&StreamCodec::Other)
                    {
                        return MatchOutcome::PassThrough;
                    }
                    let hit = values.contains(codec);
                    bool_to_outcome(matches!(op, SetOp::In | SetOp::Is) == hit)
                }
                // No probe data → PassThrough: we can't confirm or deny the
                // language, so the source must not be absorbed by the group
                // (which shows only one representative) but also must not be
                // hidden — it stays visible via the ungrouped list.
                StreamRule::AudioLanguage { op, values } => match probe_data {
                    None => MatchOutcome::PassThrough,
                    Some(pd) => {
                        let wanted: Vec<String> = values
                            .iter()
                            .map(|v| normalize_lang_code(v))
                            .collect();
                        let hit = pd
                            .media_streams
                            .iter()
                            .any(|s| {
                                s.type_ == MediaStreamType::Audio
                                    && s.language
                                        .as_deref()
                                        .map_or(false, |l| {
                                            let l = normalize_lang_code(l);
                                            !matches!(
                                                l.as_str(),
                                                "und" | "mis" | "zxx" | "mul"
                                            ) && wanted.contains(&l)
                                        })
                            });
                        bool_to_outcome(matches!(op, SetOp::In | SetOp::Is) == hit)
                    }
                },
                // Unknown size (None) passes through, consistent with Size's
                // original semantics and the AudioLanguage behavior above.
                StreamRule::Size { op, value } => match info.size {
                    None => MatchOutcome::PassThrough,
                    Some(s) => bool_to_outcome(match op {
                        NumericOp::Eq => s == *value,
                        NumericOp::NotEq => s != *value,
                        NumericOp::Gt => s > *value,
                        NumericOp::Lt => s < *value,
                        NumericOp::Gte => s >= *value,
                        NumericOp::Lte => s <= *value,
                    }),
                },
                // Unknown addon (None) passes through, consistent with Size/
                // AudioLanguage above.
                StreamRule::Addon { op, values } => match info.addon_id {
                    None => MatchOutcome::PassThrough,
                    Some(id) => {
                        let hit = values.contains(&id);
                        bool_to_outcome(matches!(op, SetOp::In | SetOp::Is) == hit)
                    }
                },
                // A language is "present" if an embedded track in the probe
                // data or a subtitle the stream advertises has it. Without
                // probe data a miss proves nothing (the embedded tracks are
                // unknown), so it passes through like AudioLanguage.
                StreamRule::SubtitleLanguage { op, values } => {
                    let wanted: Vec<String> = values
                        .iter()
                        .map(|v| normalize_lang_code(v))
                        .collect();
                    let is_wanted = |code: &str| {
                        let code = normalize_lang_code(code);
                        !is_unspecified_language(&code) && wanted.contains(&code)
                    };
                    let embedded_hit = probe_data.is_some_and(|pd| {
                        pd.media_streams
                            .iter()
                            .any(|s| {
                                s.type_ == MediaStreamType::Subtitle
                                    && s.language
                                        .as_deref()
                                        .is_some_and(&is_wanted)
                            })
                    });
                    let advertised_hit = info
                        .subtitles
                        .iter()
                        .any(|s| {
                            s.lang
                                .as_deref()
                                .is_some_and(&is_wanted)
                        });
                    let hit = embedded_hit || advertised_hit;
                    if !hit && probe_data.is_none() {
                        MatchOutcome::PassThrough
                    } else {
                        bool_to_outcome(matches!(op, SetOp::In | SetOp::Is) == hit)
                    }
                }
                // Unknown bitrate passes through, like Size and AudioLanguage.
                StreamRule::Bitrate { op, value } => {
                    match effective_bitrate(info, probe_data, runtime_secs) {
                        None => MatchOutcome::PassThrough,
                        Some(b) => bool_to_outcome(match op {
                            NumericOp::Eq => b == *value,
                            NumericOp::NotEq => b != *value,
                            NumericOp::Gt => b > *value,
                            NumericOp::Lt => b < *value,
                            NumericOp::Gte => b >= *value,
                            NumericOp::Lte => b <= *value,
                        }),
                    }
                }
                // No cache information (HTTP, IPTV, ...) passes through
                // rather than counting as "not cached".
                StreamRule::Cached { value } => match info.service_cached {
                    None => MatchOutcome::PassThrough,
                    Some(cached) => bool_to_outcome(cached == *value),
                },
            }
        };

        let outcomes: Vec<MatchOutcome> = filter
            .rules
            .iter()
            .map(eval)
            .collect();
        match filter.match_mode {
            FilterMatchMode::All => {
                if outcomes
                    .iter()
                    .any(|o| matches!(o, MatchOutcome::NoMatch))
                {
                    MatchOutcome::NoMatch
                } else if outcomes
                    .iter()
                    .any(|o| matches!(o, MatchOutcome::PassThrough))
                {
                    MatchOutcome::PassThrough
                } else {
                    MatchOutcome::Match
                }
            }
            FilterMatchMode::Any => {
                if outcomes
                    .iter()
                    .any(|o| matches!(o, MatchOutcome::Match))
                {
                    MatchOutcome::Match
                } else {
                    MatchOutcome::NoMatch
                }
            }
        }
    }

    fn candidates_for_group(group: &StreamGroup, raw_sources: &[Media]) -> Vec<Media> {
        let mut v: Vec<Media> = raw_sources
            .iter()
            .filter(|s| {
                s.stream_info
                    .as_ref()
                    .map_or(false, |info| {
                        group.match_outcome_with_runtime(
                            info,
                            s.probe_data
                                .as_ref(),
                            s.runtime,
                        ) == MatchOutcome::Match
                    })
            })
            .cloned()
            .collect();
        v.sort_by_key(|s| {
            s.idx
                .unwrap_or(0)
        });
        v
    }

    /// Returns all raw sources matching this group for the given parent item,
    /// sorted by idx. Used by PlaybackInfo for group-scoped probe fallback.
    pub async fn streams_for(
        db: &SqlitePool,
        group_id: &Uuid,
        parent_id: &Uuid,
        scope: Option<std::sync::Arc<[Uuid]>>,
    ) -> Result<Vec<Media>> {
        let group = Self::get_by_id(db, group_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("stream group not found"))?;
        let mut parent = Media::get_by_id(db, parent_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("parent item not found"))?;
        parent.stream_scope = scope;
        let raw = parent
            .streams(db)
            .await?;
        let raw = if raw.is_empty() { vec![parent] } else { raw };
        Ok(Self::candidates_for_group(&group, &raw))
    }

    /// Returns streams from all enabled groups that come after `current_group_id`
    /// in priority order, concatenated. Used to extend the probe fallback pool
    /// so that exhausting one group cascades into the next.
    pub async fn streams_for_groups_after(
        db: &SqlitePool,
        current_group_id: &Uuid,
        parent_id: &Uuid,
        scope: Option<std::sync::Arc<[Uuid]>>,
    ) -> Result<Vec<Media>> {
        Ok(
            Self::streams_per_group_after(db, current_group_id, parent_id, scope)
                .await?
                .into_iter()
                .flatten()
                .collect(),
        )
    }

    /// [`Self::streams_for_groups_after`] kept per group, in priority order,
    /// so a caller can order the streams within each group without mixing
    /// the groups.
    pub async fn streams_per_group_after(
        db: &SqlitePool,
        current_group_id: &Uuid,
        parent_id: &Uuid,
        scope: Option<std::sync::Arc<[Uuid]>>,
    ) -> Result<Vec<Vec<Media>>> {
        let groups = Self::list_enabled(db).await?;
        let mut parent = Media::get_by_id(db, parent_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("parent item not found"))?;
        parent.stream_scope = scope;
        let raw = parent
            .streams(db)
            .await?;
        let raw = if raw.is_empty() { vec![parent] } else { raw };

        let mut result = vec![];
        let mut found = false;
        for group in &groups {
            if !found {
                if group.id == *current_group_id {
                    found = true;
                }
                continue;
            }
            // A pick group lists sources rather than standing in for them,
            // so it has no share in a group's fallback.
            if group
                .pick
                .is_none()
            {
                result.push(Self::candidates_for_group(group, &raw));
            }
        }
        Ok(result)
    }
}

/// Picks the lowest of hunch's screen-size candidates.
///
/// Filenames like "UHD BluRay 1080p ... x265" parse to multiple screen_size
/// hits (hunch maps the bare word "UHD" to 2160p in addition to the literal
/// 1080p token) because "UHD BluRay" credits the source disc, not the encode
/// resolution. Encoders only ever downscale from source, never label a
/// downscaled encode with a higher resolution, so the smaller candidate is
/// always the real encode resolution when they disagree.
/// Parse a stream's filename/name into (resolution, quality source, codec)
/// hints, the same way group filter matching does. Returns `None` when there
/// is nothing to parse (no filename/name at all, or hunch found nothing
/// usable) — callers treat that as "unknown", not "worst".
pub(crate) fn detect_stream_quality(
    info: &StreamInfo,
) -> Option<(StreamResolution, StreamQuality, StreamCodec)> {
    let raw = info
        .filename
        .as_deref()
        .or(info
            .name
            .as_deref())?;

    let candidates: Vec<&str> = if raw.contains('\n') {
        raw.lines()
            .filter(|l| {
                !l.trim()
                    .is_empty()
            })
            .collect()
    } else {
        vec![raw]
    };

    let (best_raw, best) = candidates
        .iter()
        .map(|s| (*s, hunch::hunch(s)))
        .max_by_key(|(_, p)| {
            (p.screen_size()
                .is_some() as u8)
                + (p.source()
                    .is_some() as u8)
        })?;

    let resolution = normalized_screen_size(&best, best_raw)
        .as_deref()
        .and_then(StreamResolution::from_hunch)
        .unwrap_or(StreamResolution::Other);
    let source = {
        let s = canonical_source(&best);
        if s == StreamQuality::Other {
            fallback_source(raw)
        } else {
            s
        }
    };
    let codec = best
        .video_codec()
        .and_then(StreamCodec::from_hunch)
        .unwrap_or(StreamCodec::Other);

    Some((resolution, source, codec))
}

/// Coarse pre-probe "how good does this look" weight — higher is better.
/// Used only to choose probe attempt order before real technical specs are
/// available. It must not be used to mutate the persisted addon source order.
pub(crate) trait PreProbeQualityExt {
    fn quality_weight(&self) -> (u8, u8);
}

/// Release-source weight — higher is better — shared by the pre-probe
/// candidate ordering (`quality_weight`) and the post-probe capability rank
/// (`device_profile::capability_rank`), so "remux beats BluRay beats WEB-DL"
/// means the same thing in both places.
pub(crate) fn source_quality_weight(quality: &StreamQuality) -> u8 {
    match quality {
        StreamQuality::BluRayRemux => 6,
        StreamQuality::BluRay => 5,
        StreamQuality::WebDl => 4,
        StreamQuality::WebRip => 3,
        StreamQuality::Hdtv => 2,
        StreamQuality::Dvd => 1,
        StreamQuality::Tv | StreamQuality::Other => 0,
    }
}

fn resolution_weight(resolution: &StreamResolution) -> u8 {
    match resolution {
        StreamResolution::R2160p => 5,
        StreamResolution::R1080p => 4,
        StreamResolution::R720p => 3,
        StreamResolution::R480p => 2,
        StreamResolution::R360p => 1,
        StreamResolution::Other => 0,
    }
}

/// Same filename-derived source-quality weight as `quality_weight`, usable
/// wherever only a `StreamInfo` (not a full `Media` row) is on hand — e.g.
/// scoring an already-probed `MediaSourceInfo` in `device_profile.rs`.
pub(crate) fn detect_source_quality_weight(info: Option<&StreamInfo>) -> u8 {
    info.and_then(detect_stream_quality)
        .map(|(_resolution, quality, _codec)| source_quality_weight(&quality))
        .unwrap_or(0)
}

impl PreProbeQualityExt for Media {
    fn quality_weight(&self) -> (u8, u8) {
        let Some((resolution, quality, _codec)) = self
            .stream_info
            .as_ref()
            .and_then(detect_stream_quality)
        else {
            return (0, 0);
        };
        (
            resolution_weight(&resolution),
            source_quality_weight(&quality),
        )
    }
}

/// The release's resolution as a standard tag (`1080p`), tolerant of cropped
/// encodes. A wide film is stored with its black bars cut off, so a 1080p
/// release is routinely 1920x800 or 1918x798 and hunch reports a tag like
/// `804p` (it only ever derives one from a `WxH` in the name). The width is
/// what names the class, so that `WxH` is read instead. Standard tags are
/// returned as hunch gave them.
pub(crate) fn normalized_screen_size(
    parsed: &hunch::HunchResult,
    raw: &str,
) -> Option<String> {
    let tag = min_screen_size(parsed);
    if let Some(tag) = tag.filter(|t| StreamResolution::from_hunch(t).is_some()) {
        return Some(tag.to_owned());
    }
    if let Some(width) = dimensions_in(raw).map(|(width, _)| width)
        && let Some(class) = resolution_class_for_width(width)
    {
        return Some(class.to_owned());
    }
    tag.map(str::to_owned)
}

/// A `1920x800`-style size in a release name, as (width, height).
fn dimensions_in(raw: &str) -> Option<(u32, u32)> {
    static SIZE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(\d{3,4})\s?[x\u{00d7}]\s?(\d{3,4})\b").unwrap()
    });
    SIZE.captures_iter(raw)
        .filter_map(|c| {
            let width = c[1]
                .parse::<u32>()
                .ok()?;
            let height = c[2]
                .parse::<u32>()
                .ok()?;
            ((320..=8192).contains(&width)
                && (200..=4320).contains(&height)
                && width > height)
                .then_some((width, height))
        })
        .next()
}

/// Resolution class a frame width belongs to. Heights vary with the aspect
/// ratio and cropping, widths do not.
pub(crate) fn resolution_class_for_width(width: u32) -> Option<&'static str> {
    match width {
        3700.. => Some("2160p"),
        1850.. => Some("1080p"),
        1200.. => Some("720p"),
        700.. => Some("480p"),
        480.. => Some("360p"),
        _ => None,
    }
}

pub(crate) fn min_screen_size<'a>(parsed: &'a hunch::HunchResult) -> Option<&'a str> {
    parsed
        .all(hunch::Property::ScreenSize)
        .into_iter()
        .min_by_key(|s| {
            s.trim_end_matches(['p', 'i'])
                .parse::<u32>()
                .unwrap_or(u32::MAX)
        })
}

fn auto_name(filter: &StreamFilter) -> String {
    let parts: Vec<String> = filter
        .rules
        .iter()
        .filter_map(|r| {
            let labels: Vec<String> = match r {
                StreamRule::Resolution { values, .. } => values
                    .iter()
                    .map(|v| v.label())
                    .map(str::to_owned)
                    .collect(),
                StreamRule::Quality { values, .. } => values
                    .iter()
                    .map(|v| v.label())
                    .map(str::to_owned)
                    .collect(),
                StreamRule::Codec { values, .. } => values
                    .iter()
                    .map(|v| v.label())
                    .map(str::to_owned)
                    .collect(),
                StreamRule::AudioLanguage { values, .. } => values
                    .iter()
                    .map(|c| language_label(c))
                    .collect(),
                StreamRule::Size { op, value } => vec![format_size_rule(*op, *value)],
                StreamRule::Addon { values, .. } => {
                    if values.len() == 1 {
                        vec!["1 addon".to_string()]
                    } else {
                        vec![format!("{} addons", values.len())]
                    }
                }
                StreamRule::SubtitleLanguage { values, .. } => values
                    .iter()
                    .map(|c| format!("{} subs", language_label(c)))
                    .collect(),
                StreamRule::Bitrate { op, value } => {
                    vec![format_bitrate_rule(*op, *value)]
                }
                StreamRule::Cached { value } => {
                    vec![if *value { "Cached" } else { "Uncached" }.to_string()]
                }
            };
            if labels.is_empty() {
                None
            } else {
                Some(labels.join("/"))
            }
        })
        .collect();
    if parts.is_empty() {
        "All streams".to_string()
    } else {
        parts.join(" · ")
    }
}

fn canonical_source(parsed: &hunch::HunchResult) -> StreamQuality {
    let other = parsed.other();
    let is_remux = other.contains(&"Remux");
    let is_rip = other.contains(&"Rip");
    let Some(source) = parsed.source() else {
        // No source keyword — remux is always Blu-ray regardless
        return if is_remux {
            StreamQuality::BluRayRemux
        } else {
            StreamQuality::Other
        };
    };
    match source {
        "Web" if is_rip => StreamQuality::WebRip,
        "Web" => StreamQuality::WebDl,
        "Blu-ray" | "Ultra HD Blu-ray" if is_remux => StreamQuality::BluRayRemux,
        "Blu-ray" | "Ultra HD Blu-ray" => StreamQuality::BluRay,
        "HDTV" => StreamQuality::Hdtv,
        "DVD" => StreamQuality::Dvd,
        "TV" => StreamQuality::Tv,
        _ => StreamQuality::Other,
    }
}

/// Fallback source detection via case-insensitive substring search.
/// Used when hunch fails to identify the source (e.g. "WEBRip-AVC" or
/// space-delimited multi-language filenames where hunch loses the token).
fn fallback_source(raw: &str) -> StreamQuality {
    let lower = raw.to_lowercase();
    if lower.contains("webrip") || lower.contains("web-rip") {
        StreamQuality::WebRip
    } else if lower.contains("web-dl") || lower.contains("webdl") {
        StreamQuality::WebDl
    } else if lower.contains("remux") {
        StreamQuality::BluRayRemux
    } else if lower.contains("bluray") || lower.contains("blu-ray") {
        StreamQuality::BluRay
    } else if lower.contains("hdtv") {
        StreamQuality::Hdtv
    } else if lower.contains("dvdrip") {
        StreamQuality::Dvd
    } else {
        StreamQuality::Other
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cropped_encodes_are_classed_by_their_width() {
        let resolution = |name: &str| {
            detect_stream_quality(&info(name))
                .expect("parseable")
                .0
        };
        // Real names from a library: anamorphic crops of 1080p.
        assert_eq!(
            resolution(
                "[Kawaiika-Raws] The Animatrix 09 [BDRip 1920x804 HEVC FLAC].mkv"
            ),
            StreamResolution::R1080p
        );
        assert_eq!(
            resolution(
                "[AnimeRG] The Animatrix - 09 - Matriculated (BD 1918x798 x264 AAC 6 CH) [Dual Audio].mkv"
            ),
            StreamResolution::R1080p
        );
        assert_eq!(
            resolution("[Netaro] The Animatrix 01 [BDRip 1920x798 HEVC FLAC].mkv"),
            StreamResolution::R1080p
        );
        // Other classes by width, and a standard tag is left alone.
        assert_eq!(
            resolution("Film.2020.3840x1600.BluRay.x265.mkv"),
            StreamResolution::R2160p
        );
        assert_eq!(
            resolution("Film.2020.1280x536.WEB-DL.x264.mkv"),
            StreamResolution::R720p
        );
        assert_eq!(
            resolution("Film.2020.1080p.BluRay.x264.mkv"),
            StreamResolution::R1080p
        );
    }

    #[test]
    fn dimensions_in_ignores_things_that_are_not_a_frame_size() {
        assert_eq!(dimensions_in("Show 2x10 720p"), None);
        assert_eq!(dimensions_in("x264 1080p"), None);
        assert_eq!(dimensions_in("Film [1920x1080]"), Some((1920, 1080)));
        assert_eq!(dimensions_in("Film 1920 x 800"), Some((1920, 800)));
    }

    use super::*;
    use crate::stream::StreamDescriptor;

    #[tokio::test]
    async fn switching_groups_off_leaves_their_own_settings_alone() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        StreamGroup::create(db, "1080p", StreamFilter::default(), 0)
            .await
            .unwrap();
        assert_eq!(
            StreamGroup::list_enabled(db)
                .await
                .unwrap()
                .len(),
            1
        );

        let mut config = Settings::get_config_or_default(db).await;
        config.stream_groups_enabled = Some(false);
        Settings::set_config(db, &config)
            .await
            .unwrap();
        assert!(
            StreamGroup::list_enabled(db)
                .await
                .unwrap()
                .is_empty()
        );
        let all = StreamGroup::list(db)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].enabled, "the group's own flag must not change");

        config.stream_groups_enabled = Some(true);
        Settings::set_config(db, &config)
            .await
            .unwrap();
        assert_eq!(
            StreamGroup::list_enabled(db)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    fn group_1080p_bluray() -> StreamGroup {
        StreamGroup {
            id: Uuid::nil(),
            pick: None,
            name: "1080p · Blu-ray".to_string(),
            filter: StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![
                    StreamRule::Resolution {
                        op: SetOp::In,
                        values: vec![StreamResolution::R1080p],
                    },
                    StreamRule::Quality {
                        op: SetOp::In,
                        values: vec![StreamQuality::BluRay, StreamQuality::BluRayRemux],
                    },
                ],
            },
            priority: 0,
            enabled: true,
            hidden: false,
            created_at: String::new(),
        }
    }

    fn info(filename: &str) -> StreamInfo {
        StreamInfo {
            descriptor: StreamDescriptor::default(),
            filename: Some(filename.to_string()),
            ..Default::default()
        }
    }

    // "UHD BluRay" credits the source disc; the explicit "1080p" token is the
    // real encode resolution. These are real filenames that were falling
    // through to Ungrouped before min_screen_size() was introduced.
    #[test]
    fn uhd_bluray_source_with_explicit_1080p_matches_1080p_group() {
        let group = group_1080p_bluray();
        assert_eq!(
            group.match_outcome(
                &info(
                    "The Martian 2015 Extended Cut UHD BluRay 1080p DD Atmos 5 1 DoVi HDR10 x265-SM737.mkv"
                ),
                None
            ),
            MatchOutcome::Match
        );
        assert_eq!(
            group.match_outcome(
                &info(
                    "The.Housemaid.2025.UHD.BluRay.1080p.DD+Atmos.5.1.DoVi.HDR10+.x265-SM737.mkv"
                ),
                None
            ),
            MatchOutcome::Match
        );
        assert_eq!(
            group.match_outcome(
                &info(
                    "The Housemaid 2025 REPACK UHD BluRay 1080p DD Atmos 5 1 DoVi HDR10 x265-SM737.mkv"
                ),
                None
            ),
            MatchOutcome::Match
        );
    }

    #[test]
    fn genuine_2160p_release_does_not_match_1080p_group() {
        let group = group_1080p_bluray();
        assert_eq!(
            group.match_outcome(
                &info(
                    "The Martian 2015 UHD BluRay 2160p HDR10 DoVi Atmos x265-GROUP.mkv"
                ),
                None
            ),
            MatchOutcome::NoMatch
        );
    }

    fn group_audio_lang(op: SetOp, values: &[&str]) -> StreamGroup {
        StreamGroup {
            id: Uuid::nil(),
            pick: None,
            name: "audio".to_string(),
            filter: StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![StreamRule::AudioLanguage {
                    op,
                    values: values
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                }],
            },
            priority: 0,
            enabled: true,
            hidden: false,
            created_at: String::new(),
        }
    }

    fn probe_with_langs(langs: &[&str]) -> crate::api::MediaSourceInfo {
        use crate::api::MediaStream;
        let media_streams = langs
            .iter()
            .map(|l| MediaStream {
                type_: MediaStreamType::Audio,
                language: Some(l.to_string()),
                ..Default::default()
            })
            .collect();
        crate::api::MediaSourceInfo {
            media_streams,
            ..Default::default()
        }
    }

    #[test]
    fn audio_lang_matches_when_listed() {
        let group = group_audio_lang(SetOp::Is, &["rus"]);
        let probe = probe_with_langs(&["rus"]);
        assert_eq!(
            group.match_outcome(&info("a.mkv"), Some(&probe)),
            MatchOutcome::Match
        );
    }

    #[test]
    fn audio_lang_rejects_when_language_differs() {
        let group = group_audio_lang(SetOp::Is, &["rus"]);
        let probe = probe_with_langs(&["eng"]);
        assert_eq!(
            group.match_outcome(&info("a.mkv"), Some(&probe)),
            MatchOutcome::NoMatch
        );
    }

    // An unprobed source passes through (not absorbed by the group, but stays
    // visible via ungrouped). This matches the Size rule's None behavior.
    #[test]
    fn audio_lang_unprobed_is_passthrough() {
        let group = group_audio_lang(SetOp::Is, &["rus"]);
        assert_eq!(
            group.match_outcome(&info("a.mkv"), None),
            MatchOutcome::PassThrough
        );
    }

    #[test]
    fn audio_lang_case_insensitive_and_any_track() {
        let group = group_audio_lang(SetOp::In, &["rus"]);
        assert_eq!(
            group.match_outcome(&info("a.mkv"), Some(&probe_with_langs(&["RUS"]))),
            MatchOutcome::Match
        );
        assert_eq!(
            group.match_outcome(
                &info("a.mkv"),
                Some(&probe_with_langs(&["eng", "rus"]))
            ),
            MatchOutcome::Match
        );
    }

    #[test]
    fn audio_lang_isnot_inverts() {
        let group = group_audio_lang(SetOp::NotIn, &["rus"]);
        assert_eq!(
            group.match_outcome(&info("a.mkv"), Some(&probe_with_langs(&["rus"]))),
            MatchOutcome::NoMatch
        );
        assert_eq!(
            group.match_outcome(&info("a.mkv"), Some(&probe_with_langs(&["eng"]))),
            MatchOutcome::Match
        );
    }

    // Special "no-linguistic-content" codes are treated as no language.
    #[test]
    fn audio_lang_ignores_special_codes() {
        let group = group_audio_lang(SetOp::Is, &["rus"]);
        assert_eq!(
            group.match_outcome(&info("a.mkv"), Some(&probe_with_langs(&["und"]))),
            MatchOutcome::NoMatch
        );
        assert_eq!(
            group.match_outcome(&info("a.mkv"), Some(&probe_with_langs(&["mul"]))),
            MatchOutcome::NoMatch
        );
    }

    #[test]
    fn resolution_group_passes_through_source_without_filename() {
        let group = StreamGroup {
            id: Uuid::nil(),
            name: "1080p".to_string(),
            filter: StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![StreamRule::Resolution {
                    op: SetOp::In,
                    values: vec![StreamResolution::R1080p],
                }],
            },
            priority: 0,
            enabled: true,
            hidden: false,
            pick: None,
            created_at: String::new(),
        };
        let si = StreamInfo {
            descriptor: StreamDescriptor::default(),
            filename: None,
            name: None,
            ..Default::default()
        };
        assert_eq!(group.match_outcome(&si, None), MatchOutcome::PassThrough);
    }

    // Mixed filter (All): Resolution Match + AudioLanguage PassThrough → PassThrough.
    // The source is not confidently Russian, so it must NOT be shown as the group
    // representative, but it must also stay visible via ungrouped.
    #[test]
    fn audio_lang_combined_with_resolution_passes_through_in_all_mode() {
        let group = StreamGroup {
            id: Uuid::nil(),
            pick: None,
            name: "1080p · rus".to_string(),
            filter: StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![
                    StreamRule::Resolution {
                        op: SetOp::In,
                        values: vec![StreamResolution::R1080p],
                    },
                    StreamRule::AudioLanguage {
                        op: SetOp::Is,
                        values: vec!["rus".to_string()],
                    },
                ],
            },
            priority: 0,
            enabled: true,
            hidden: false,
            created_at: String::new(),
        };
        assert_eq!(
            group.match_outcome(&info("Movie.2024.1080p.BluRay.mkv"), None),
            MatchOutcome::PassThrough
        );
    }

    // Any mode: PassThrough is NOT a success. AudioLanguage PassThrough OR
    // Quality NoMatch → NoMatch (no confident match on any rule).
    #[test]
    fn audio_lang_passthrough_is_not_a_success_in_any_mode() {
        let group = StreamGroup {
            id: Uuid::nil(),
            pick: None,
            name: "rus or bluray".to_string(),
            filter: StreamFilter {
                match_mode: FilterMatchMode::Any,
                rules: vec![
                    StreamRule::AudioLanguage {
                        op: SetOp::Is,
                        values: vec!["rus".to_string()],
                    },
                    StreamRule::Quality {
                        op: SetOp::In,
                        values: vec![StreamQuality::BluRay],
                    },
                ],
            },
            priority: 0,
            enabled: true,
            hidden: false,
            created_at: String::new(),
        };
        // WEBRip → Quality NoMatch, AudioLanguage PassThrough (no probe) → NoMatch.
        assert_eq!(
            group.match_outcome(&info("Movie.2024.1080p.WEBRip.mkv"), None),
            MatchOutcome::NoMatch
        );
    }

    fn group_size(op: NumericOp, value: i64) -> StreamGroup {
        StreamGroup {
            id: Uuid::nil(),
            name: "size".to_string(),
            filter: StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![StreamRule::Size { op, value }],
            },
            priority: 0,
            enabled: true,
            hidden: false,
            pick: None,
            created_at: String::new(),
        }
    }

    fn info_with_size(filename: &str, size: Option<i64>) -> StreamInfo {
        StreamInfo {
            descriptor: StreamDescriptor::default(),
            filename: Some(filename.to_string()),
            size,
            ..Default::default()
        }
    }

    #[test]
    fn size_gt_matches_large_release() {
        let group = group_size(NumericOp::Gt, 20_000_000_000);
        assert_eq!(
            group.match_outcome(
                &info_with_size("Movie.2024.1080p.BluRay.mkv", Some(35_000_000_000)),
                None
            ),
            MatchOutcome::Match
        );
    }

    #[test]
    fn size_gt_rejects_small_release() {
        let group = group_size(NumericOp::Gt, 20_000_000_000);
        assert_eq!(
            group.match_outcome(
                &info_with_size("Movie.2024.1080p.WEBRip.mkv", Some(2_000_000_000)),
                None
            ),
            MatchOutcome::NoMatch
        );
    }

    // HTTP/debrid/IPTV sources almost never report a size. Unknown size passes
    // through (PassThrough) so they stay visible via the ungrouped list.
    #[test]
    fn size_unknown_is_passthrough() {
        let group = group_size(NumericOp::Gt, 20_000_000_000);
        assert_eq!(
            group.match_outcome(&info_with_size("Movie.2024.1080p.mkv", None), None),
            MatchOutcome::PassThrough
        );
    }

    #[test]
    fn size_ops_eq_not_eq_lt() {
        let v = 5_000_000_000;
        assert_eq!(
            group_size(NumericOp::Eq, v)
                .match_outcome(&info_with_size("a.mkv", Some(v)), None),
            MatchOutcome::Match
        );
        assert_eq!(
            group_size(NumericOp::Eq, v)
                .match_outcome(&info_with_size("a.mkv", Some(v + 1)), None),
            MatchOutcome::NoMatch
        );
        assert_eq!(
            group_size(NumericOp::NotEq, v)
                .match_outcome(&info_with_size("a.mkv", Some(v + 1)), None),
            MatchOutcome::Match
        );
        assert_eq!(
            group_size(NumericOp::Lt, v)
                .match_outcome(&info_with_size("a.mkv", Some(v - 1)), None),
            MatchOutcome::Match
        );
    }

    #[test]
    fn size_combined_with_resolution_all() {
        let group = StreamGroup {
            id: Uuid::nil(),
            pick: None,
            name: "1080p · big".to_string(),
            filter: StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![
                    StreamRule::Resolution {
                        op: SetOp::In,
                        values: vec![StreamResolution::R1080p],
                    },
                    StreamRule::Size {
                        op: NumericOp::Gt,
                        value: 20_000_000_000,
                    },
                ],
            },
            priority: 0,
            enabled: true,
            hidden: false,
            created_at: String::new(),
        };
        assert_eq!(
            group.match_outcome(
                &info_with_size("Movie.2024.1080p.BluRay.mkv", Some(35_000_000_000)),
                None
            ),
            MatchOutcome::Match
        );
        assert_eq!(
            group.match_outcome(
                &info_with_size("Movie.2024.1080p.WEBRip.mkv", Some(1_000_000_000)),
                None
            ),
            MatchOutcome::NoMatch
        );
        assert_eq!(
            group.match_outcome(
                &info_with_size("Movie.2024.720p.BluRay.mkv", Some(35_000_000_000)),
                None
            ),
            MatchOutcome::NoMatch
        );
    }

    // --- detect_stream_quality / quality_weight (pre-probe ordering) ---

    #[test]
    fn detect_stream_quality_parses_resolution_and_quality_from_filename() {
        let (resolution, quality, _codec) = detect_stream_quality(&info(
            "The Martian 2015 UHD BluRay 2160p HDR10 DoVi Atmos x265-GROUP.mkv",
        ))
        .expect("expected a parseable filename");
        assert_eq!(resolution, StreamResolution::R2160p);
        assert_eq!(quality, StreamQuality::BluRay);

        let (resolution, quality, _codec) =
            detect_stream_quality(&info("Movie.2024.1080p.WEBRip.mkv"))
                .expect("expected a parseable filename");
        assert_eq!(resolution, StreamResolution::R1080p);
        assert_eq!(quality, StreamQuality::WebRip);
    }

    #[test]
    fn detect_stream_quality_returns_none_without_filename_or_name() {
        let info = StreamInfo {
            descriptor: StreamDescriptor::default(),
            ..Default::default()
        };
        assert!(detect_stream_quality(&info).is_none());
    }

    fn stream_media(filename: Option<&str>) -> Media {
        Media {
            stream_info: filename.map(|f| info(f)),
            ..Default::default()
        }
    }

    #[test]
    fn quality_weight_ranks_2160p_above_1080p_above_720p() {
        let m2160 = stream_media(Some(
            "The Martian 2015 UHD BluRay 2160p HDR10 DoVi Atmos x265-GROUP.mkv",
        ));
        let m1080 = stream_media(Some("Movie.2024.1080p.WEBRip.mkv"));
        let m720 = stream_media(Some("Movie.2024.720p.WEBRip.mkv"));
        assert!(m2160.quality_weight() > m1080.quality_weight());
        assert!(m1080.quality_weight() > m720.quality_weight());
    }

    #[test]
    fn quality_weight_ranks_bluray_above_webdl_above_webrip() {
        let bluray = stream_media(Some(
            "The Martian 2015 Extended Cut UHD BluRay 1080p DD Atmos 5 1 DoVi HDR10 x265-SM737.mkv",
        ));
        let webdl = stream_media(Some("Movie.2024.1080p.WEB-DL.x264-GROUP.mkv"));
        let webrip = stream_media(Some("Movie.2024.1080p.WEBRip.mkv"));
        assert!(bluray.quality_weight() > webdl.quality_weight());
        assert!(webdl.quality_weight() > webrip.quality_weight());
    }

    #[test]
    fn quality_weight_of_unparseable_stream_is_worst_but_does_not_panic() {
        let unknown = stream_media(None);
        let known = stream_media(Some("Movie.2024.1080p.WEBRip.mkv"));
        assert!(known.quality_weight() > unknown.quality_weight());
    }

    fn group_with(rules: Vec<StreamRule>, match_mode: FilterMatchMode) -> StreamGroup {
        StreamGroup {
            id: Uuid::nil(),
            name: "new rules".to_string(),
            filter: StreamFilter { match_mode, rules },
            priority: 0,
            enabled: true,
            hidden: false,
            pick: None,
            created_at: String::new(),
        }
    }

    fn subtitle_rule(op: SetOp, langs: &[&str]) -> StreamRule {
        StreamRule::SubtitleLanguage {
            op,
            values: langs
                .iter()
                .map(|l| l.to_string())
                .collect(),
        }
    }

    fn probe_with_tracks(audio: &[&str], subs: &[&str]) -> crate::api::MediaSourceInfo {
        use crate::api::MediaStream;
        let track = |type_, lang: &&str| MediaStream {
            type_,
            language: Some(lang.to_string()),
            ..Default::default()
        };
        crate::api::MediaSourceInfo {
            media_streams: audio
                .iter()
                .map(|l| track(MediaStreamType::Audio, l))
                .chain(
                    subs.iter()
                        .map(|l| track(MediaStreamType::Subtitle, l)),
                )
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn subtitle_language_matches_an_embedded_subtitle_track() {
        let group = group_with(
            vec![subtitle_rule(SetOp::In, &["por"])],
            FilterMatchMode::All,
        );
        let outcome = |probe| group.match_outcome(&info("a.mkv"), Some(&probe));
        assert_eq!(
            outcome(probe_with_tracks(&["eng"], &["por", "eng"])),
            MatchOutcome::Match
        );
        // An audio track in the language is not a subtitle track.
        assert_eq!(
            outcome(probe_with_tracks(&["por"], &["eng"])),
            MatchOutcome::NoMatch
        );
        // Unspecified languages never count.
        assert_eq!(
            outcome(probe_with_tracks(&[], &["und", "mul"])),
            MatchOutcome::NoMatch
        );
        // Terminologic codes are normalised like audio languages.
        let french = group_with(
            vec![subtitle_rule(SetOp::In, &["fra"])],
            FilterMatchMode::All,
        );
        assert_eq!(
            french
                .match_outcome(&info("a.mkv"), Some(&probe_with_tracks(&[], &["fre"]))),
            MatchOutcome::Match
        );
    }

    #[test]
    fn subtitle_language_not_in_excludes_streams_that_have_it() {
        let group = group_with(
            vec![subtitle_rule(SetOp::NotIn, &["por"])],
            FilterMatchMode::All,
        );
        assert_eq!(
            group
                .match_outcome(&info("a.mkv"), Some(&probe_with_tracks(&[], &["por"]))),
            MatchOutcome::NoMatch
        );
        assert_eq!(
            group
                .match_outcome(&info("a.mkv"), Some(&probe_with_tracks(&[], &["eng"]))),
            MatchOutcome::Match
        );
    }

    #[test]
    fn subtitle_language_without_probe_data_passes_through_unless_advertised() {
        let group = group_with(
            vec![subtitle_rule(SetOp::In, &["por"])],
            FilterMatchMode::All,
        );
        assert_eq!(
            group.match_outcome(&info("a.mkv"), None),
            MatchOutcome::PassThrough
        );

        let mut advertised = info("a.mkv");
        advertised
            .subtitles
            .push(crate::sdks::stremio::Subtitle {
                id: "1".to_string(),
                url: "https://example.test/pt.srt".to_string(),
                lang: Some("por".to_string()),
                ..Default::default()
            });
        assert_eq!(group.match_outcome(&advertised, None), MatchOutcome::Match);
    }

    #[test]
    fn audio_and_subtitle_rules_combine() {
        let group = group_with(
            vec![
                StreamRule::AudioLanguage {
                    op: SetOp::In,
                    values: vec!["eng".to_string()],
                },
                subtitle_rule(SetOp::In, &["por"]),
            ],
            FilterMatchMode::All,
        );
        let outcome = |probe| group.match_outcome(&info("a.mkv"), Some(&probe));
        assert_eq!(
            outcome(probe_with_tracks(&["eng"], &["por"])),
            MatchOutcome::Match
        );
        assert_eq!(
            outcome(probe_with_tracks(&["eng"], &["eng"])),
            MatchOutcome::NoMatch
        );
        assert_eq!(
            outcome(probe_with_tracks(&["por"], &["por"])),
            MatchOutcome::NoMatch
        );
    }

    fn bitrate_group(op: NumericOp, value: i64) -> StreamGroup {
        group_with(
            vec![StreamRule::Bitrate { op, value }],
            FilterMatchMode::All,
        )
    }

    #[test]
    fn bitrate_uses_the_probed_bitrate() {
        let probe = crate::api::MediaSourceInfo {
            bitrate: Some(8_000_000),
            ..Default::default()
        };
        let outcome = |op, value| {
            bitrate_group(op, value).match_outcome(&info("a.mkv"), Some(&probe))
        };
        assert_eq!(outcome(NumericOp::Gt, 5_000_000), MatchOutcome::Match);
        assert_eq!(outcome(NumericOp::Lt, 5_000_000), MatchOutcome::NoMatch);
        assert_eq!(outcome(NumericOp::Eq, 8_000_000), MatchOutcome::Match);
        assert_eq!(outcome(NumericOp::NotEq, 8_000_000), MatchOutcome::NoMatch);
    }

    #[test]
    fn bitrate_is_estimated_from_size_and_runtime_for_unprobed_streams() {
        // 4 GB over one hour is about 8.9 Mbps.
        let stream = info_with_size("a.mkv", Some(4_000_000_000));
        let group = bitrate_group(NumericOp::Lt, 5_000_000);
        assert_eq!(
            group.match_outcome_with_runtime(&stream, None, Some(3600)),
            MatchOutcome::NoMatch
        );
        let group = bitrate_group(NumericOp::Gt, 5_000_000);
        assert_eq!(
            group.match_outcome_with_runtime(&stream, None, Some(3600)),
            MatchOutcome::Match
        );

        // The probed runtime wins over the item's.
        let probe = crate::api::MediaSourceInfo {
            run_time_ticks: Some(7200 * 10_000_000),
            ..Default::default()
        };
        let low = bitrate_group(NumericOp::Lt, 5_000_000);
        assert_eq!(
            low.match_outcome_with_runtime(&stream, Some(&probe), Some(3600)),
            MatchOutcome::Match,
            "4 GB over the probed two hours is about 4.4 Mbps"
        );
    }

    #[test]
    fn bitrate_that_cannot_be_worked_out_passes_through() {
        let group = bitrate_group(NumericOp::Lt, 5_000_000);
        // No size, no probe.
        assert_eq!(
            group.match_outcome_with_runtime(&info("a.mkv"), None, Some(3600)),
            MatchOutcome::PassThrough
        );
        // Size but no runtime anywhere.
        assert_eq!(
            group.match_outcome(&info_with_size("a.mkv", Some(4_000_000_000)), None),
            MatchOutcome::PassThrough
        );
        // A zero runtime must not divide by zero.
        assert_eq!(
            group.match_outcome_with_runtime(
                &info_with_size("a.mkv", Some(4_000_000_000)),
                None,
                Some(0)
            ),
            MatchOutcome::PassThrough
        );
    }

    fn info_cached(cached: Option<bool>) -> StreamInfo {
        StreamInfo {
            service_cached: cached,
            ..info("a.mkv")
        }
    }

    #[test]
    fn cached_rule_matches_only_confirmed_cache_state() {
        let only_cached = group_with(
            vec![StreamRule::Cached { value: true }],
            FilterMatchMode::All,
        );
        assert_eq!(
            only_cached.match_outcome(&info_cached(Some(true)), None),
            MatchOutcome::Match
        );
        assert_eq!(
            only_cached.match_outcome(&info_cached(Some(false)), None),
            MatchOutcome::NoMatch
        );
        let only_uncached = group_with(
            vec![StreamRule::Cached { value: false }],
            FilterMatchMode::All,
        );
        assert_eq!(
            only_uncached.match_outcome(&info_cached(Some(false)), None),
            MatchOutcome::Match
        );
        assert_eq!(
            only_uncached.match_outcome(&info_cached(Some(true)), None),
            MatchOutcome::NoMatch
        );
    }

    #[test]
    fn cached_rule_passes_through_when_cache_state_is_unknown() {
        for value in [true, false] {
            let group =
                group_with(vec![StreamRule::Cached { value }], FilterMatchMode::All);
            assert_eq!(
                group.match_outcome(&info_cached(None), None),
                MatchOutcome::PassThrough
            );
        }
    }

    #[test]
    fn auto_name_describes_the_new_rules() {
        let filter = StreamFilter {
            match_mode: FilterMatchMode::All,
            rules: vec![
                subtitle_rule(SetOp::In, &["por"]),
                StreamRule::Bitrate {
                    op: NumericOp::Lt,
                    value: 8_000_000,
                },
                StreamRule::Cached { value: true },
            ],
        };
        assert_eq!(auto_name(&filter), "Portuguese subs · < 8.00 Mbps · Cached");
        let uncached = StreamFilter {
            match_mode: FilterMatchMode::All,
            rules: vec![StreamRule::Cached { value: false }],
        };
        assert_eq!(auto_name(&uncached), "Uncached");
    }

    #[test]
    fn bitrate_keeps_fractional_seconds_of_the_probed_runtime() {
        // 5 MB over 3.5 s is 11.43 Mbps; truncating to 3 s would say 13.33.
        let stream = info_with_size("a.mkv", Some(5_000_000));
        let probe = crate::api::MediaSourceInfo {
            run_time_ticks: Some(35_000_000),
            ..Default::default()
        };
        let group = bitrate_group(NumericOp::Lt, 12_000_000);
        assert_eq!(
            group.match_outcome(&stream, Some(&probe)),
            MatchOutcome::Match
        );
    }

    fn nameless_info() -> StreamInfo {
        StreamInfo {
            descriptor: StreamDescriptor::default(),
            ..Default::default()
        }
    }

    #[test]
    fn metadata_rules_are_evaluated_for_streams_without_a_parseable_name() {
        // Cache state, bitrate, size, subtitles and addon don't depend on a
        // release name, so a nameless stream must still be judged by them.
        let cached = StreamInfo {
            service_cached: Some(false),
            ..nameless_info()
        };
        let only_cached = group_with(
            vec![StreamRule::Cached { value: true }],
            FilterMatchMode::All,
        );
        assert_eq!(
            only_cached.match_outcome(&cached, None),
            MatchOutcome::NoMatch
        );
        let not_cached = group_with(
            vec![StreamRule::Cached { value: false }],
            FilterMatchMode::All,
        );
        assert_eq!(not_cached.match_outcome(&cached, None), MatchOutcome::Match);

        let sized = StreamInfo {
            size: Some(35_000_000_000),
            ..nameless_info()
        };
        assert_eq!(
            group_size(NumericOp::Gt, 20_000_000_000).match_outcome(&sized, None),
            MatchOutcome::Match
        );

        let subs = group_with(
            vec![subtitle_rule(SetOp::In, &["por"])],
            FilterMatchMode::All,
        );
        assert_eq!(
            subs.match_outcome(
                &nameless_info(),
                Some(&probe_with_tracks(&[], &["por"]))
            ),
            MatchOutcome::Match
        );
    }

    #[test]
    fn name_based_rules_still_pass_through_for_streams_without_a_name() {
        let group = group_1080p_bluray();
        assert_eq!(
            group.match_outcome(&nameless_info(), None),
            MatchOutcome::PassThrough
        );
        // A name-based rule can't veto what a metadata rule already settled
        // in `any` mode, but it also can't make an `all` group match.
        let mixed = group_with(
            vec![
                StreamRule::Resolution {
                    op: SetOp::In,
                    values: vec![StreamResolution::R1080p],
                },
                StreamRule::Cached { value: true },
            ],
            FilterMatchMode::All,
        );
        let cached = StreamInfo {
            service_cached: Some(true),
            ..nameless_info()
        };
        assert_eq!(
            mixed.match_outcome(&cached, None),
            MatchOutcome::PassThrough
        );
        let uncached = StreamInfo {
            service_cached: Some(false),
            ..nameless_info()
        };
        assert_eq!(mixed.match_outcome(&uncached, None), MatchOutcome::NoMatch);
    }

    fn layout_source(id: u128, idx: i64, cached: bool, size: i64) -> Media {
        Media {
            id: Uuid::from_u128(id),
            idx: Some(idx),
            title: format!("release {id}"),
            stream_info: Some(StreamInfo {
                filename: Some(format!("Show.S01E01.1080p.WEB-DL.x264-{id}.mkv")),
                service_cached: Some(cached),
                size: Some(size),
                ..nameless_info()
            }),
            ..Default::default()
        }
    }

    fn layout_group(
        id: u128,
        name: &str,
        rules: Vec<StreamRule>,
        pick: Option<StreamGroupPick>,
    ) -> StreamGroup {
        StreamGroup {
            id: Uuid::from_u128(id),
            name: name.to_string(),
            filter: StreamFilter {
                match_mode: FilterMatchMode::All,
                rules,
            },
            priority: 0,
            enabled: true,
            hidden: false,
            pick,
            created_at: String::new(),
        }
    }

    fn pick(count: u8, order: Option<SortMediaSourcesMode>) -> Option<StreamGroupPick> {
        Some(StreamGroupPick { count, order })
    }

    fn ids(list: &[Media]) -> Vec<u128> {
        list.iter()
            .map(|m| {
                m.id.as_u128()
            })
            .collect()
    }

    /// The layout the pick groups exist for: the addon's own first two, then
    /// two by another ranking, two cached and two small cached ones, then
    /// everything else in the list's order without the ones listed above.
    #[test]
    fn pick_groups_list_their_matches_in_group_order_then_the_rest() {
        const GB: i64 = 1024 * 1024 * 1024;
        // Addon order: 1..=9. The list's order (the server sort) puts the
        // cached ones first; the "quality" order is a third order.
        let addon: Vec<Media> = vec![
            layout_source(1, 0, false, 9 * GB),
            layout_source(2, 1, true, 8 * GB),
            layout_source(3, 2, true, 6 * GB),
            layout_source(4, 3, false, 20 * GB),
            layout_source(5, 4, true, GB / 2),
            layout_source(6, 5, true, 3 * GB),
            layout_source(7, 6, true, GB / 3),
            layout_source(8, 7, false, GB),
            layout_source(9, 8, true, 2 * GB),
        ];
        let by = |order: &[u128]| -> Vec<Media> {
            order
                .iter()
                .map(|id| {
                    addon
                        .iter()
                        .find(|m| m.id == Uuid::from_u128(*id))
                        .cloned()
                        .unwrap()
                })
                .collect()
        };
        let list = by(&[2, 3, 5, 6, 7, 9, 1, 4, 8]);
        let orders = vec![
            (SortMediaSourcesMode::Disabled, addon.clone()),
            (
                SortMediaSourcesMode::Quality,
                by(&[4, 1, 2, 3, 6, 9, 8, 5, 7]),
            ),
        ];
        let groups = vec![
            layout_group(
                101,
                "Top",
                vec![],
                pick(2, Some(SortMediaSourcesMode::Disabled)),
            ),
            layout_group(
                102,
                "Best",
                vec![],
                pick(2, Some(SortMediaSourcesMode::Quality)),
            ),
            layout_group(
                103,
                "Download",
                vec![StreamRule::Cached { value: true }],
                pick(2, None),
            ),
            layout_group(
                104,
                "Saver",
                vec![
                    StreamRule::Cached { value: true },
                    StreamRule::Size {
                        op: NumericOp::Lte,
                        value: GB,
                    },
                ],
                pick(2, None),
            ),
        ];

        let out = StreamGroup::lay_out(&groups, list, &orders, true);

        // Top: the addon's #1 and #2. Best: 4, 3 (1 and 2 are listed above).
        // Download: 5, 6 (2 and 3 are listed). Saver: only 7 is left (5 is
        // listed, 9 is too big). Rest: the list's order without those seven.
        assert_eq!(ids(&out), vec![1, 2, 4, 3, 5, 6, 7, 9, 8]);
        let titles: Vec<&str> = out
            .iter()
            .map(|m| {
                m.title
                    .as_str()
            })
            .collect();
        assert_eq!(
            titles,
            vec![
                "Top · release 1",
                "Top · release 2",
                "Best · release 4",
                "Best · release 3",
                "Download · release 5",
                "Download · release 6",
                "Saver · release 7",
                "release 9",
                "release 8",
            ]
        );
        assert_eq!(out[0].pick_group, Some(Uuid::from_u128(101)));
        assert_eq!(out[6].pick_group, Some(Uuid::from_u128(104)));
        assert!(
            out.iter()
                .all(|m| m
                    .group_id
                    .is_none())
        );
        assert_eq!(out[7].pick_group, None);
    }

    #[test]
    fn a_pick_group_never_lists_what_a_hidden_group_removes() {
        let list = vec![
            layout_source(1, 0, true, 1),
            layout_source(2, 1, true, 1),
            layout_source(3, 2, false, 1),
        ];
        let mut hide_cached =
            layout_group(1, "", vec![StreamRule::Cached { value: true }], None);
        hide_cached.hidden = true;
        hide_cached.priority = 10;
        let groups = vec![layout_group(2, "Top", vec![], pick(2, None)), hide_cached];

        let out = StreamGroup::lay_out(&groups, list, &[], true);

        assert_eq!(ids(&out), vec![3]);
        assert_eq!(out[0].title, "Top · release 3");
    }

    #[test]
    fn a_pick_order_without_a_ranking_falls_back_to_the_list_order() {
        let list = vec![layout_source(2, 1, true, 1), layout_source(1, 0, true, 1)];
        let groups = vec![layout_group(
            1,
            "Best",
            vec![],
            pick(1, Some(SortMediaSourcesMode::Quality)),
        )];

        let out = StreamGroup::lay_out(&groups, list, &[], false);

        assert_eq!(ids(&out), vec![2]);
    }

    #[test]
    fn a_plain_group_still_stands_in_for_all_its_matches() {
        let list = vec![
            layout_source(1, 0, false, 1),
            layout_source(2, 1, true, 1),
            layout_source(3, 2, true, 1),
        ];
        let groups = vec![
            layout_group(10, "Cached", vec![StreamRule::Cached { value: true }], None),
            layout_group(11, "Top", vec![], pick(1, None)),
        ];

        let out = StreamGroup::lay_out(&groups, list, &[], true);

        // The plain group's entry, then the pick (the list's first source),
        // and nothing else: 2 and 3 went into the group, 1 into the pick.
        assert_eq!(ids(&out), vec![2, 1]);
        assert_eq!(out[0].group_id, Some(Uuid::from_u128(10)));
        assert_eq!(out[0].title, "Cached");
        assert_eq!(out[1].title, "Top · release 1");
    }

    #[test]
    fn a_pick_count_is_kept_between_one_and_the_maximum() {
        assert_eq!(
            StreamGroupPick {
                count: 0,
                order: None
            }
            .normalized(),
            None
        );
        assert_eq!(
            StreamGroupPick {
                count: 200,
                order: None
            }
            .normalized()
            .map(|p| p.count),
            Some(StreamGroupPick::MAX_COUNT)
        );
    }
}

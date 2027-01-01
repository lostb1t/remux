use anyhow::Result;
use chrono::Utc;
use remux_sdks::remux::{
    FilterMatchMode, MetadataLanguage, NumericOp, SetOp, StreamCodec, StreamFilter,
    StreamQuality, StreamResolution, StreamRule, format_bitrate_rule, format_size_rule,
    language_label, normalize_lang_code,
};
use sqlx::SqlitePool;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};
use uuid::Uuid;

use crate::{
    api::MediaStreamType,
    common,
    db::{Media, MediaKind, Settings, StreamGroupData},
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
    /// Whether groups are used for an item of this kind. They sort the releases
    /// of films and episodes. A song, channel, recording or trailer has no
    /// release name to match, so groups could only hide what there is to play.
    pub fn applies_to(kind: &MediaKind) -> bool {
        matches!(kind, MediaKind::Movie | MediaKind::Episode)
    }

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
        let group = Self {
            id: Uuid::new_v4(),
            name: name.to_string(),
            filter,
            priority,
            enabled: true,
            hidden: false,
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
    /// match by priority order), followed by the streams in `sources` order:
    /// the unmatched ones when `show_ungrouped` is true, and the ones a shown
    /// group matched when `list_grouped` is true. A hidden group's matches
    /// never stay. When no groups are enabled the original list is returned
    /// unchanged.
    pub async fn filter_sources(
        db: &SqlitePool,
        parent: &Media,
        language: Option<&MetadataLanguage>,
        sources: Vec<Media>,
        show_ungrouped: bool,
        list_grouped: bool,
    ) -> Vec<Media> {
        match Self::list_enabled(db).await {
            Ok(enabled) => {
                Self::lay_out(
                    db,
                    parent,
                    language,
                    &enabled,
                    sources,
                    show_ungrouped,
                    list_grouped,
                )
                .await
            }
            Err(_) => sources,
        }
    }

    /// [`Self::filter_sources`] with the enabled groups already loaded.
    pub async fn lay_out(
        db: &SqlitePool,
        parent: &Media,
        language: Option<&MetadataLanguage>,
        enabled: &[StreamGroup],
        sources: Vec<Media>,
        show_ungrouped: bool,
        list_grouped: bool,
    ) -> Vec<Media> {
        let title = if enabled
            .iter()
            .any(|group| {
                !group.hidden
                    && group
                        .name
                        .contains("{title}")
            }) {
            Some(Self::localized_title(db, parent, language).await)
        } else {
            None
        };
        Self::lay_out_sources(
            title.as_deref(),
            enabled,
            sources,
            show_ungrouped,
            list_grouped,
        )
    }

    /// The title of `parent`, a movie or an episode, in `language` when it is
    /// translated.
    pub(crate) async fn localized_title(
        db: &SqlitePool,
        parent: &Media,
        language: Option<&MetadataLanguage>,
    ) -> String {
        if let Some(language) = language
            && let Ok(mut translations) =
                super::MediaTranslation::get_for_media_ids(db, &[parent.id], language)
                    .await
            && let Some(title) = translations
                .remove(&parent.id)
                .and_then(|t| t.title)
                .filter(|title| {
                    !title
                        .trim()
                        .is_empty()
                })
        {
            return title;
        }
        parent
            .title
            .clone()
    }

    pub(crate) fn expand_name(name: String, title: Option<&str>) -> String {
        match title {
            Some(title) => name.replace("{title}", title),
            None => name,
        }
    }

    fn lay_out_sources(
        title: Option<&str>,
        enabled: &[StreamGroup],
        sources: Vec<Media>,
        show_ungrouped: bool,
        list_grouped: bool,
    ) -> Vec<Media> {
        if enabled.is_empty() {
            return sources;
        }

        let mut result: Vec<Media> = vec![];
        let mut matched_ids: HashSet<Uuid> = HashSet::new();
        let mut hidden_ids: HashSet<Uuid> = HashSet::new();
        // Groups are formats of the standard cut; each other cut is a version
        // of its own, unless a group has nothing else (`releases_for`).
        let (standard, other_cuts) = split_cuts(&sources);
        // Another cut's releases that a group which took it plays or falls back
        // to, see `fallback_pools`.
        let mut taken_ids: HashSet<Uuid> = HashSet::new();

        for (i, group) in enabled
            .iter()
            .enumerate()
        {
            let (cut, releases) = group.releases_for(enabled, &standard, &other_cuts);
            if cut.is_some() {
                taken_ids.extend(
                    enabled[i..]
                        .iter()
                        .flat_map(|g| g.matching(&releases))
                        .map(|s| s.id),
                );
            }
            let matching = group.matching(&releases);

            if matching.is_empty() {
                continue;
            }

            for s in &matching {
                matched_ids.insert(s.id);
                if group.hidden {
                    hidden_ids.insert(s.id);
                }
            }

            if !group.hidden {
                // Only the first (highest-priority) match is shown.
                // group_id marks it as a group representative; the real stream
                // UUID stays in best.id so internal probe URLs stay correct.
                let mut best = matching[0].clone();
                best.title = entry_name(
                    &group.id,
                    Self::expand_name(group.display_name(), title),
                    &best,
                );
                best.group_id = Some(group.id);
                result.push(best);
            }
        }

        // Each other cut a shown group matches is one version named by the cut
        // ("Extended Edition"), which stands in for those releases as a group's
        // representative does. Its id is the cut's (`cut_id`), whichever release
        // is behind it. What no group matches is ungrouped, whatever its cut, and
        // a cut whose releases all belong to a group that took it is listed there.
        for (cut, releases) in other_cuts {
            for s in enabled
                .iter()
                .filter(|g| g.hidden)
                .flat_map(|g| g.matching(&releases))
            {
                matched_ids.insert(s.id);
                hidden_ids.insert(s.id);
            }
            let grouped: Vec<Media> = cut_tiers(enabled, &releases, false)
                .into_iter()
                .flatten()
                .collect();
            matched_ids.extend(
                grouped
                    .iter()
                    .map(|s| s.id),
            );
            let all_taken = grouped
                .iter()
                .all(|s| taken_ids.contains(&s.id));
            if let Some(mut version) = grouped
                .into_iter()
                .next()
                .filter(|_| !all_taken)
            {
                version.title = cut.to_string();
                version.group_id = Some(cut_id(cut));
                result.push(version);
            }
        }

        if show_ungrouped || list_grouped {
            for s in &sources {
                let stays = if matched_ids.contains(&s.id) {
                    list_grouped && !hidden_ids.contains(&s.id)
                } else {
                    show_ungrouped
                };
                if stays {
                    result.push(s.clone());
                }
            }
        }

        list_parts(&mut result);
        result
    }

    /// The releases this group is a format of, and which cut they are: the
    /// standard cut's, or when it matches none of those, another cut's it does
    /// match. Someone whose library only has the Extended Cut finds it under the
    /// library's group, not below every other version. The cut is the first in
    /// [`CUTS`], so the same one is listed and played whatever the order of
    /// `others`. As for a cut's own version, a release a hidden group matches is
    /// left out.
    fn releases_for<'a>(
        &self,
        enabled: &[StreamGroup],
        standard: &'a [Media],
        others: &[(&'static str, Vec<Media>)],
    ) -> (Option<&'static str>, Cow<'a, [Media]>) {
        if !self.hidden
            && self
                .matching(standard)
                .is_empty()
        {
            for (_, cut) in CUTS {
                let Some((cut, releases)) = others
                    .iter()
                    .find(|(c, _)| *c == cut)
                else {
                    continue;
                };
                let mut releases = releases.clone();
                for hidden in enabled
                    .iter()
                    .filter(|g| g.hidden)
                {
                    let ids: HashSet<Uuid> = hidden
                        .matching(&releases)
                        .iter()
                        .map(|s| s.id)
                        .collect();
                    releases.retain(|s| !ids.contains(&s.id));
                }
                if !self
                    .matching(&releases)
                    .is_empty()
                {
                    return (Some(cut), releases.into());
                }
            }
        }
        (None, standard.into())
    }

    /// The streams among `sources` this group matches, in `sources` order.
    fn matching<'a>(&self, sources: &'a [Media]) -> Vec<&'a Media> {
        sources
            .iter()
            .filter(|s| {
                s.stream_info
                    .as_ref()
                    .map_or(false, |info| {
                        self.match_outcome_with_runtime(
                            info,
                            s.probe_data
                                .as_ref(),
                            s.runtime,
                        ) == MatchOutcome::Match
                    })
            })
            .collect()
    }

    /// For each listed group, the streams a probe of its representative falls
    /// back to, as an explicit pick of the group gets them
    /// (`StreamService::resolve_stream_group`): the group's own matches, then
    /// those of each later enabled group, in `sources` order (best first when
    /// `sources` is ranked), each stream once. Auto-play plays the first
    /// listed representative, so without this a dead one has nothing to fall
    /// back to: the list holds one stream per group. All of them are of the cut
    /// the group is a format of (`releases_for`). Another cut's version
    /// falls back within its cut, to a release no group matches only with
    /// `show_ungrouped`.
    pub fn fallback_pools(
        enabled: &[StreamGroup],
        sources: &[Media],
        show_ungrouped: bool,
    ) -> HashMap<Uuid, Vec<Media>> {
        let (standard, other_cuts) = split_cuts(sources);
        let mut pools = HashMap::new();
        for (i, group) in enabled
            .iter()
            .enumerate()
            .filter(|(_, group)| !group.hidden)
        {
            let (_, releases) = group.releases_for(enabled, &standard, &other_cuts);
            if group
                .matching(&releases)
                .is_empty()
            {
                continue;
            }
            let mut seen: HashSet<Uuid> = HashSet::new();
            let pool: Vec<Media> = enabled[i..]
                .iter()
                .flat_map(|g| g.matching(&releases))
                .filter(|s| seen.insert(s.id))
                .cloned()
                .collect();
            pools.insert(group.id, pool);
        }
        for (cut, releases) in other_cuts {
            // Without a match the cut isn't listed (`lay_out`).
            if cut_tiers(enabled, &releases, false).is_empty() {
                continue;
            }
            let pool: Vec<Media> = cut_tiers(enabled, &releases, show_ungrouped)
                .into_iter()
                .flatten()
                .collect();
            pools.insert(cut_id(cut), pool);
        }
        pools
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
                // Probe data wins. Without it, judge the languages the addon
                // reports for the release, else those hunch reads from the
                // release name. When none of them says anything → PassThrough:
                // we can't confirm or deny the language, so the source must not
                // be absorbed by the group (which shows only one
                // representative) but also must not be hidden — it stays
                // visible via the ungrouped list.
                StreamRule::AudioLanguage { op, values } => {
                    let positive = matches!(op, SetOp::In | SetOp::Is);
                    let wanted: Vec<String> = values
                        .iter()
                        .map(|v| normalize_lang_code(v))
                        .collect();
                    let is_wanted = |code: &str| {
                        let code = normalize_lang_code(code);
                        !is_unspecified_language(&code) && wanted.contains(&code)
                    };
                    if let Some(pd) = probe_data {
                        let hit = pd
                            .media_streams
                            .iter()
                            .any(|s| {
                                s.type_ == MediaStreamType::Audio
                                    && s.language
                                        .as_deref()
                                        .is_some_and(&is_wanted)
                            });
                        return bool_to_outcome(positive == hit);
                    }
                    // A listed language decides the rule. A "Multi" / "Dual
                    // Audio" marker means there is more audio than listed, so
                    // a miss can't rule the wanted language out.
                    let judge = |codes: &[String]| -> Option<MatchOutcome> {
                        if codes.is_empty() {
                            return None;
                        }
                        let hit = codes
                            .iter()
                            .any(|c| is_wanted(c));
                        let incomplete = codes
                            .iter()
                            .any(|c| is_unspecified_language(&normalize_lang_code(c)));
                        Some(if !hit && incomplete {
                            MatchOutcome::PassThrough
                        } else {
                            bool_to_outcome(positive == hit)
                        })
                    };
                    judge(&info.languages)
                        .or_else(|| judge(&release_name_audio_languages(info)))
                        .unwrap_or(MatchOutcome::PassThrough)
                }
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

    /// `grouped`: the releases the groups are formats of (`split_cuts`).
    fn candidates_for_group(group: &StreamGroup, grouped: &[Media]) -> Vec<Media> {
        let mut v: Vec<Media> = grouped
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

    /// A title's own streams, or the title itself when it is the stream.
    async fn sources_of(
        db: &SqlitePool,
        parent_id: &Uuid,
        scope: Option<std::sync::Arc<[Uuid]>>,
    ) -> Result<Vec<Media>> {
        let mut parent = Media::get_by_id(db, parent_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("parent item not found"))?;
        parent.stream_scope = scope;
        let raw = parent
            .streams(db)
            .await?;
        Ok(if raw.is_empty() { vec![parent] } else { raw })
    }

    /// Returns all raw sources matching this group for the given parent item,
    /// sorted by idx. Used by PlaybackInfo for group-scoped probe fallback.
    /// For a cut's id (`cut_id`): its releases in the first group that matches
    /// any of them.
    pub async fn streams_for(
        db: &SqlitePool,
        group_id: &Uuid,
        parent_id: &Uuid,
        scope: Option<std::sync::Arc<[Uuid]>>,
    ) -> Result<Vec<Media>> {
        if let Some(cut) = cut_by_id(group_id) {
            return Ok(Self::cut_streams(db, cut, parent_id, scope)
                .await?
                .into_iter()
                .next()
                .unwrap_or_default());
        }
        let group = Self::get_by_id(db, group_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("stream group not found"))?;
        let raw = Self::sources_of(db, parent_id, scope).await?;
        let (standard, others) = split_cuts(&raw);
        let enabled = Self::list_enabled(db).await?;
        let (_, releases) = group.releases_for(&enabled, &standard, &others);
        Ok(Self::candidates_for_group(&group, &releases))
    }

    /// The title's releases of `cut`, in the order its version tries them.
    async fn cut_streams(
        db: &SqlitePool,
        cut: &str,
        parent_id: &Uuid,
        scope: Option<std::sync::Arc<[Uuid]>>,
    ) -> Result<Vec<Vec<Media>>> {
        let mut releases = Self::sources_of(db, parent_id, scope).await?;
        releases.retain(|s| release_cut(s) == Some(cut));
        let show_ungrouped = Settings::get_config_or_default(db)
            .await
            .stream_groups_show_ungrouped
            .unwrap_or(true);
        Ok(cut_tiers(
            &Self::list_enabled(db).await?,
            &releases,
            show_ungrouped,
        ))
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
    /// the groups. For a cut's id: the rest of its own releases, never another
    /// cut's.
    pub async fn streams_per_group_after(
        db: &SqlitePool,
        current_group_id: &Uuid,
        parent_id: &Uuid,
        scope: Option<std::sync::Arc<[Uuid]>>,
    ) -> Result<Vec<Vec<Media>>> {
        if let Some(cut) = cut_by_id(current_group_id) {
            return Ok(Self::cut_streams(db, cut, parent_id, scope)
                .await?
                .into_iter()
                .skip(1)
                .collect());
        }
        let groups = Self::list_enabled(db).await?;
        let raw = Self::sources_of(db, parent_id, scope).await?;
        let (standard, others) = split_cuts(&raw);
        let Some(current) = groups
            .iter()
            .position(|g| g.id == *current_group_id)
        else {
            return Ok(vec![]);
        };
        let (_, releases) = groups[current].releases_for(&groups, &standard, &others);
        Ok(groups[current + 1..]
            .iter()
            .map(|group| Self::candidates_for_group(group, &releases))
            .collect())
    }
}

/// A title's releases by cut: those the groups are formats of, then each
/// other cut's, in the order the cuts first appear. The groups take the
/// film's standard cut, the releases whose name gives no other cut
/// (`release_cut`; a Theatrical, IMAX or Remastered release is the standard
/// cut). A title released only as one other cut has nothing to keep apart, so
/// the groups take that one.
fn split_cuts(sources: &[Media]) -> (Vec<Media>, Vec<(&'static str, Vec<Media>)>) {
    let mut standard = Vec::new();
    let mut others: Vec<(&'static str, Vec<Media>)> = Vec::new();
    for s in sources {
        let Some(cut) = release_cut(s) else {
            standard.push(s.clone());
            continue;
        };
        match others
            .iter_mut()
            .find(|(c, _)| *c == cut)
        {
            Some((_, releases)) => releases.push(s.clone()),
            None => others.push((cut, vec![s.clone()])),
        }
    }
    if standard.is_empty() && others.len() == 1 {
        standard = others
            .remove(0)
            .1;
    }
    (standard, others)
}

/// One cut's releases as the groups would pick among them: the first enabled
/// shown group's matches, then each later one's, so the admin's order of
/// formats holds within a cut too, then the releases no group matches, which
/// need `show_ungrouped` as they do in the list. A release a hidden group
/// matches is left out. With groups switched off, a cut picked while they were
/// on still has all its releases.
fn cut_tiers(
    enabled: &[StreamGroup],
    releases: &[Media],
    show_ungrouped: bool,
) -> Vec<Vec<Media>> {
    let mut seen: HashSet<Uuid> = enabled
        .iter()
        .filter(|g| g.hidden)
        .flat_map(|g| g.matching(releases))
        .map(|s| s.id)
        .collect();
    let mut tiers: Vec<Vec<Media>> = enabled
        .iter()
        .filter(|g| !g.hidden)
        .map(|g| {
            g.matching(releases)
                .into_iter()
                .filter(|s| seen.insert(s.id))
                .cloned()
                .collect()
        })
        .collect();
    if show_ungrouped || enabled.is_empty() {
        tiers.push(
            releases
                .iter()
                .filter(|s| !seen.contains(&s.id))
                .cloned()
                .collect(),
        );
    }
    tiers.retain(|tier| !tier.is_empty());
    tiers
}

/// The name of a group's entry that plays `release`: another cut than the
/// standard one is named, as Play starts it.
pub(crate) fn entry_name(group_id: &Uuid, name: String, release: &Media) -> String {
    match release_cut(release) {
        Some(cut) if cut_by_id(group_id).is_none() => format!("{name} · {cut}"),
        _ => name,
    }
}

/// Puts a title's listed sources in order and returns the parts, each of which
/// may be ranked on its own: the groups, then one version per other cut, then
/// the streams listed below them. When cuts are listed but no group is, the
/// standard cut's streams lead: Play takes the first source, so another cut
/// never comes before a standard one.
pub(crate) fn list_parts(sources: &mut [Media]) -> Vec<&mut [Media]> {
    let is_cut = |s: &Media| {
        s.group_id
            .is_some_and(|id| cut_by_id(&id).is_some())
    };
    let standard_leads = sources
        .iter()
        .any(is_cut)
        && !sources
            .iter()
            .any(|s| {
                s.group_id
                    .is_some()
                    && !is_cut(s)
            });
    let part = |s: &Media| {
        if is_cut(s) {
            1
        } else if s
            .group_id
            .is_some()
            || (standard_leads && release_cut(s).is_none())
        {
            0
        } else {
            2
        }
    };
    sources.sort_by_cached_key(part);
    sources
        .chunk_by_mut(|a, b| part(a) == part(b))
        .collect()
}

/// The cuts that get a version of their own: what hunch calls each, and the
/// name its version gets. Editions that change the picture or the disc but not
/// the film (Theatrical, IMAX, Remastered, Restored, Criterion, Collector's,
/// Deluxe, Limited, Anniversary) are the standard cut and aren't listed.
const CUTS: [(&str, &str); 15] = [
    ("Director's Cut", "Director's Cut"),
    ("Director's Definitive Cut", "Director's Definitive Cut"),
    ("Extended", "Extended Edition"),
    ("Final Cut", "Final Cut"),
    ("Redux", "Redux"),
    ("Rogue Cut", "Rogue Cut"),
    ("Assembly Cut", "Assembly Cut"),
    ("Alternative Cut", "Alternative Cut"),
    ("Uncut", "Uncut"),
    ("Unrated", "Unrated"),
    ("Uncensored", "Uncensored"),
    ("Ultimate", "Ultimate Edition"),
    ("Special", "Special Edition"),
    ("Festival", "Festival Cut"),
    ("Fan", "Fan Edit"),
];

const CUT_NAMESPACE: Uuid = Uuid::from_u128(0x2b7d_91c4_0e5a_4f36_a8d2_74c1_5be9_03f6);

/// A cut's id, used wherever a stream group's is: the same for every title and
/// after every refresh, so a client that picked the Extended Edition gets it
/// again though another release is behind it by then. Don't rename a cut: its
/// id is made from the name.
fn cut_id(cut: &str) -> Uuid {
    Uuid::new_v5(&CUT_NAMESPACE, cut.as_bytes())
}

/// Every cut's id.
pub(crate) fn cut_ids() -> &'static [Uuid] {
    static IDS: std::sync::LazyLock<Vec<Uuid>> = std::sync::LazyLock::new(|| {
        CUTS.iter()
            .map(|(_, cut)| cut_id(cut))
            .collect()
    });
    &IDS
}

fn cut_by_id(id: &Uuid) -> Option<&'static str> {
    cut_ids()
        .iter()
        .position(|cut| cut == id)
        .map(|i| CUTS[i].1)
}

/// The stream group a cut's id stands for. Cuts have no row in the database:
/// there is nothing to configure, and a stored one would turn up in searches.
pub(crate) fn cut_group(id: &Uuid) -> Option<Media> {
    cut_by_id(id).map(|cut| Media {
        id: *id,
        kind: MediaKind::StreamGroup,
        title: cut.to_string(),
        enabled: true,
        ..Default::default()
    })
}

/// The cut a release is, by its file name (else its name), when it isn't the
/// standard one. Every edition hunch reads in the name counts, so "IMAX
/// Extended" is the Extended Edition.
fn release_cut(media: &Media) -> Option<&'static str> {
    let info = media
        .stream_info
        .as_ref()?;
    let raw = info
        .filename
        .as_deref()
        .or(info
            .name
            .as_deref())?;
    raw.lines()
        .find(|l| {
            !l.trim()
                .is_empty()
        })
        .and_then(cut_in_name)
}

fn cut_in_name(name: &str) -> Option<&'static str> {
    hunch::hunch(name)
        .all(hunch::Property::Edition)
        .into_iter()
        .find_map(|edition| {
            CUTS.iter()
                .find(|(read, _)| *read == edition)
                .map(|(_, cut)| *cut)
        })
}

/// Audio languages hunch reads from the release name (the filename, else the
/// name; every line of a multi-line one), as ISO 639-2/B codes, deduplicated.
/// `mul` / `und` are kept: they mark more audio than listed ("MULTi", "Dual
/// Audio"). Subtitle tags (e.g. "VOSTFR") are hunch's subtitle languages and
/// don't count.
fn release_name_audio_languages(info: &StreamInfo) -> Vec<String> {
    let Some(raw) = info
        .filename
        .as_deref()
        .or(info
            .name
            .as_deref())
    else {
        return Vec::new();
    };
    let mut codes: Vec<String> = Vec::new();
    for line in raw
        .lines()
        .filter(|l| {
            !l.trim()
                .is_empty()
        })
    {
        let parsed = common::hunch().run(line);
        for name in parsed.languages() {
            if let Some(code) = remux_sdks::remux::language_code_from_name(name) {
                if !codes
                    .iter()
                    .any(|c| c == code)
                {
                    codes.push(code.to_string());
                }
            }
        }
    }
    codes
}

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
        .map(|s| (*s, common::hunch().run(s)))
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

/// Release-source weight — higher is better — used by the capability rank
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

/// The filename-derived source-quality weight of a `StreamInfo`, e.g. for
/// scoring an already-probed `MediaSourceInfo` in `device_profile.rs`.
pub(crate) fn detect_source_quality_weight(info: Option<&StreamInfo>) -> u8 {
    info.and_then(detect_stream_quality)
        .map(|(_resolution, quality, _codec)| source_quality_weight(&quality))
        .unwrap_or(0)
}

/// The release's resolution as a standard tag (`1080p`), tolerant of cropped
/// encodes. A wide film is stored with its black bars cut off, so a 1080p
/// release is routinely 1920x800 or 1918x798. hunch names the class of those,
/// but reads no size from `1920 x 800` or `1920×800`, and gives unusual sizes
/// by their height (`1200p`). The width is what names the class, so it is read
/// from the name then. Standard tags are returned as hunch gave them.
pub(crate) fn normalized_screen_size(
    parsed: &hunch::HunchResult,
    raw: &str,
) -> Option<String> {
    let tag = parsed.screen_size();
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
    // through to Ungrouped.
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

    fn info_with_addon_langs(langs: &[&str]) -> StreamInfo {
        StreamInfo {
            languages: langs
                .iter()
                .map(|l| l.to_string())
                .collect(),
            ..info("a.mkv")
        }
    }

    // Without probe data, the languages the addon reports decide the rule.
    #[test]
    fn audio_lang_unprobed_matches_addon_languages() {
        let group = group_audio_lang(SetOp::Is, &["spa"]);
        assert_eq!(
            group.match_outcome(&info_with_addon_langs(&["eng", "spa"]), None),
            MatchOutcome::Match
        );
    }

    #[test]
    fn audio_lang_unprobed_rejects_other_addon_languages() {
        let group = group_audio_lang(SetOp::Is, &["spa"]);
        assert_eq!(
            group.match_outcome(&info_with_addon_langs(&["eng"]), None),
            MatchOutcome::NoMatch
        );
        let group = group_audio_lang(SetOp::NotIn, &["spa"]);
        assert_eq!(
            group.match_outcome(&info_with_addon_langs(&["eng"]), None),
            MatchOutcome::Match
        );
    }

    #[test]
    fn audio_lang_unprobed_without_addon_languages_is_passthrough() {
        let group = group_audio_lang(SetOp::Is, &["spa"]);
        assert_eq!(
            group.match_outcome(&info_with_addon_langs(&[]), None),
            MatchOutcome::PassThrough
        );
    }

    // Without probe data or addon languages, the release name decides.
    #[test]
    fn audio_lang_unprobed_falls_back_to_release_name() {
        let group = group_audio_lang(SetOp::In, &["eng"]);
        assert_eq!(
            group.match_outcome(
                &info("Film.2020.ENGLiSH.1080p.WEB-DL.x264-GRP.mkv"),
                None
            ),
            MatchOutcome::Match
        );
        assert_eq!(
            group.match_outcome(
                &info("Film.2020.FRENCH.1080p.WEB-DL.x264-GRP.mkv"),
                None
            ),
            MatchOutcome::NoMatch
        );
        // A subtitle tag is not an audio language.
        assert_eq!(
            group.match_outcome(
                &info("Film.2020.VOSTFR.1080p.WEB-DL.x264-GRP.mkv"),
                None
            ),
            MatchOutcome::PassThrough
        );
        // Nothing in the name → PassThrough.
        assert_eq!(
            group.match_outcome(&info("Film.2020.1080p.WEB-DL.x264-GRP.mkv"), None),
            MatchOutcome::PassThrough
        );
    }

    // Addon languages win over the release name.
    #[test]
    fn audio_lang_addon_languages_win_over_release_name() {
        let group = group_audio_lang(SetOp::In, &["eng"]);
        let info = StreamInfo {
            languages: vec!["spa".to_string()],
            ..info("Film.2020.ENGLiSH.1080p.WEB-DL.x264-GRP.mkv")
        };
        assert_eq!(group.match_outcome(&info, None), MatchOutcome::NoMatch);
    }

    // "Multi" / "Dual Audio" mean more audio than listed: a hit matches, a
    // miss passes through instead of being dropped.
    #[test]
    fn audio_lang_multi_marker_keeps_misses_passthrough() {
        let group = group_audio_lang(SetOp::In, &["eng"]);
        assert_eq!(
            group.match_outcome(&info_with_addon_langs(&["mul", "fre"]), None),
            MatchOutcome::PassThrough
        );
        assert_eq!(
            group.match_outcome(&info_with_addon_langs(&["mul", "eng"]), None),
            MatchOutcome::Match
        );
        assert_eq!(
            group.match_outcome(
                &info("Film.2020.MULTi.FRENCH.1080p.WEB-DL.x264-GRP.mkv"),
                None
            ),
            MatchOutcome::PassThrough
        );
        assert_eq!(
            group.match_outcome(&info("[Grp] Show - 01 [1080p][Dual Audio].mkv"), None),
            MatchOutcome::PassThrough
        );
        let group = group_audio_lang(SetOp::In, &["fre"]);
        assert_eq!(
            group.match_outcome(
                &info("Film.2020.MULTi.FRENCH.1080p.WEB-DL.x264-GRP.mkv"),
                None
            ),
            MatchOutcome::Match
        );
        // NotIn: a hit still rules the release out, a miss can't confirm it.
        let group = group_audio_lang(SetOp::NotIn, &["eng"]);
        assert_eq!(
            group.match_outcome(&info_with_addon_langs(&["mul", "eng"]), None),
            MatchOutcome::NoMatch
        );
        assert_eq!(
            group.match_outcome(&info_with_addon_langs(&["mul", "fre"]), None),
            MatchOutcome::PassThrough
        );
    }

    #[test]
    fn multi_audio_tags_in_release_names() {
        let more_than_listed = |name: &str| {
            release_name_audio_languages(&info(name))
                .iter()
                .any(|code| code == "mul" || code == "und")
        };
        for name in [
            "Film.2020.MULTi.FRENCH.1080p.WEB-DL.x264-GRP.mkv",
            "Film 2020 MULTi-AUDiO 1080p",
            "[Grp] Show - 01 [1080p][Dual Audio].mkv",
            "Show.S01E01.Dual-Audio.1080p.mkv",
        ] {
            assert!(more_than_listed(name), "{name}");
        }
        for name in [
            "Film.2020.1080p.WEB-DL.x264-GRP.mkv",
            "Film.2020.MULTiSUBS.1080p.WEB-DL.x264-GRP.mkv",
            "Multiverse.2020.1080p.mkv",
            "Dual.2022.1080p.mkv",
        ] {
            assert!(!more_than_listed(name), "{name}");
        }
    }

    // Probe data, when present, wins over what the addon reports.
    #[test]
    fn audio_lang_probe_data_wins_over_addon_languages() {
        let group = group_audio_lang(SetOp::Is, &["spa"]);
        assert_eq!(
            group.match_outcome(
                &info_with_addon_langs(&["spa"]),
                Some(&probe_with_langs(&["eng"]))
            ),
            MatchOutcome::NoMatch
        );
        assert_eq!(
            group.match_outcome(
                &info_with_addon_langs(&["eng"]),
                Some(&probe_with_langs(&["spa"]))
            ),
            MatchOutcome::Match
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

    // --- detect_stream_quality ---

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

    /// A group by resolution, with its own id so pools can be looked up.
    fn resolution_group(resolution: StreamResolution, hidden: bool) -> StreamGroup {
        StreamGroup {
            id: Uuid::new_v4(),
            name: format!("{resolution:?}"),
            filter: StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![StreamRule::Resolution {
                    op: SetOp::In,
                    values: vec![resolution],
                }],
            },
            priority: 0,
            enabled: true,
            hidden,
            created_at: String::new(),
        }
    }

    fn release(filename: &str) -> Media {
        Media {
            id: Uuid::new_v4(),
            stream_info: Some(info(filename)),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn group_names_use_the_parent_title() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mut group = resolution_group(StreamResolution::R1080p, false);
        let mut series = Media {
            kind: MediaKind::Series,
            title: "Series".into(),
            external_ids: crate::db::ExternalIds {
                tmdb: Some(100),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();
        for (tmdb_id, kind, original, translated, expected) in [
            (
                1,
                MediaKind::Movie,
                "The Odyssey",
                Some("A Odisseia"),
                "A Odisseia 🇵🇹",
            ),
            (2, MediaKind::Movie, "1917", None, "1917 🇵🇹"),
            (3, MediaKind::Episode, "Pilot", Some("Piloto"), "Piloto 🇵🇹"),
            (4, MediaKind::Episode, "Ozymandias", None, "Ozymandias 🇵🇹"),
        ] {
            let mut parent = Media {
                title: original.into(),
                idx: (kind == MediaKind::Episode).then_some(tmdb_id),
                grandparent_id: (kind == MediaKind::Episode).then_some(series.id),
                kind,
                external_ids: crate::db::ExternalIds {
                    tmdb: Some(tmdb_id),
                    ..Default::default()
                },
                ..Default::default()
            };
            parent
                .save(db)
                .await
                .unwrap();
            let language = "pt-PT"
                .parse()
                .unwrap();
            if let Some(translated) = translated {
                crate::db::MediaTranslation::set_manual(
                    db,
                    parent.id,
                    &language,
                    Some(translated),
                    None,
                )
                .await
                .unwrap();
            }
            let filename = format!("{original}.1080p.WEB-DL.mkv");
            let source = Media {
                title: filename.clone(),
                parent_id: Some(parent.id),
                kind: MediaKind::Stream,
                ..release(&filename)
            };
            for (name, label) in [
                ("{title} 🇵🇹", expected.to_owned()),
                ("HD {year}", "HD {year}".into()),
                ("", auto_name(&group.filter)),
            ] {
                group.name = name.into();
                let listed = StreamGroup::lay_out(
                    db,
                    &parent,
                    Some(&language),
                    std::slice::from_ref(&group),
                    vec![source.clone()],
                    false,
                    false,
                )
                .await;
                let [representative] = listed.as_slice() else {
                    panic!("expected one representative")
                };
                assert_eq!(representative.title, label);
                assert_eq!(representative.id, source.id);
                assert_eq!(representative.group_id, Some(group.id));
            }
        }
    }

    /// Auto-play plays a group's representative; a dead one must fall back as
    /// an explicit pick of the group does (#910): the group's other streams,
    /// then each later group's, best first, each once. A hidden group lists no
    /// representative, so it has no pool of its own.
    #[test]
    fn a_group_falls_back_to_its_streams_then_later_groups() {
        let hd = resolution_group(StreamResolution::R1080p, false);
        let uhd = resolution_group(StreamResolution::R2160p, false);
        let sd = resolution_group(StreamResolution::R720p, true);
        let hd_a = release("Show.S01E01.1080p.WEB-DL.x264-A.mkv");
        let uhd_a = release("Show.S01E01.2160p.WEB-DL.x265-A.mkv");
        let hd_b = release("Show.S01E01.1080p.WEB-DL.x264-B.mkv");
        let sd_a = release("Show.S01E01.720p.WEB-DL.x264-A.mkv");
        let sources = vec![hd_a.clone(), uhd_a.clone(), hd_b.clone(), sd_a.clone()];
        let groups = vec![hd.clone(), uhd.clone(), sd.clone()];

        let listed =
            StreamGroup::lay_out_sources(None, &groups, sources.clone(), false, false);
        assert_eq!(
            listed
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![hd_a.id, uhd_a.id],
            "one representative per shown group"
        );

        let pools = StreamGroup::fallback_pools(&groups, &sources, true);
        let ids = |group: &StreamGroup| {
            pools
                .get(&group.id)
                .map(|pool| {
                    pool.iter()
                        .map(|s| s.id)
                        .collect::<Vec<_>>()
                })
        };
        assert_eq!(ids(&hd), Some(vec![hd_a.id, hd_b.id, uhd_a.id, sd_a.id]));
        assert_eq!(ids(&uhd), Some(vec![uhd_a.id, sd_a.id]));
        assert_eq!(ids(&sd), None);
    }

    /// "List grouped streams too": the groups stay on top, one entry each,
    /// then every stream in list order, the ones a group stands in for
    /// included. A hidden group's matches still leave the list, and
    /// `show_ungrouped` alone still decides the unmatched streams.
    #[test]
    fn list_grouped_keeps_a_groups_streams_below_the_groups() {
        let hd = resolution_group(StreamResolution::R1080p, false);
        let uhd = resolution_group(StreamResolution::R2160p, false);
        let sd = resolution_group(StreamResolution::R720p, true);
        let hd_a = release("Show.S01E01.1080p.WEB-DL.x264-A.mkv");
        let uhd_a = release("Show.S01E01.2160p.WEB-DL.x265-A.mkv");
        let hd_b = release("Show.S01E01.1080p.WEB-DL.x264-B.mkv");
        let sd_a = release("Show.S01E01.720p.WEB-DL.x264-A.mkv");
        let other = release("Show.S01E01.480p.WEB-DL.x264-A.mkv");
        let sources = vec![
            hd_a.clone(),
            uhd_a.clone(),
            hd_b.clone(),
            sd_a.clone(),
            other.clone(),
        ];
        let groups = vec![hd.clone(), uhd.clone(), sd.clone()];
        let layout = |show_ungrouped, list_grouped| {
            StreamGroup::lay_out_sources(
                None,
                &groups,
                sources.clone(),
                show_ungrouped,
                list_grouped,
            )
            .iter()
            .map(|s| (s.id, s.group_id))
            .collect::<Vec<_>>()
        };

        assert_eq!(
            layout(true, true),
            vec![
                (hd_a.id, Some(hd.id)),
                (uhd_a.id, Some(uhd.id)),
                (hd_a.id, None),
                (uhd_a.id, None),
                (hd_b.id, None),
                (other.id, None),
            ],
            "groups first, then every stream but the hidden group's"
        );
        assert_eq!(
            layout(false, true),
            vec![
                (hd_a.id, Some(hd.id)),
                (uhd_a.id, Some(uhd.id)),
                (hd_a.id, None),
                (uhd_a.id, None),
                (hd_b.id, None),
            ],
            "unmatched streams still follow show_ungrouped"
        );
        assert_eq!(
            layout(true, false),
            vec![
                (hd_a.id, Some(hd.id)),
                (uhd_a.id, Some(uhd.id)),
                (other.id, None),
            ],
            "off: a group stands in for its streams, as before"
        );
        let first =
            StreamGroup::lay_out_sources(None, &groups, sources.clone(), true, true);
        assert_eq!(
            first[0].title,
            hd.display_name(),
            "auto-play: the first group's representative"
        );
    }

    /// A film's cuts stay apart (a "4K" group could be the Extended Edition):
    /// the groups take the standard cut's releases, a Theatrical one included,
    /// and each other cut is one version named by the cut, after the groups.
    #[test]
    fn a_films_cuts_are_versions_of_their_own() {
        let hd = resolution_group(StreamResolution::R1080p, false);
        let uhd = resolution_group(StreamResolution::R2160p, false);
        let extended_uhd = release("Film.2001.EXTENDED.2160p.UHD.BluRay.x265-A.mkv");
        let theatrical_uhd = release("Film.2001.Theatrical.2160p.BluRay.x265-B.mkv");
        let extended_hd = release("Film.2001.Extended.Edition.1080p.BluRay.x264-C.mkv");
        let plain_hd = release("Film.2001.1080p.BluRay.x264-D.mkv");
        let dc = release("Film.2001.Directors.Cut.1080p.WEB-DL.x264-E.mkv");
        let sources = vec![
            extended_uhd.clone(),
            theatrical_uhd.clone(),
            extended_hd.clone(),
            plain_hd.clone(),
            dc.clone(),
        ];
        let groups = vec![uhd.clone(), hd.clone()];
        let listed =
            StreamGroup::lay_out_sources(None, &groups, sources.clone(), true, false);
        assert_eq!(
            listed
                .iter()
                .map(|s| (
                    s.id,
                    s.title
                        .as_str()
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    theatrical_uhd.id,
                    uhd.display_name()
                        .as_str()
                ),
                (
                    plain_hd.id,
                    hd.display_name()
                        .as_str()
                ),
                (extended_uhd.id, "Extended Edition"),
                (dc.id, "Director's Cut"),
            ],
            "the standard cut's formats, then one version per other cut, which \
             stands in for its releases as a group does"
        );
        let pools = StreamGroup::fallback_pools(&groups, &sources, true);
        assert_eq!(
            pools[&uhd.id]
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![theatrical_uhd.id, plain_hd.id],
            "a group falls back within the standard cut"
        );
        let extended = listed[2]
            .group_id
            .expect("a cut's version has the cut's id");
        assert_eq!(
            pools[&extended]
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![extended_uhd.id, extended_hd.id],
            "and a cut within itself"
        );
    }

    /// Clients keep a version's id, so a cut's never changes: not with the
    /// release behind it, and not with a new version of the server.
    #[test]
    fn a_cut_keeps_its_id() {
        let uhd = resolution_group(StreamResolution::R2160p, false);
        let standard = release("Film.2001.2160p.BluRay.x265-A.mkv");
        let extended_id = |releases: &[&str]| {
            let mut sources = vec![standard.clone()];
            sources.extend(
                releases
                    .iter()
                    .map(|name| release(name)),
            );
            StreamGroup::lay_out_sources(
                None,
                std::slice::from_ref(&uhd),
                sources,
                true,
                false,
            )[1]
            .group_id
        };
        let id = uuid::uuid!("92e633e8-0d1b-563f-bdd1-d4ab03543fe3");
        assert_eq!(
            extended_id(&[
                "Film.2001.Extended.2160p.BluRay.x265-B.mkv",
                "Film.2001.Extended.1080p.BluRay.x264-C.mkv",
            ]),
            Some(id)
        );
        assert_eq!(
            extended_id(&["Film.2001.Extended.2160p.WEB-DL.x265-D.mkv"]),
            Some(id)
        );
        let group = cut_group(&id).unwrap();
        assert_eq!(group.title, "Extended Edition");
        assert!(cut_group(&uhd.id).is_none());
        let ids: HashSet<&Uuid> = cut_ids()
            .iter()
            .collect();
        assert_eq!(ids.len(), CUTS.len(), "each cut has its own");
    }

    /// A group that only matches another cut takes that one, in its own place
    /// and under its own name: a library with just the Extended Cut stays on top.
    /// It falls back within the cut, which has no version of its own then.
    #[test]
    fn a_group_takes_another_cut_when_it_has_no_standard_one() {
        let uhd = resolution_group(StreamResolution::R2160p, false);
        let hd = resolution_group(StreamResolution::R1080p, false);
        let extended_uhd = release("Film.2001.Extended.2160p.BluRay.x265-A.mkv");
        let extended_hd = release("Film.2001.Extended.1080p.BluRay.x264-B.mkv");
        let standard_sd = release("Film.2001.720p.WEB-DL.x264-C.mkv");
        let standard_hd = release("Film.2001.1080p.WEB-DL.x264-D.mkv");
        let listed = |groups: &[StreamGroup], sources: &[&Media]| {
            let sources: Vec<Media> = sources
                .iter()
                .map(|s| (*s).clone())
                .collect();
            let pools: HashMap<Uuid, Vec<Uuid>> =
                StreamGroup::fallback_pools(groups, &sources, true)
                    .into_iter()
                    .map(|(id, pool)| {
                        (
                            id,
                            pool.iter()
                                .map(|s| s.id)
                                .collect(),
                        )
                    })
                    .collect();
            let listed: Vec<(Uuid, String)> =
                StreamGroup::lay_out_sources(None, groups, sources, true, false)
                    .into_iter()
                    .map(|s| (s.id, s.title))
                    .collect();
            (listed, pools)
        };
        let uhd_extended = (
            extended_uhd.id,
            format!("{} · Extended Edition", uhd.display_name()),
        );

        let (only_group, pools) = listed(
            std::slice::from_ref(&uhd),
            &[&standard_sd, &extended_hd, &extended_uhd],
        );
        assert_eq!(
            only_group,
            [
                uhd_extended.clone(),
                (standard_sd.id, String::new()),
                (extended_hd.id, String::new()),
            ]
        );
        assert_eq!(pools[&uhd.id], [extended_uhd.id]);

        // The next group has a standard release and keeps to that.
        let (two_groups, pools) = listed(
            &[uhd.clone(), hd.clone()],
            &[&standard_hd, &extended_hd, &extended_uhd],
        );
        assert_eq!(
            two_groups,
            [uhd_extended, (standard_hd.id, hd.display_name())]
        );
        assert_eq!(pools[&uhd.id], [extended_uhd.id, extended_hd.id]);
        assert_eq!(pools[&hd.id], [standard_hd.id]);

        // A 4K group that keeps to its standard release doesn't hide the other
        // cut's 4K one when the 1080p group takes that cut.
        let standard_uhd = release("Film.2001.2160p.WEB-DL.x265-E.mkv");
        let (both, pools) = listed(
            &[uhd.clone(), hd.clone()],
            &[&standard_uhd, &extended_hd, &extended_uhd],
        );
        assert_eq!(
            both,
            [
                (standard_uhd.id, uhd.display_name()),
                (
                    extended_hd.id,
                    format!("{} · Extended Edition", hd.display_name())
                ),
                (extended_uhd.id, "Extended Edition".to_string()),
            ]
        );
        assert_eq!(
            pools[&cut_id("Extended Edition")],
            [extended_uhd.id, extended_hd.id]
        );

        // What a hidden group matches is not taken.
        let hidden = resolution_group(StreamResolution::R2160p, true);
        let (with_hidden, _) = listed(&[uhd, hidden], &[&standard_sd, &extended_uhd]);
        assert_eq!(with_hidden, [(standard_sd.id, String::new())]);
    }

    /// Play takes the first source: when a user's filter leaves a cut's version
    /// but no group, the standard streams come before it.
    #[test]
    fn another_cut_never_leads_a_standard_release() {
        let mut extended = release("Film.2001.Extended.2160p.BluRay.x265-A.mkv");
        extended.group_id = Some(cut_id("Extended Edition"));
        let extended_hd = release("Film.2001.Extended.1080p.BluRay.x264-B.mkv");
        let standard = release("Film.2001.720p.WEB-DL.x264-C.mkv");
        let mut sources = [extended.clone(), extended_hd.clone(), standard.clone()];
        list_parts(&mut sources);
        assert_eq!(
            sources.map(|s| s.id),
            [standard.id, extended.id, extended_hd.id]
        );
    }

    /// "List ungrouped streams" off leaves another cut's releases that no group
    /// matches out too: out of the list, and out of what the cut's version
    /// falls back to.
    #[test]
    fn a_cut_has_no_ungrouped_releases_when_they_are_off() {
        let uhd = resolution_group(StreamResolution::R2160p, false);
        let groups = [uhd.clone()];
        let extended_sd = release("Film.2001.Extended.720p.WEB-DL.x264-A.mkv");
        let extended_uhd = release("Film.2001.Extended.2160p.BluRay.x265-B.mkv");
        let dc = release("Film.2001.Directors.Cut.1080p.WEB-DL.x264-C.mkv");
        let standard = release("Film.2001.2160p.BluRay.x265-D.mkv");
        let sources = vec![
            extended_sd.clone(),
            extended_uhd.clone(),
            dc.clone(),
            standard.clone(),
        ];
        let layout = |show_ungrouped, list_grouped| {
            StreamGroup::lay_out_sources(
                None,
                &groups,
                sources.clone(),
                show_ungrouped,
                list_grouped,
            )
            .iter()
            .map(|s| s.id)
            .collect::<Vec<_>>()
        };
        assert_eq!(
            layout(true, false),
            [standard.id, extended_uhd.id, extended_sd.id, dc.id],
            "what no group matches is listed on its own"
        );
        assert_eq!(layout(false, false), [standard.id, extended_uhd.id]);
        assert_eq!(
            layout(false, true),
            [standard.id, extended_uhd.id, extended_uhd.id, standard.id],
            "list_grouped lists the matched ones only"
        );

        let pool = |cut, show_ungrouped| {
            StreamGroup::fallback_pools(&groups, &sources, show_ungrouped)
                .get(&cut_id(cut))
                .map(|pool| {
                    pool.iter()
                        .map(|s| s.id)
                        .collect::<Vec<_>>()
                })
        };
        assert_eq!(
            pool("Extended Edition", true),
            Some(vec![extended_uhd.id, extended_sd.id])
        );
        assert_eq!(pool("Extended Edition", false), Some(vec![extended_uhd.id]));
        assert_eq!(pool("Director's Cut", false), None);
    }

    /// An enabled group that shows nothing for a title doesn't touch its other
    /// cuts either: they keep their names and the addon's order (#1104).
    #[test]
    fn a_cut_no_group_matches_stays_ungrouped() {
        let extended_uhd = release("Film.2001.Extended.2160p.BluRay.x265-A.mkv");
        let extended_hd = release("Film.2001.Extended.1080p.BluRay.x264-B.mkv");
        let standard_uhd = release("Film.2001.2160p.BluRay.x265-C.mkv");
        let standard_hd = release("Film.2001.1080p.BluRay.x264-D.mkv");
        let sources = vec![
            extended_uhd.clone(),
            standard_uhd.clone(),
            extended_hd.clone(),
            standard_hd.clone(),
        ];
        let listed = |group: StreamGroup, sources: &[Media]| {
            StreamGroup::lay_out_sources(None, &[group], sources.to_vec(), true, false)
                .into_iter()
                .map(|s| (s.id, s.title))
                .collect::<Vec<_>>()
        };
        let own = |s: &Media| (s.id, String::new());

        let sd = resolution_group(StreamResolution::R720p, false);
        assert_eq!(
            listed(sd.clone(), &sources),
            sources
                .iter()
                .map(own)
                .collect::<Vec<_>>(),
            "nothing matches the group"
        );
        assert!(StreamGroup::fallback_pools(&[sd], &sources, true).is_empty());

        let hidden_hd = resolution_group(StreamResolution::R1080p, true);
        assert_eq!(
            listed(hidden_hd, &sources),
            [own(&extended_uhd), own(&standard_uhd)],
            "a hidden group only takes its matches out"
        );

        // Only what the group matches goes into the cut's version.
        let hd = resolution_group(StreamResolution::R1080p, false);
        assert_eq!(
            listed(hd.clone(), &sources),
            [
                (standard_hd.id, hd.display_name()),
                (extended_hd.id, "Extended Edition".to_string()),
                own(&extended_uhd),
                own(&standard_uhd),
            ]
        );
    }

    /// Within a cut the groups' order of formats holds: with the 1080p group
    /// first, a cut's 1080p release stands for it though a 4K one is listed
    /// first. A release a hidden group matches is never its version.
    #[test]
    fn a_cut_is_picked_by_the_groups_order() {
        let hd = resolution_group(StreamResolution::R1080p, false);
        let uhd = resolution_group(StreamResolution::R2160p, false);
        let sd = resolution_group(StreamResolution::R720p, true);
        let extended_uhd = release("Film.2001.Extended.2160p.BluRay.x265-A.mkv");
        let extended_hd = release("Film.2001.Extended.1080p.BluRay.x264-B.mkv");
        let extended_sd = release("Film.2001.Extended.720p.WEB-DL.x264-C.mkv");
        let standard = release("Film.2001.2160p.BluRay.x265-D.mkv");
        let standard_hd = release("Film.2001.1080p.BluRay.x264-E.mkv");
        let sources = vec![
            standard.clone(),
            standard_hd.clone(),
            extended_sd.clone(),
            extended_uhd.clone(),
            extended_hd.clone(),
        ];
        let groups = [hd.clone(), uhd.clone(), sd];
        let listed =
            StreamGroup::lay_out_sources(None, &groups, sources.clone(), true, true);
        assert_eq!(
            listed
                .iter()
                .map(|s| (
                    s.id,
                    s.title
                        .as_str()
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    standard_hd.id,
                    hd.display_name()
                        .as_str()
                ),
                (
                    standard.id,
                    uhd.display_name()
                        .as_str()
                ),
                (extended_hd.id, "Extended Edition"),
                (standard.id, ""),
                (standard_hd.id, ""),
                (extended_uhd.id, ""),
                (extended_hd.id, ""),
            ],
            "the 1080p release for the cut; with list_grouped its releases \
             follow, the hidden group's left out"
        );
    }

    /// A client picks a group by its id (PlaybackInfo, HLS): it gets a release
    /// of the cut the group listed, and falls back within it.
    #[tokio::test]
    async fn a_picked_group_plays_the_cut_it_listed() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        for (idx, name) in [
            "Film.2001.EXTENDED.2160p.BluRay.x265-A.mkv",
            "Film.2001.EXTENDED.1080p.BluRay.x264-B.mkv",
            "Film.2001.2160p.BluRay.x265-C.mkv",
            "Film.2001.1080p.BluRay.x264-D.mkv",
        ]
        .into_iter()
        .enumerate()
        {
            Media {
                title: name.into(),
                kind: crate::db::MediaKind::Stream,
                parent_id: Some(movie.id),
                idx: Some(idx as i64),
                ..release(name)
            }
            .save(&ctx.db)
            .await
            .unwrap();
        }
        let mut groups = Vec::new();
        for (priority, resolution) in
            [StreamResolution::R2160p, StreamResolution::R1080p]
                .into_iter()
                .enumerate()
        {
            let group = resolution_group(resolution, false);
            groups.push(
                StreamGroup::create(
                    &ctx.db,
                    &group.name,
                    group.filter,
                    priority as i64,
                )
                .await
                .unwrap(),
            );
        }
        let titles = |streams: Vec<Media>| {
            streams
                .into_iter()
                .map(|s| s.title)
                .collect::<Vec<_>>()
        };
        let picked = StreamGroup::streams_for(&ctx.db, &groups[0].id, &movie.id, None)
            .await
            .unwrap();
        assert_eq!(titles(picked), ["Film.2001.2160p.BluRay.x265-C.mkv"]);
        let after = StreamGroup::streams_for_groups_after(
            &ctx.db,
            &groups[0].id,
            &movie.id,
            None,
        )
        .await
        .unwrap();
        assert_eq!(titles(after), ["Film.2001.1080p.BluRay.x264-D.mkv"]);

        // Without a standard 4K release the 4K group is listed with the other
        // cut, so that is what it plays and falls back to.
        sqlx::query("UPDATE media SET parent_id = NULL WHERE title = ?")
            .bind("Film.2001.2160p.BluRay.x265-C.mkv")
            .execute(&ctx.db)
            .await
            .unwrap();
        let picked = StreamGroup::streams_for(&ctx.db, &groups[0].id, &movie.id, None)
            .await
            .unwrap();
        assert_eq!(
            titles(picked),
            ["Film.2001.EXTENDED.2160p.BluRay.x265-A.mkv"]
        );
        let after = StreamGroup::streams_for_groups_after(
            &ctx.db,
            &groups[0].id,
            &movie.id,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            titles(after),
            ["Film.2001.EXTENDED.1080p.BluRay.x264-B.mkv"]
        );

        // A cut picked by its id: its own releases, the ones no group matches
        // only while ungrouped streams are listed.
        let name = "Film.2001.EXTENDED.720p.WEB-DL.x264-E.mkv";
        Media {
            title: name.into(),
            kind: MediaKind::Stream,
            parent_id: Some(movie.id),
            idx: Some(4),
            ..release(name)
        }
        .save(&ctx.db)
        .await
        .unwrap();
        let extended = async || {
            let id = cut_id("Extended Edition");
            let mut streams = StreamGroup::streams_for(&ctx.db, &id, &movie.id, None)
                .await
                .unwrap();
            streams.extend(
                StreamGroup::streams_for_groups_after(&ctx.db, &id, &movie.id, None)
                    .await
                    .unwrap(),
            );
            titles(streams)
        };
        let grouped = [
            "Film.2001.EXTENDED.2160p.BluRay.x265-A.mkv",
            "Film.2001.EXTENDED.1080p.BluRay.x264-B.mkv",
        ];
        assert_eq!(extended().await, [grouped[0], grouped[1], name]);
        let mut config = Settings::get_config_or_default(&ctx.db).await;
        config.stream_groups_show_ungrouped = Some(false);
        Settings::set_config(&ctx.db, &config)
            .await
            .unwrap();
        assert_eq!(extended().await, grouped);
    }

    /// A title released only as one other cut has its groups and their
    /// fallback like any title.
    #[test]
    fn the_only_cut_there_is_is_laid_out_in_groups() {
        let hd = resolution_group(StreamResolution::R1080p, false);
        let uhd = resolution_group(StreamResolution::R2160p, false);
        let only_uhd = release("Film.2001.UNRATED.2160p.BluRay.x265-A.mkv");
        let only_hd = release("Film.2001.UNRATED.1080p.BluRay.x264-B.mkv");
        let sources = vec![only_uhd.clone(), only_hd.clone()];
        let groups = vec![uhd.clone(), hd.clone()];
        let listed =
            StreamGroup::lay_out_sources(None, &groups, sources.clone(), true, false);
        assert_eq!(
            listed
                .iter()
                .map(|s| (s.id, s.group_id))
                .collect::<Vec<_>>(),
            vec![(only_uhd.id, Some(uhd.id)), (only_hd.id, Some(hd.id))]
        );
        assert_eq!(
            StreamGroup::fallback_pools(&groups, &sources, true)[&uhd.id]
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![only_uhd.id, only_hd.id]
        );
    }

    #[test]
    fn a_cut_is_read_from_the_name_but_not_from_the_title() {
        assert_eq!(
            cut_in_name(
                "Film.1979.Final.Cut.UHD.BluRay.2160p.TrueHD.Atmos.7.1.DV.HEVC.HYBRID.REMUX-GROUP.mkv"
            ),
            Some("Final Cut")
        );
        assert_eq!(
            cut_in_name("Long Film Redux 2001 1080p BluRay x264.mkv"),
            Some("Redux")
        );
        assert_eq!(
            cut_in_name("Film.1982.Directors.Cut.1080p.BluRay.x264.mkv"),
            Some("Director's Cut")
        );
        assert_eq!(
            cut_in_name("Movie.2026.UNRATED.1080p.WEB-DL.mkv"),
            Some("Unrated")
        );
        assert_eq!(
            cut_in_name("Uncut.Stones.2019.Extended.1080p.WEB-DL.x264.mkv"),
            Some("Extended Edition")
        );
        assert_eq!(
            cut_in_name("Film.2026.IMAX.Extended.2160p.WEB-DL.mkv"),
            Some("Extended Edition")
        );
        assert_eq!(
            cut_in_name("Film.2014.Rogue.Cut.1080p.BluRay.x264.mkv"),
            Some("Rogue Cut")
        );
        assert_eq!(
            cut_in_name("Film.2017.Assembly.Cut.1080p.WEB-DL.mkv"),
            Some("Assembly Cut")
        );
        assert_eq!(cut_in_name("Final.Cut.2022.1080p.BluRay.x264.mkv"), None);
        assert_eq!(cut_in_name("The.Final.Cut.2004.1080p.WEB-DL.mkv"), None);
        for standard in [
            "Movie.2026.Theatrical.Cut.1080p.BluRay.mkv",
            "Movie.2026.IMAX.2160p.WEB-DL.mkv",
            "Movie.1999.REMASTERED.1080p.BluRay.mkv",
            "Movie.2026.1080p.WEB-DL.mkv",
            // An edition's word in the title.
            "Uncut.Stones.2019.2160p.WEB-DL.x265.mkv",
            "Ultimate.Heroes.2006.1080p.BluRay.x264.mkv",
            "The.Ultimate.Contest.S30E01.1080p.WEB.h264.mkv",
            "Small.Town.Bigger.Louder.and.Uncut.1999.1080p.BluRay.x264.mkv",
            "Small Town Bigger, Louder & Uncut (1999) 2160p WEB-DL.mkv",
            "Festival.2005.1080p.WEB-DL.x264.mkv",
            "Unrated.2009.1080p.BluRay.x264.mkv",
        ] {
            assert_eq!(cut_in_name(standard), None, "{standard}");
        }
    }

    fn group_with(rules: Vec<StreamRule>, match_mode: FilterMatchMode) -> StreamGroup {
        StreamGroup {
            id: Uuid::nil(),
            name: "new rules".to_string(),
            filter: StreamFilter { match_mode, rules },
            priority: 0,
            enabled: true,
            hidden: false,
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
}

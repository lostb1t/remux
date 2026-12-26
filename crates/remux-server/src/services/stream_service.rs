use crate::{
    AppContext, api,
    common::{TickUnit, ToRunTimeTicks},
    db,
    device_profile::SourceRankingContext,
    ids::{ItemId, StreamGroupId, UserId},
    playback::probe::{
        ProbeOutcome, is_rejected_master_playlist, probe_stream, resolve_stream_root,
    },
};
use remux_sdks::{remux::StreamFilter, remuxdb};
use tracing::{debug, warn};
use uuid::Uuid;

/// Result of probing a single stream candidate.
pub(crate) struct ProbeResult {
    /// Probed source info with id/name/path/remux already stamped.
    pub source: api::MediaSourceInfo,
    /// Original candidate stream (needed for RTSP check, subtitle extraction).
    pub stream: db::Media,
    /// Effective stream post-fallback (may differ from `stream` if probe failed over).
    pub effective_stream: db::Media,
    /// Whether on-demand subtitle extraction is feasible for `effective_stream`.
    pub allow_subtitle_extraction: bool,
    /// Addon subtitles fetched for `effective_stream`'s release, alongside its
    /// probe. Empty for candidates that were not probed.
    pub external_subtitles: Vec<crate::addons::SubtitleInfo>,
}

/// The source for a live HLS stream the client plays itself (see
/// `ProbeOrigin::Passthrough`): what the stream row knows, as an `hls`
/// container, as Jellyfin labels HLS sources; Jellyfin Web's `isHls` checks it
/// to play the source with hls.js.
fn hls_passthrough_source(stream: &db::Media) -> api::MediaSourceInfo {
    let mut source = api::MediaSourceInfo::from(stream.clone());
    source.container = Some(api::VideoContainer::Other("hls".to_string()));
    source.remux = Some(api::MediaSourceRemuxInfo {
        provider_info: None,
        source: Some(remux_sdks::remux::ProbeOrigin::Passthrough),
    });
    source
}

/// What a subtitle addon needs to match subtitles to this exact release.
fn subtitle_query_for(stream: &db::Media) -> crate::addons::SubtitleQuery {
    let info = stream
        .stream_info
        .as_ref();
    crate::addons::SubtitleQuery {
        filename: info.and_then(|info| {
            info.filename
                .clone()
        }),
        video_size: info.and_then(|info| info.size),
        video_hash: info.and_then(|info| {
            info.video_hash
                .as_deref()
                .filter(|h| !h.is_empty())
                .map(String::from)
        }),
    }
}

async fn ensure_local_video_hash(
    db: &sqlx::SqlitePool,
    stream: &db::Media,
) -> Option<String> {
    let crate::stream::StreamDescriptor::Local(path) = &stream
        .stream_info
        .as_ref()?
        .descriptor
    else {
        return None;
    };
    let path = path.clone();
    let hash = match tokio::task::spawn_blocking(move || {
        crate::stream::compute_opensubtitles_hash(&path)
    })
    .await
    {
        Ok(Ok(Some(hash))) => hash,
        Ok(Ok(None)) => return None,
        Ok(Err(e)) => {
            tracing::debug!(id = %stream.id, error = %e, "failed to compute local video_hash");
            return None;
        }
        Err(e) => {
            tracing::warn!(id = %stream.id, error = %e, "video_hash task panicked");
            return None;
        }
    };
    if let Err(e) = db::Media::save_stream_video_hash(db, &stream.id, &hash).await {
        tracing::warn!(id = %stream.id, error = %e, "failed to save local video_hash");
    }
    Some(hash)
}

impl StreamService {
    /// The add-on subtitles for one stream's release: what PlaybackInfo
    /// advertises and what the subtitle download endpoint resolves an index
    /// against, so both ask with the same query and share a cache entry.
    pub(crate) async fn subtitles_for_stream(
        ctx: &AppContext,
        item: &mut db::Media,
        stream: &db::Media,
        background: bool,
        user_id: Option<Uuid>,
    ) -> Vec<crate::addons::SubtitleInfo> {
        let mut query = subtitle_query_for(stream);
        if query
            .video_hash
            .is_none()
        {
            query.video_hash = ensure_local_video_hash(&ctx.db, stream).await;
        }
        ctx.addons
            .fetch_subtitles(item, &query, ctx, background, user_id)
            .await
    }
}

/// Result of `StreamService::probe_candidates`.
pub(crate) struct ProbedStreams {
    pub results: Vec<ProbeResult>,
    /// True when the client named a specific stream — keep its UUID, don't override to item_id.
    pub specific_requested: bool,
}

/// The inputs `MediaSourceInfo::resolve_default_streams` takes, so ranking
/// judges each source by the audio/subtitle tracks the caller will actually
/// resolve for it (e.g. a subtitle default that would need burn-in).
#[derive(Clone, Copy)]
pub(crate) struct DefaultStreamPrefs<'a> {
    pub user_cfg: &'a api::UserConfiguration,
    pub server_metadata_language: Option<&'a str>,
    pub original_language: Option<&'a str>,
    pub requested_audio: Option<i64>,
    pub requested_subtitle: Option<i64>,
    pub remembered_audio: Option<i64>,
    pub remembered_subtitle: Option<i64>,
    pub remembered_languages: &'a remux_sdks::remux::RememberedLanguages,
    /// What the user last got another episode of the show from; a source
    /// that continues it ranks first among equally fit sources.
    pub continuation: Continuation<'a>,
}

/// What the user last got another episode of the show from: the add-on's
/// `bingeGroup` (per series) and, for add-ons that send none, the torrent
/// info hash (per season).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Continuation<'a> {
    pub binge_group: Option<&'a str>,
    pub info_hash: Option<&'a str>,
}

impl Continuation<'_> {
    /// Whether `source` continues it: same binge group when the source has
    /// one, else same torrent.
    pub fn continued_by(&self, source: &db::Media) -> bool {
        let Some(si) = source
            .stream_info
            .as_ref()
        else {
            return false;
        };
        match si
            .binge_group
            .as_deref()
            .filter(|group| !group.is_empty())
        {
            Some(group) => self.binge_group == Some(group),
            None => self
                .info_hash
                .zip(
                    si.torrent_info_hash
                        .as_deref(),
                )
                .is_some_and(|(season, own)| season.eq_ignore_ascii_case(own)),
        }
    }
}

pub(crate) struct StreamServiceConfig {
    pub ctx: AppContext,
    pub item_id: Uuid,
    pub requested_id: Option<Uuid>,
    pub show_ungrouped: bool,
    pub stream_filter: Option<StreamFilter>,
    pub user_id: Option<Uuid>,
}

/// Central service for stream selection on a single playback request.
///
/// Construct with `new()`, then call `resolve()` to do all async work (group detection,
/// stream loading, policy filtering). After that the selection and ID-mapping methods
/// are available with no further parameters.
pub(crate) struct StreamService {
    ctx: AppContext,
    pub item_id: Uuid,
    pub requested_id: Option<Uuid>,
    show_ungrouped: bool,
    stream_filter: Option<StreamFilter>,
    user_id: Option<Uuid>,
    /// Rank group representatives too (`stream_groups_auto_sort`); read in `load`.
    sort_groups: bool,
    /// Keep a group's streams listed below the groups
    /// (`stream_groups_list_grouped`); read in `load`.
    list_grouped: bool,
    // Populated by resolve()
    group: Option<(Uuid, String, Vec<db::Media>)>,
    stream: Option<db::Media>,
    pub streams: Vec<db::Media>,
    /// Per listed stream group, what a probe of its representative falls back
    /// to when auto-play picked it (see `StreamGroup::fallback_pools`).
    group_pools: std::collections::HashMap<Uuid, Vec<db::Media>>,
}

/// `streams` in the same order, except that releases whose probe failed
/// recently go last (see `probe_failed_recently`), so neither auto-play nor a
/// group's pick starts with one.
fn below_failed_probes(
    streams: Vec<db::Media>,
    store: &remux_utils::Store,
) -> Vec<db::Media> {
    let (failed, rest): (Vec<_>, Vec<_>) = streams
        .into_iter()
        .partition(|s| crate::playback::probe::probe_failed_recently(store, &s.id));
    rest.into_iter()
        .chain(failed)
        .collect()
}

/// The probe settings PlaybackInfo and a download probe with.
struct ProbeLimits {
    timeout: u64,
    timeout_p2p: u64,
    auto_next: bool,
    max_retries: usize,
}

impl From<&api::ServerConfiguration> for ProbeLimits {
    fn from(cfg: &api::ServerConfiguration) -> Self {
        Self {
            timeout: cfg
                .probe_timeout_secs
                .unwrap_or(20) as u64,
            timeout_p2p: cfg
                .probe_timeout_p2p_secs
                .unwrap_or(60) as u64,
            auto_next: cfg
                .auto_next_stream_on_probe_fail
                .unwrap_or(true),
            max_retries: cfg
                .max_probe_fallback_streams
                .unwrap_or(3) as usize,
        }
    }
}

/// A track PlaybackInfo listed for a session.
#[derive(Clone)]
struct AdvertisedTrack {
    index: i64,
    kind: api::MediaStreamType,
    language: Option<String>,
}

/// How long a playback session may go without a report and still count as the
/// one a PlaybackInfo continues.
const RUNNING_RELEASE_WINDOW: chrono::Duration = chrono::Duration::minutes(5);

impl StreamService {
    /// Capability-ranks `items` best-first. `describe` yields each item's
    /// `MediaSourceInfo` and whether on-demand subtitle extraction is
    /// feasible for it (only ever true for a local source) — the one place
    /// that per-source flag is applied, so every caller ranks the same way.
    /// Stable: sources the key ranks equal keep their input order, which
    /// `SortMediaSourcesMode::AddonOrder` relies on. The items `same_release`
    /// marks rank first among those with the same fit, readiness and cost.
    pub fn rank_sources<T>(
        items: &mut [T],
        ranking: crate::device_profile::SourceRankingContext<'_>,
        same_release: impl Fn(&T) -> bool,
        describe: impl Fn(&T) -> (api::MediaSourceInfo, bool),
    ) {
        items.sort_by_cached_key(|item| {
            let (info, allow_subtitle_extraction) = describe(item);
            std::cmp::Reverse(
                ranking
                    .sort_key(&info, allow_subtitle_extraction)
                    .with_same_release(ranking.mode, same_release(item)),
            )
        });
    }

    /// Whether on-demand subtitle extraction is feasible for each source,
    /// keyed by source ID. Looked up concurrently.
    pub async fn subtitle_extraction_by_id(
        db: &sqlx::SqlitePool,
        sources: &[db::Media],
    ) -> std::collections::HashMap<Uuid, bool> {
        futures::future::join_all(
            sources
                .iter()
                .map(|source| async {
                    (
                        source.id,
                        source
                            .allows_subtitle_extraction(db)
                            .await,
                    )
                }),
        )
        .await
        .into_iter()
        .collect()
    }

    /// Capability-ranks `sources` in place, best first, as PlaybackInfo and
    /// the item detail page both list them. Each source is judged on what is
    /// known without probing (cached probe data or a filename guess), after
    /// dropping embedded subtitles it cannot deliver and resolving its default
    /// streams — the same steps PlaybackInfo applies before its transcode
    /// decision. Leaves the order alone with sorting disabled, fewer than two
    /// sources, or stream-group representatives (admin-authored order) unless
    /// `include_groups`.
    ///
    /// Returns the subtitle-extraction flags it looked up (empty when it did
    /// not rank), so callers need not query them again.
    pub async fn rank_media_sources(
        db: &sqlx::SqlitePool,
        sources: &mut [db::Media],
        ranking: SourceRankingContext<'_>,
        prefs: DefaultStreamPrefs<'_>,
    ) -> std::collections::HashMap<Uuid, bool> {
        Self::rank_media_sources_with_groups(db, sources, ranking, prefs, false).await
    }

    /// [`Self::rank_media_sources`], optionally ranking stream-group
    /// representatives too (`include_groups`, the `stream_groups_auto_sort`
    /// setting). Each representative is its group's best stream, so it is
    /// judged like any other source. Without it a list holding a group keeps
    /// the admin-set group order.
    pub async fn rank_media_sources_with_groups(
        db: &sqlx::SqlitePool,
        sources: &mut [db::Media],
        ranking: SourceRankingContext<'_>,
        prefs: DefaultStreamPrefs<'_>,
        include_groups: bool,
    ) -> std::collections::HashMap<Uuid, bool> {
        if ranking.mode == remux_sdks::remux::SortMediaSourcesMode::Disabled
            || sources.len() < 2
            || (!include_groups
                && sources
                    .iter()
                    .any(|source| {
                        source
                            .group_id
                            .is_some()
                    }))
        {
            return Default::default();
        }
        let extraction = Self::subtitle_extraction_by_id(db, sources).await;
        let same_release = |source: &db::Media| {
            prefs
                .continuation
                .continued_by(source)
        };
        let describe = |source: &db::Media| {
            let allow_subtitle_extraction = extraction
                .get(&source.id)
                .copied()
                .unwrap_or(false);
            let mut info = api::MediaSourceInfo::from(source.clone());
            crate::conversions::apply_filename_guess(&mut info, source);
            info.media_streams
                .retain(|s| {
                    crate::device_profile::keeps_embedded_subtitle(
                        s,
                        ranking.device_profile,
                        allow_subtitle_extraction,
                        ranking.subtitle_mode,
                    )
                });
            info.resolve_default_streams_remembering(
                prefs.user_cfg,
                prefs.server_metadata_language,
                prefs.original_language,
                prefs.requested_audio,
                prefs.requested_subtitle,
                prefs.remembered_audio,
                prefs.remembered_subtitle,
                prefs.remembered_languages,
            );
            (info, allow_subtitle_extraction)
        };
        // The group entries stay above the streams listed below them
        // (`stream_groups_list_grouped`), each part ranked on its own, so a
        // group entry never lands between the streams.
        sources.sort_by_key(|source| {
            source
                .group_id
                .is_none()
        });
        let split = sources
            .iter()
            .position(|source| {
                source
                    .group_id
                    .is_none()
            })
            .unwrap_or(sources.len());
        let (groups, streams) = sources.split_at_mut(split);
        Self::rank_sources(groups, ranking, &same_release, &describe);
        Self::rank_sources(streams, ranking, &same_release, &describe);
        extraction
    }

    pub fn new(cfg: StreamServiceConfig) -> Self {
        Self {
            ctx: cfg.ctx,
            item_id: cfg.item_id,
            requested_id: cfg.requested_id,
            show_ungrouped: cfg.show_ungrouped,
            stream_filter: cfg.stream_filter,
            user_id: cfg.user_id,
            sort_groups: false,
            list_grouped: false,
            group: None,
            stream: None,
            streams: vec![],
            group_pools: Default::default(),
        }
    }

    /// Load the service from a pre-fetched media item (playbackinfo path).
    ///
    /// Populates `self.group`, `self.stream`, and `self.streams`. Must be called
    /// before any of the selection or ID-mapping methods.
    pub async fn load(
        &mut self,
        media: db::Media,
        ranking: Option<SourceRankingContext<'_>>,
        prefs: DefaultStreamPrefs<'_>,
    ) -> anyhow::Result<()> {
        let server_config = db::Settings::get_config_or_default(
            &self
                .ctx
                .db,
        )
        .await;
        self.sort_groups = server_config
            .stream_groups_auto_sort
            .unwrap_or(false);
        self.list_grouped = server_config
            .stream_groups_list_grouped
            .unwrap_or(false);
        if media.kind == db::MediaKind::StreamGroup {
            if let Ok(Some(mut parent)) = db::Media::get_by_id(
                &self
                    .ctx
                    .db,
                &self.item_id,
            )
            .await
            {
                let _ = self
                    .ctx
                    .addons
                    .refresh_streams(&mut parent, &self.ctx, self.user_id)
                    .await
                    .inspect_err(|e| tracing::error!("refresh_streams failed: {e:#}"));
            }
            self.resolve_stream_group(media, ranking, prefs)
                .await?;
            return Ok(());
        }

        let mut root = resolve_stream_root(
            &media,
            self.item_id,
            &self
                .ctx
                .db,
        )
        .await;

        let _ = self
            .ctx
            .addons
            .refresh_streams(&mut root, &self.ctx, self.user_id)
            .await
            .inspect_err(|e| tracing::error!("refresh_streams failed: {e:#}"));

        let root_kind = root
            .kind
            .clone();
        let db_streams = root
            .streams(
                &self
                    .ctx
                    .db,
            )
            .await?;
        let raw = if db_streams.is_empty() {
            // Root item can be the stream itself (e.g. locally-imported files)
            // but only when it carries a URL. Addon content uses the root as a
            // container — falling back to it when the addon returned no streams
            // would queue a probe against an item with no stream_info.
            if root
                .stream_info
                .is_some()
            {
                vec![root]
            } else {
                vec![]
            }
        } else {
            db_streams
        };

        // Best first before grouping, so a group's representative (its first
        // match) is its best stream for this device.
        let raw = self
            .ranked(raw, ranking, prefs)
            .await;
        let raw = below_failed_probes(
            raw,
            &self
                .ctx
                .store,
        );
        let groups = db::StreamGroup::list_enabled(
            &self
                .ctx
                .db,
        )
        .await
        .unwrap_or_default();
        let user_filter = self
            .stream_filter
            .as_ref()
            .filter(|sf| {
                !sf.rules
                    .is_empty()
            })
            .filter(|_| {
                matches!(root_kind, db::MediaKind::Movie | db::MediaKind::Episode)
            });
        // What a listed group falls back to, from the same streams the list is
        // made of: a stream the user's filter removes is never probed either.
        self.group_pools = match user_filter {
            Some(sf) => db::StreamGroup::fallback_pools(
                &groups,
                &db::apply_stream_filter(sf, raw.clone()),
            ),
            None => db::StreamGroup::fallback_pools(&groups, &raw),
        };
        let streams = db::StreamGroup::lay_out(
            &groups,
            raw,
            self.show_ungrouped,
            self.list_grouped,
        );
        let streams = if let Some(sf) = user_filter {
            let before = streams.len();
            let filtered = db::apply_stream_filter(sf, streams);
            debug!(
                streams_before = before,
                streams_after = filtered.len(),
                rules = sf
                    .rules
                    .len(),
                "stream filter applied"
            );
            filtered
        } else {
            debug!(
                has_filter = self
                    .stream_filter
                    .is_some(),
                "stream filter skipped"
            );
            streams
        };

        if streams.is_empty() {
            return Ok(());
        }
        self.stream = streams
            .first()
            .cloned();
        self.streams = streams;
        Ok(())
    }

    /// A client that picked a version holds that version's id as the item id
    /// (see `MediaResolveService::playable_item_id`). Playback is keyed by the
    /// item the version belongs to plus the version as the requested source, so
    /// swap them back: `(owner, Some(version))`. A group's [`VersionId`] comes
    /// back as its title and the plain group id, also when it is sent as the
    /// source. A requested source that is not one of the title's is dropped
    /// (see [`Self::source_of`]). Any other id is returned as is.
    ///
    /// [`VersionId`]: crate::services::VersionId
    pub(crate) async fn version_target(
        ctx: &AppContext,
        user_id: Option<UserId>,
        item_id: Uuid,
        requested_id: Option<Uuid>,
    ) -> (Uuid, Option<Uuid>) {
        let owner = match db::Media::get_by_id(&ctx.db, &item_id)
            .await
            .ok()
            .flatten()
        {
            Some(row) => match row.kind {
                db::MediaKind::Stream => row
                    .parent_id
                    .map(|owner| (owner, item_id)),
                db::MediaKind::StreamGroup => user_id
                    .and_then(|user_id| {
                        Self::get_group_item(&ctx.store, user_id, StreamGroupId(row.id))
                    })
                    .map(ItemId::uuid)
                    .map(|owner| (owner, item_id)),
                _ => None,
            },
            None => crate::services::VersionId::decode(&ctx.db, item_id)
                .await
                .map(|v| (v.owner, v.group)),
        };
        let title = match owner {
            Some((owner, _)) => owner,
            None => Self::persisted_id(ctx, item_id),
        };
        let requested_id = match requested_id {
            Some(requested) if requested != item_id => {
                Self::source_of(ctx, title, requested).await
            }
            requested => requested,
        };
        match owner {
            Some((owner, version)) => (
                owner,
                Some(
                    requested_id
                        .filter(|r| *r != item_id)
                        .unwrap_or(version),
                ),
            ),
            None => (item_id, requested_id),
        }
    }

    /// `requested` as a source of `title`, or `None` when it isn't one: another
    /// title, one of its streams or versions, or an id that names nothing.
    /// Jellyfin never plays a MediaSourceId that isn't one of the item's own
    /// sources. jellyfin-web sends the previous title's after a browser Back,
    /// which would play that title under this one and save its progress here.
    /// A stream group is shared by every title, so it is a source of any; a
    /// group's [`VersionId`] comes back as the plain group.
    ///
    /// [`VersionId`]: crate::services::VersionId
    async fn source_of(ctx: &AppContext, title: Uuid, requested: Uuid) -> Option<Uuid> {
        let row = db::Media::get_by_id(&ctx.db, &Self::persisted_id(ctx, requested))
            .await
            .ok()
            .flatten();
        let (source, of) = match row {
            Some(row) => (
                requested,
                match row.kind {
                    db::MediaKind::Stream => row.parent_id,
                    db::MediaKind::StreamGroup => None,
                    _ => Some(row.id),
                },
            ),
            None => {
                let version =
                    crate::services::VersionId::decode(&ctx.db, requested).await?;
                (version.group, Some(version.owner))
            }
        };
        of.is_none_or(|of| of == title)
            .then_some(source)
    }

    /// The stream a client's `tag` names: PlaybackInfo sets each source's `ETag`
    /// to the stream it picked, and clients echo it in the stream URL. `None`
    /// when it isn't one of `title`'s streams.
    pub(crate) async fn tagged_stream(
        ctx: &AppContext,
        title: Uuid,
        tag: &str,
    ) -> Option<Uuid> {
        let row = db::Media::get_by_id(&ctx.db, &Uuid::parse_str(tag).ok()?)
            .await
            .ok()
            .flatten()?;
        (row.kind == db::MediaKind::Stream
            && row.parent_id == Some(Self::persisted_id(ctx, title)))
        .then_some(row.id)
    }

    /// The row a search or catalog id was persisted as, else `id` itself (see
    /// `MediaResolveService::resolve_item`).
    fn persisted_id(ctx: &AppContext, id: Uuid) -> Uuid {
        ctx.store
            .get::<Uuid>(id.to_string())
            .map_or(id, |real| *real)
    }

    /// One-shot lookup for handlers that only need a single resolved stream (subtitles, video).
    ///
    /// Handles StreamGroup → best candidate, device preference, and explicit stream UUID.
    /// Returns the concrete `db::Media` to stream.
    pub async fn lookup(
        ctx: &AppContext,
        item_id: Uuid,
        requested_id: Option<Uuid>,
        device_key: Option<&str>,
        user_id: Option<Uuid>,
    ) -> anyhow::Result<db::Media> {
        let (item_id, requested_id) =
            Self::version_target(ctx, user_id.map(UserId), item_id, requested_id).await;
        let lookup_id = requested_id.unwrap_or(item_id);
        // Resolve the id the way PlaybackInfo does: `resolve_item` is
        // `get_by_id` plus the synthetic-id path (search/catalog ids that have
        // no row yet), so a client playing such an item reaches its streams.
        let media = crate::services::MediaResolveService::resolve_item(lookup_id, ctx)
            .await?
            .ok_or_else(|| anyhow::anyhow!("stream not found: {}", lookup_id))?;
        Self::dispatch_lookup(ctx, item_id, requested_id, device_key, user_id, media)
            .await
    }

    async fn dispatch_lookup(
        ctx: &AppContext,
        item_id: Uuid,
        requested_id: Option<Uuid>,
        device_key: Option<&str>,
        user_id: Option<Uuid>,
        media: db::Media,
    ) -> anyhow::Result<db::Media> {
        match media.kind {
            db::MediaKind::StreamGroup => {
                let gid = media.id;
                let scope = Some(
                    ctx.addons
                        .stream_scope(&ctx.db, user_id)
                        .await,
                );
                let mut candidates = db::StreamGroup::streams_for(
                    &ctx.db,
                    &gid,
                    &item_id,
                    scope.clone(),
                )
                .await?;
                if candidates.is_empty() {
                    return Err(anyhow::anyhow!(
                        "no streams available for group {}",
                        gid
                    ));
                }
                let cascade = db::StreamGroup::streams_for_groups_after(
                    &ctx.db, &gid, &item_id, scope,
                )
                .await
                .unwrap_or_default();
                candidates.extend(cascade);
                Ok(candidates.remove(0))
            }
            db::MediaKind::Movie
            | db::MediaKind::Episode
            | db::MediaKind::Track
            | db::MediaKind::TvChannel
            | db::MediaKind::TvProgram => {
                let mut media = media;
                let media_id = media.id;
                let _ = ctx
                    .addons
                    .refresh_streams(&mut media, ctx, user_id)
                    .await
                    .inspect_err(|e| tracing::error!("refresh_streams failed: {e:#}"));
                let mut sources = media
                    .streams(&ctx.db)
                    .await?;
                // Here `requested_id` resolved to a Movie/Episode/Track, so it
                // is an *item* id (auto-play, or the PlaybackInfo rewrite of
                // source[0].Id). An item's id is never one of its stream
                // ids, so matching it against `sources` can only fail; treat it
                // as auto-play and fall through to preference / first source.
                let specific_stream =
                    requested_id.filter(|&sid| sid != item_id && sid != media_id);
                if let Some(sid) = specific_stream {
                    sources
                        .into_iter()
                        .find(|s| s.id == sid)
                        .ok_or_else(|| anyhow::anyhow!("stream not found: {}", sid))
                } else {
                    // The device's PlaybackInfo pick first, then stored order.
                    let saved = device_key.and_then(|key| {
                        ctx.store
                            .get::<Uuid>(crate::store_keys::device_stream(item_id, key))
                    });
                    if let Some(pos) = saved.and_then(|sid| {
                        sources
                            .iter()
                            .position(|s| s.id == *sid)
                    }) {
                        sources[..=pos].rotate_right(1);
                    }
                    // No PlaybackInfo checked this source (Download,
                    // `/Videos/{id}/stream` without PlaybackInfo): take the
                    // first of a few that doesn't answer as gone, else the
                    // first, and keep the pick so Range requests get the same
                    // file. Not for live TV: the check can take the only IPTV
                    // slot.
                    let mut pick = 0;
                    if !matches!(
                        media.kind,
                        db::MediaKind::TvChannel | db::MediaKind::TvProgram
                    ) && let Some(head) = sources.first()
                    {
                        // Keyed by the head, so a changed device preference
                        // walks again.
                        let key = crate::store_keys::walked_stream(item_id, head.id);
                        let remembered = ctx
                            .store
                            .get::<Uuid>(&key)
                            .and_then(|sid| {
                                sources
                                    .iter()
                                    .position(|s| s.id == *sid)
                            });
                        if let Some(pos) = remembered {
                            pick = pos;
                        } else {
                            for (i, source) in sources
                                .iter()
                                .take(4)
                                .enumerate()
                            {
                                // A slow resolve keeps its place.
                                let gone = match &source.stream_info {
                                    Some(si) => {
                                        si.descriptor
                                            .availability()
                                            .await
                                            == Some(false)
                                    }
                                    None => false,
                                };
                                if !gone {
                                    pick = i;
                                    break;
                                }
                            }
                            // Every read restarts the TTL, so a long playback
                            // keeps its file.
                            ctx.store
                                .save_sliding(
                                    key,
                                    sources[pick].id,
                                    std::time::Duration::from_secs(10 * 60),
                                );
                        }
                    }
                    sources
                        .into_iter()
                        .nth(pick)
                        .ok_or_else(|| {
                            anyhow::anyhow!("no playable sources for {}", item_id)
                        })
                }
            }
            _ => Ok(media),
        }
    }

    /// `streams` best first by the media source sort mode, or as given when
    /// there is no ranking context (or sorting is disabled).
    async fn ranked(
        &self,
        mut streams: Vec<db::Media>,
        ranking: Option<SourceRankingContext<'_>>,
        prefs: DefaultStreamPrefs<'_>,
    ) -> Vec<db::Media> {
        if let Some(ranking) = ranking {
            Self::rank_media_sources(
                &self
                    .ctx
                    .db,
                &mut streams,
                ranking,
                prefs,
            )
            .await;
        }
        streams
    }

    async fn resolve_stream_group(
        &mut self,
        media: db::Media,
        ranking: Option<SourceRankingContext<'_>>,
        prefs: DefaultStreamPrefs<'_>,
    ) -> anyhow::Result<()> {
        let gid = media.id;
        let gtitle = media
            .title
            .clone();
        let scope = Some(
            self.ctx
                .addons
                .stream_scope(
                    &self
                        .ctx
                        .db,
                    self.user_id,
                )
                .await,
        );
        let candidates = db::StreamGroup::streams_for(
            &self
                .ctx
                .db,
            &gid,
            &self.item_id,
            scope.clone(),
        )
        .await?;
        if candidates.is_empty() {
            return Err(anyhow::anyhow!("no streams available for group {}", gid));
        }
        let cascade = db::StreamGroup::streams_per_group_after(
            &self
                .ctx
                .db,
            &gid,
            &self.item_id,
            scope,
        )
        .await
        .unwrap_or_default();
        // The group's own streams best first, then those of each later group,
        // ranked within their own group so the fallback still goes group by
        // group, in the admin's order.
        let mut candidates = self
            .ranked(candidates, ranking, prefs)
            .await;
        for later in cascade {
            candidates.extend(
                self.ranked(later, ranking, prefs)
                    .await,
            );
        }
        self.stream = Some(candidates[0].clone());
        self.group = Some((gid, gtitle, candidates));
        Ok(())
    }

    /// The concrete resolved stream. Panics if called before `resolve()`.
    pub fn candidate(&self) -> &db::Media {
        self.stream
            .as_ref()
            .expect("StreamService::load() must be called first")
    }

    /// UUID for `MediaSources[idx].Id`, using the probe-fallback effective stream.
    pub fn source_id_for(&self, effective: &db::Media) -> Uuid {
        self.group
            .as_ref()
            .map(|(gid, _, _)| *gid)
            .unwrap_or(effective.id)
    }

    /// Display name for `MediaSources[idx].Name`.
    pub fn source_name_for(&self, effective: &db::Media) -> String {
        self.group
            .as_ref()
            .map(|(_, t, _)| t.clone())
            .unwrap_or_else(|| {
                effective
                    .title
                    .clone()
            })
    }

    fn candidates(&self) -> &[db::Media] {
        self.group
            .as_ref()
            .map(|(_, _, c)| c.as_slice())
            .unwrap_or(&[])
    }

    /// Keeps only the streams `keep` accepts, in the list and in every group's
    /// fallback, so a probe never falls back to a stream the caller removed.
    pub(crate) fn retain_streams(&mut self, keep: impl Fn(&db::Media) -> bool) {
        self.streams
            .retain(|s| keep(s));
        for pool in self
            .group_pools
            .values_mut()
        {
            pool.retain(|s| keep(s));
        }
    }

    /// What a probe of `stream` falls back to, and whether only streams of its
    /// resolution may stand in. A group representative auto-play picked falls
    /// back as an explicit pick of its group does: the group's streams, then
    /// each later group's, whatever their resolution. Anything else uses the
    /// selection's pool.
    fn fallback_for<'a>(
        &'a self,
        stream: &db::Media,
        probe_pool: &'a [db::Media],
        restrict_resolution: bool,
        specific_requested: bool,
    ) -> (&'a [db::Media], bool) {
        match stream
            .group_id
            .filter(|_| !specific_requested)
            .and_then(|gid| {
                self.group_pools
                    .get(&gid)
            }) {
            Some(pool) => (pool.as_slice(), false),
            None => (probe_pool, restrict_resolution),
        }
    }

    /// Partition `self.streams` into candidate/probe lists and compute selection flags.
    pub(crate) fn select_streams(&self) -> StreamSelection {
        let all_streams = self
            .streams
            .clone();
        let item_id = self.item_id;
        let requested_id = self.requested_id;

        let specific_requested = self
            .group
            .is_some()
            || requested_id
                .map(|sid| {
                    sid != item_id
                        && all_streams
                            .iter()
                            .any(|s| s.id == sid)
                })
                .unwrap_or(false);

        if self
            .group
            .is_some()
        {
            return StreamSelection {
                candidates: vec![
                    self.candidate()
                        .clone(),
                ],
                probe_pool: self
                    .candidates()
                    .to_vec(),
                restrict_resolution: false,
                specific_requested: true,
            };
        }

        let probe_pool = all_streams.clone();

        let candidates = if specific_requested {
            let sid = requested_id.unwrap();
            let mut picked: Vec<db::Media> = all_streams
                .into_iter()
                .filter(|s| s.id == sid)
                .collect();
            // With `stream_groups_list_grouped` a group's representative is
            // listed again as itself below the groups: asked for the stream,
            // serve the stream, not the group entry.
            if picked
                .iter()
                .any(|s| {
                    s.group_id
                        .is_none()
                })
            {
                picked.retain(|s| {
                    s.group_id
                        .is_none()
                });
            }
            picked
        } else {
            // No specific stream requested — either no ID at all, or
            // media_source_id == item_id (Android TV auto-play sends this
            // instead of omitting the field; specific_requested is already
            // false for it, so source[0].id still gets overridden to item_id
            // by the caller). Both cases mean the same thing: let capability
            // ranking pick the best version, not just whichever happened to
            // be first in DB order — that used to be special-cased to
            // truncate to `all_streams[0]` unranked, which raced ahead of
            // playback.rs's post-probe SourceRankingContext sort by leaving
            // it nothing else to rank.
            //
            // Return all versions for the selection UI. `probe_candidates`
            // real-probes the one PlaybackInfo will list first, since that
            // is the one auto-play plays. Probe fallback tries the others in
            // that same order: the media source sort mode, or addon order
            // when sorting is off.
            all_streams
        };

        StreamSelection {
            candidates,
            probe_pool,
            restrict_resolution: true,
            specific_requested,
        }
    }

    /// Puts `candidates` in the order PlaybackInfo lists them: addon order
    /// without `ranking`, else `rank_media_sources`. Also returns the
    /// subtitle-extraction flags ranking looked up.
    async fn rank_candidates(
        &self,
        mut candidates: Vec<db::Media>,
        ranking: Option<SourceRankingContext<'_>>,
        prefs: DefaultStreamPrefs<'_>,
    ) -> (Vec<db::Media>, std::collections::HashMap<Uuid, bool>) {
        let extraction = match ranking {
            Some(ranking) => {
                Self::rank_media_sources_with_groups(
                    &self
                        .ctx
                        .db,
                    &mut candidates,
                    ranking,
                    prefs,
                    self.sort_groups,
                )
                .await
            }
            None => Default::default(),
        };
        (candidates, extraction)
    }

    /// The release auto-play would play, as [`Self::probe_candidates`] picks
    /// it: the first candidate in PlaybackInfo order, probed with the same
    /// fallback over the probe pool. `None` without candidates. For a request
    /// that serves bytes instead of listing sources, such as a download.
    pub async fn probe_first(
        &self,
        ranking: Option<SourceRankingContext<'_>>,
        prefs: DefaultStreamPrefs<'_>,
    ) -> anyhow::Result<Option<db::Media>> {
        self.probe_first_if(ranking, prefs, |_| true)
            .await
    }

    /// [`Self::probe_first`], but `None` without probing anything when
    /// `accept` turns down the release it would probe.
    pub(crate) async fn probe_first_if(
        &self,
        ranking: Option<SourceRankingContext<'_>>,
        prefs: DefaultStreamPrefs<'_>,
        accept: impl Fn(&db::Media) -> bool,
    ) -> anyhow::Result<Option<db::Media>> {
        let mut sel = self.select_streams();
        let (candidates, _) = self
            .rank_candidates(std::mem::take(&mut sel.candidates), ranking, prefs)
            .await;
        let Some(first) = candidates
            .into_iter()
            .next()
            .filter(accept)
        else {
            return Ok(None);
        };
        let probe_cfg = db::Settings::get_config_or_default(
            &self
                .ctx
                .db,
        )
        .await;
        let limits = ProbeLimits::from(&probe_cfg);
        let port = self
            .ctx
            .config
            .port;
        let url = first
            .stream_info
            .as_ref()
            .map(|si| {
                si.descriptor
                    .server_input(first.id, port)
            });
        let timeout = if first
            .stream_info
            .as_ref()
            .is_some_and(|si| si.is_p2p())
        {
            limits.timeout_p2p
        } else {
            limits.timeout
        };
        let (pool, restrict_resolution) = self.fallback_for(
            &first,
            &sel.probe_pool,
            sel.restrict_resolution,
            sel.specific_requested,
        );
        let (_, effective, _) = probe_stream(
            &first,
            url,
            false,
            timeout,
            limits.auto_next,
            limits.max_retries,
            crate::playback::probe::ProbeHedging::for_request(sel.specific_requested),
            pool,
            restrict_resolution,
            false,
            port,
            &self
                .ctx
                .db,
            &self
                .ctx
                .store,
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        Ok(Some(effective))
    }

    /// Probe all stream candidates and return stamped results.
    ///
    /// Internally calls `select_streams()`, loads probe config, then invokes `probe_stream`
    /// for each candidate. Results come back in the order PlaybackInfo lists
    /// them (see `rank_candidates`; `ranking` is `None` for addon order).
    /// Without a specific request only the first one, the source auto-play
    /// plays, gets a real probe. Source ID/name/path/remux are stamped before
    /// returning so the handler only deals with playback-decision work.
    pub async fn probe_candidates(
        &self,
        ranking: Option<SourceRankingContext<'_>>,
        prefs: DefaultStreamPrefs<'_>,
    ) -> anyhow::Result<ProbedStreams> {
        let mut sel = self.select_streams();
        let (candidates, extraction) = self
            .rank_candidates(std::mem::take(&mut sel.candidates), ranking, prefs)
            .await;
        sel.candidates = candidates;
        let preferred_probe_id = if sel.specific_requested {
            None
        } else {
            sel.candidates
                .first()
                .map(|s| s.id)
        };
        let probe_cfg = db::Settings::get_config_or_default(
            &self
                .ctx
                .db,
        )
        .await;
        let ProbeLimits {
            timeout,
            timeout_p2p,
            auto_next,
            max_retries,
        } = ProbeLimits::from(&probe_cfg);
        let port = self
            .ctx
            .config
            .port;
        // Alias-aware: search and catalog ids resolve to a persisted item.
        let mut item =
            crate::services::MediaResolveService::resolve_item(self.item_id, &self.ctx)
                .await
                .ok()
                .flatten();
        if let Some(ref mut it) = item {
            it.grandparent(
                &self
                    .ctx
                    .db,
            )
            .await
            .ok();
        }

        // Addon subtitles are fetched for every candidate that is probed or
        // already has real probe data: those are the sources that list
        // embedded tracks, so they must list the add-on ones too or a
        // download would rebuild a different menu than the one advertised.
        // The fetches start now, concurrently, so each overlaps the probe
        // loop below instead of adding to it.
        let mut subtitle_fetches: std::collections::HashMap<
            Uuid,
            tokio::task::JoinHandle<Vec<crate::addons::SubtitleInfo>>,
        > = sel
            .candidates
            .iter()
            .filter(|stream| {
                let probed =
                    !preferred_probe_id.is_some_and(|preferred| stream.id != preferred);
                let real_probe_data = stream
                    .probe_data
                    .as_ref()
                    .is_some_and(|pd| {
                        pd.video_stream()
                            .is_some()
                            && !pd.is_filename_guess()
                    });
                probed || real_probe_data
            })
            .filter_map(|stream| {
                let mut media = item
                    .clone()
                    .filter(|it| !it.is_live())?;
                let ctx = self
                    .ctx
                    .clone();
                let user_id = self.user_id;
                let stream = stream.clone();
                Some((
                    stream.id,
                    tokio::spawn(async move {
                        Self::subtitles_for_stream(
                            &ctx, &mut media, &stream, false, user_id,
                        )
                        .await
                    }),
                ))
            })
            .collect();

        let mut results = Vec::with_capacity(
            sel.candidates
                .len(),
        );
        for stream in sel
            .candidates
            .into_iter()
        {
            let url_opt = stream
                .stream_info
                .as_ref()
                .map(|si| {
                    si.descriptor
                        .server_input(stream.id, port)
                });
            // Ranking already ran on what was known before probing, so a probe
            // of any other candidate could not change the order — only the
            // one auto-play plays is probed. A stale H.264 result elsewhere
            // gets its refresh when a client requests that stream directly.
            let skip_probe =
                preferred_probe_id.is_some_and(|preferred| stream.id != preferred);
            let timeout_secs = if stream
                .stream_info
                .as_ref()
                .map_or(false, |si| si.is_p2p())
            {
                timeout_p2p
            } else {
                timeout
            };
            let (pool, restrict_resolution) = self.fallback_for(
                &stream,
                &sel.probe_pool,
                sel.restrict_resolution,
                sel.specific_requested,
            );
            let allow_downloading_clip = sel.specific_requested;
            let probed = probe_stream(
                &stream,
                url_opt,
                skip_probe,
                timeout_secs,
                auto_next,
                max_retries,
                crate::playback::probe::ProbeHedging::for_request(
                    sel.specific_requested,
                ),
                pool,
                restrict_resolution,
                allow_downloading_clip,
                port,
                &self
                    .ctx
                    .db,
                &self
                    .ctx
                    .store,
            )
            .await;
            let mut external_subtitles = match subtitle_fetches.remove(&stream.id) {
                Some(fetch) => fetch
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let (mut source, effective_stream, outcome) = match probed {
                Ok(probed) => probed,
                // A live master playlist ffmpeg refuses by mistake: the client
                // plays it itself. Goes with `is_rejected_master_playlist`,
                // to be removed once ffmpeg reads these playlists again.
                Err(error)
                    if is_rejected_master_playlist(&error)
                        && item
                            .as_ref()
                            .is_some_and(|it| it.is_live())
                        && stream
                            .stream_info
                            .as_ref()
                            .and_then(|si| si.passthrough_hls_url())
                            .is_some() =>
                {
                    warn!(
                        id = %stream.id,
                        error = ?error,
                        "probe failed, passing the live HLS playlist through to the client"
                    );
                    (
                        hls_passthrough_source(&stream),
                        stream.clone(),
                        ProbeOutcome::Cached,
                    )
                }
                Err(error) => return Err(anyhow::anyhow!("{error:?}")),
            };
            // The probe failed over to another release, whose subtitles are
            // for a different file than the ones just fetched.
            if effective_stream.id != stream.id
                && subtitle_query_for(&effective_stream) != subtitle_query_for(&stream)
            {
                if let Some(mut media) = item
                    .clone()
                    .filter(|it| !it.is_live())
                {
                    external_subtitles = Self::subtitles_for_stream(
                        &self.ctx,
                        &mut media,
                        &effective_stream,
                        false,
                        self.user_id,
                    )
                    .await;
                }
            }

            // Use the StreamGroup UUID when this candidate is a group representative
            // (group_id is set by filter_sources). This ensures the client sends back
            // the stable group UUID, not a stream UUID that can change after a refresh.
            let (cid, name) = if let Some(gid) = stream.group_id {
                (
                    gid,
                    stream
                        .title
                        .clone(),
                )
            } else {
                (
                    self.source_id_for(&effective_stream),
                    self.source_name_for(&effective_stream),
                )
            };
            source.id = cid;
            source.e_tag = cid;
            source.name = Some(name);
            source.has_segments = true;
            // Include the release filename's stem when available (same
            // convention as MediaSourceInfo::from(db::Media) in
            // conversions.rs) so clients that surface `Path` as a display
            // field show the real release name instead of a bare UUID.
            // This path previously always dropped it, even when the addon
            // supplied behaviorHints.filename and it was sitting right
            // there in effective_stream.stream_info.
            let stem = effective_stream
                .stream_info
                .as_ref()
                .and_then(|si| {
                    si.filename
                        .as_deref()
                })
                .and_then(|f| {
                    std::path::Path::new(f)
                        .file_stem()
                        .and_then(|s| s.to_str())
                });
            source.path = Some(match stem {
                Some(s) => format!("/remux/{}/{}", effective_stream.id, s),
                None => format!("/remux/{}", effective_stream.id),
            });
            source.is_remote = false;
            if source
                .size
                .is_none()
            {
                source.size = effective_stream
                    .stream_info
                    .as_ref()
                    .and_then(|si| si.size);
            }
            // Re-apply binge-group headers — ffmpeg probing produces a fresh
            // MediaSourceInfo and would otherwise drop provider hints. Must
            // preserve whatever probe_source tag probe_stream() already set
            // (Ffprobe from a real probe, or carried over from cached data) —
            // a blanket ..Default::default() here would silently erase it.
            let probe_source = source
                .remux
                .as_ref()
                .and_then(|r| r.source);
            source.remux = Some(api::MediaSourceRemuxInfo {
                provider_info: effective_stream
                    .stream_info
                    .as_ref()
                    .and_then(|si| si.to_public_json()),
                source: probe_source,
            });

            let remuxdb_enabled = probe_cfg
                .remuxdb_enabled
                .unwrap_or(true);
            let is_remuxdb_kind = item
                .as_ref()
                .map_or(false, |it| {
                    matches!(it.kind, db::MediaKind::Movie | db::MediaKind::Episode)
                });
            let item_runtime = item
                .as_ref()
                .and_then(|it| it.runtime);
            if matches!(outcome, ProbeOutcome::Cached | ProbeOutcome::Placeholder) {
                debug!(id = %effective_stream.id, "remuxdb: skipping (cached probe, filename guess, or placeholder)");
            } else if !remuxdb_enabled {
                debug!(id = %effective_stream.id, "remuxdb: skipping (disabled)");
            } else if !is_remuxdb_kind {
                debug!(id = %effective_stream.id, kind = ?item.as_ref().map(|it| &it.kind), "remuxdb: skipping (not movie/episode)");
            } else if source.is_filename_guess() {
                debug!(id = %effective_stream.id, "remuxdb: skipping (filename guess, not a real probe)");
            } else if effective_stream
                .stream_info
                .as_ref()
                .is_some_and(|si| si.is_other_file(source.size))
            {
                debug!(id = %effective_stream.id, "remuxdb: skipping (probed file is not the listed release)");
            } else if implausible_runtime(item_runtime, source.run_time_ticks) {
                debug!(id = %effective_stream.id, runtime_secs = ?item_runtime, probed_ticks = ?source.run_time_ticks, "remuxdb: skipping (probed duration implausible for the item)");
            } else if let Some(url) = self
                .ctx
                .config
                .remuxdb_url
                .clone()
            {
                match media_info_from_probe(&source, &effective_stream, item.as_ref()) {
                    Ok(mi) => {
                        debug!(id = %effective_stream.id, url = %crate::playback::probe::redact_url(&url), "remuxdb: submitting mediainfo");
                        let token = probe_cfg
                            .remuxdb_token
                            .clone();
                        tokio::spawn(mi.submit(url, token));
                    }
                    Err(reason) => {
                        warn!(id = %effective_stream.id, reason, "remuxdb: skipping submission");
                    }
                }
            }

            let allow_subtitle_extraction = match extraction.get(&effective_stream.id) {
                Some(allow) => *allow,
                None => {
                    effective_stream
                        .allows_subtitle_extraction(
                            &self
                                .ctx
                                .db,
                        )
                        .await
                }
            };
            results.push(ProbeResult {
                source,
                stream,
                effective_stream,
                allow_subtitle_extraction,
                external_subtitles,
            });
        }

        Ok(ProbedStreams {
            results,
            specific_requested: sel.specific_requested,
        })
    }

    /// Remember which stream a PlaybackInfo answer told the client to play,
    /// after probe fallback and ordering. Clients may request the item ID
    /// (auto-play: PlaybackInfo rewrites `MediaSources[0].Id` to it), a
    /// stream-group ID, or the originally selected stream ID even after
    /// PlaybackInfo returned a fallback. Keying by the play session and that
    /// requested ID makes every playback endpoint serve the stream whose media
    /// info was returned to the client.
    ///
    /// `stream_id` is the candidate as listed; `effective_stream_id` is the
    /// stream probed for it (they differ after a probe fallback).
    pub fn save_selected_stream(
        &self,
        play_session_id: &str,
        device_id: &str,
        specific_requested: bool,
        stream_id: Uuid,
        effective_stream_id: Uuid,
        answered_source_id: Option<Uuid>,
    ) {
        let source_id = match &self.group {
            Some((gid, _, _)) => *gid,
            None if specific_requested => self
                .requested_id
                .unwrap_or(self.item_id),
            None => self.item_id,
        };
        self.ctx
            .store
            .save(
                crate::store_keys::session_selected_stream(play_session_id, source_id),
                effective_stream_id,
                std::time::Duration::from_secs(24 * 3600),
            );
        // A client continuing playback (audio switch) asks again by item id,
        // so the release must be findable under it as well as under the
        // release id the answer carried.
        if self
            .group
            .is_none()
            && source_id != self.item_id
        {
            self.ctx
                .store
                .save(
                    crate::store_keys::session_selected_stream(
                        play_session_id,
                        self.item_id,
                    ),
                    effective_stream_id,
                    std::time::Duration::from_secs(24 * 3600),
                );
        }
        // The answered source's TranscodingUrl and DirectStreamUrl carry its
        // own id (a stream group's, when the item was asked for), and the HLS
        // and stream endpoints look the selection up by it. Without this they
        // fall back to the group's top stream, which may be the one whose
        // probe failed.
        if let Some(answered) = answered_source_id
            && answered != source_id
            && answered != self.item_id
        {
            self.ctx
                .store
                .save(
                    crate::store_keys::session_selected_stream(
                        play_session_id,
                        answered,
                    ),
                    effective_stream_id,
                    std::time::Duration::from_secs(24 * 3600),
                );
        }
        // A version the user picked is the device's pick for the item, like a
        // group's (`save_preference`): a download or stream URL that names
        // only the item (jellyfin-web's Download and Copy Stream URL) gets it
        // instead of the top-ranked release.
        if self
            .group
            .is_none()
            && specific_requested
        {
            self.ctx
                .store
                .save(
                    crate::store_keys::device_stream(self.item_id, device_id),
                    effective_stream_id,
                    std::time::Duration::from_secs(24 * 3600),
                );
        }
        // Infuse's direct stream URL has MediaSourceId but no PlaySessionId or
        // DeviceId query parameter, and subtitle downloads carry no
        // PlaySessionId either. Keep a mapping for those requests too, keyed
        // by the device its access token belongs to, for as long as a
        // playback can run; the next PlaybackInfo replaces it. Deduped: for a
        // specific-stream request, source_id and the listed candidate's own id
        // are frequently identical.
        let device_source_ids: std::collections::HashSet<Uuid> = [source_id, stream_id]
            .into_iter()
            .collect();
        for device_source_id in device_source_ids {
            Self::save_device_selection(
                &self.ctx,
                device_id,
                self.item_id,
                device_source_id,
                effective_stream_id,
            );
        }
    }

    /// The device-keyed mapping for `source_id`; see `save_selected_stream`.
    /// Also used for the source ids PlaybackInfo puts in subtitle URLs, which
    /// may differ from the ones above and must not keep an older selection.
    pub fn save_device_selection(
        ctx: &AppContext,
        device_id: &str,
        item_id: Uuid,
        source_id: Uuid,
        effective_stream_id: Uuid,
    ) {
        ctx.store
            .save(
                crate::store_keys::device_selected_stream(
                    device_id, item_id, source_id,
                ),
                effective_stream_id,
                std::time::Duration::from_secs(24 * 3600),
            );
    }

    /// The stream PlaybackInfo selected when it answered `play_session_id`
    /// with `source_id` (item, group, or stream ID), if any.
    pub fn selected_stream_for(
        ctx: &AppContext,
        play_session_id: &str,
        source_id: Uuid,
    ) -> Option<Uuid> {
        ctx.store
            .get::<Uuid>(crate::store_keys::session_selected_stream(
                play_session_id,
                source_id,
            ))
            .map(|id| *id)
    }

    /// Fallback for clients that omit PlaySessionId from the stream URL.
    /// Scoped by device, not user: two devices of one user can call
    /// PlaybackInfo for the same item with different capabilities, and each
    /// must get its own selection. A device belongs to one user, so this
    /// also never answers another user's request.
    pub fn device_selected_stream_for(
        ctx: &AppContext,
        device_id: &str,
        item_id: Uuid,
        source_id: Uuid,
    ) -> Option<Uuid> {
        ctx.store
            .get::<Uuid>(crate::store_keys::device_selected_stream(
                device_id, item_id, source_id,
            ))
            .map(|id| *id)
    }

    /// The stream a playback request for `item_id` / `media_source_id` must
    /// serve, as selected by the PlaybackInfo that answered it: looked up by
    /// play session when the request carries one, otherwise by the requesting
    /// device's recent request. A request with a PlaySessionId PlaybackInfo
    /// never answered for this source resolves on its own terms — a recent
    /// selection from an earlier session must not override it.
    pub fn selected_stream_id(
        ctx: &AppContext,
        device_id: Option<&str>,
        item_id: Uuid,
        media_source_id: Option<Uuid>,
        play_session_id: Option<&str>,
    ) -> Option<Uuid> {
        let source_id = media_source_id.unwrap_or(item_id);
        match play_session_id {
            Some(psid) => Self::selected_stream_for(ctx, psid, source_id),
            None => device_id.and_then(|device_id| {
                Self::device_selected_stream_for(ctx, device_id, item_id, source_id)
            }),
        }
    }

    /// Remember the audio/subtitle language the user just switched to, so the
    /// next play (of any release or title) starts with it. Only an explicit
    /// change counts: a report that merely repeats the track the session
    /// started on, or names one for the first time, may be the server's own
    /// default echoed back and must not turn into the user's choice.
    pub async fn remember_track_choice(
        ctx: &AppContext,
        user: &db::User,
        before: &crate::playback_session::PlaybackSession,
        report: &api::PlaybackInfo,
    ) {
        let cfg = user
            .configuration
            .as_ref()
            .map(|c| {
                c.0.clone()
            })
            .unwrap_or_default();
        let changed =
            |before: Option<i32>, reported: Option<i32>| match (before, reported) {
                (Some(before), Some(reported)) if before != reported => Some(reported),
                _ => None,
            };
        let audio = changed(before.audio_stream_index, report.audio_stream_index)
            .filter(|_| cfg.remember_audio_selections)
            .filter(|index| *index >= 0);
        let subtitle =
            changed(before.subtitle_stream_index, report.subtitle_stream_index)
                .filter(|_| cfg.remember_subtitle_selections);
        if audio.is_none() && subtitle.is_none() {
            return;
        }
        let item_id = if report
            .item_id
            .is_nil()
        {
            before.item_id
        } else {
            report.item_id
        };
        let psid = &before.play_session_id;
        let audio_lang = match audio {
            Some(index) => {
                Self::track_language(
                    ctx,
                    psid,
                    item_id,
                    before
                        .media_source_id
                        .as_deref(),
                    index,
                    api::MediaStreamType::Audio,
                )
                .await
            }
            None => None,
        };
        let subtitle_choice = match subtitle {
            Some(index) if index < 0 => {
                Some(remux_sdks::remux::RememberedSubtitle::Off)
            }
            Some(index) => Self::track_language(
                ctx,
                psid,
                item_id,
                before
                    .media_source_id
                    .as_deref(),
                index,
                api::MediaStreamType::Subtitle,
            )
            .await
            .map(remux_sdks::remux::RememberedSubtitle::Language),
            None => None,
        };
        let Ok(Some(media)) = db::Media::get_by_id(&ctx.db, &item_id).await else {
            return;
        };
        if let Err(err) = db::UserMediaState::remember_languages(
            &ctx.db,
            user,
            &media,
            audio_lang.as_deref(),
            subtitle_choice.as_ref(),
        )
        .await
        {
            tracing::warn!(%err, "failed to remember the chosen track language");
        }
    }

    /// Remember the tracks PlaybackInfo advertised for `play_session_id`, with
    /// the language of each. Addon and sidecar subtitles are added after the
    /// probe, so their indexes exist nowhere else.
    pub fn save_advertised_tracks(
        ctx: &AppContext,
        play_session_id: &str,
        streams: &[api::MediaStream],
    ) {
        let tracks: Vec<AdvertisedTrack> = streams
            .iter()
            .filter_map(|s| {
                Some(AdvertisedTrack {
                    index: s.index,
                    kind: s
                        .type_
                        .clone(),
                    language: s
                        .language
                        .clone(),
                })
            })
            .collect();
        ctx.store
            .save(
                crate::store_keys::play_session_tracks(play_session_id),
                tracks,
                std::time::Duration::from_secs(24 * 3600),
            );
    }

    /// Two-letter language of track `index` in what `play_session_id` was
    /// told, if it has one.
    async fn track_language(
        ctx: &AppContext,
        play_session_id: &str,
        item_id: Uuid,
        media_source_id: Option<&str>,
        index: i32,
        kind: api::MediaStreamType,
    ) -> Option<String> {
        let index = i64::from(index);
        if let Some(tracks) = ctx
            .store
            .get::<Vec<AdvertisedTrack>>(crate::store_keys::play_session_tracks(
                play_session_id,
            ))
        {
            return tracks
                .iter()
                .find(|t| t.index == index && t.kind == kind)?
                .language
                .as_deref()
                .and_then(remux_sdks::remux::lang_to_two_letter);
        }
        // No PlaybackInfo answered this session (a client that skipped it):
        // the probed release is the best there is.
        let release =
            Self::played_release(ctx, play_session_id, item_id, media_source_id)?;
        let release = db::Media::get_by_id(&ctx.db, &release)
            .await
            .ok()??;
        let language = release
            .probe_data?
            .media_streams
            .into_iter()
            .find(|s| s.type_ == kind && s.index == index)?
            .language?;
        remux_sdks::remux::lang_to_two_letter(&language)
    }

    /// The release (stream) `play_session_id` plays for `item_id`: the one its
    /// PlaybackInfo answer selected, else the source the client named. The
    /// reported `MediaSourceId` alone is not enough, as auto-play answers
    /// stamp the first source with the item id.
    pub fn played_release(
        ctx: &AppContext,
        play_session_id: &str,
        item_id: Uuid,
        media_source_id: Option<&str>,
    ) -> Option<Uuid> {
        Self::selected_stream_for(ctx, play_session_id, item_id).or_else(|| {
            let source = media_source_id.and_then(|id| Uuid::parse_str(id).ok())?;
            Self::selected_stream_for(ctx, play_session_id, source).or(Some(source))
        })
    }

    /// The release `device_id` is playing for `item_id` right now, when a
    /// PlaybackInfo for that item should stay on it.
    ///
    /// Auto-play answers stamp the first source's id with the item id, so a
    /// client that changes audio track or restarts mid-playback asks again with
    /// `MediaSourceId == item_id`. Ranking the releases anew would pick another
    /// release whenever the requested track index favours it, and the index
    /// (valid for the old release only) would then land on the wrong language.
    /// A request that names a specific source is never overridden, and neither
    /// is one for an item the device is not playing, or whose session went
    /// quiet (a client that died without reporting a stop): a fresh play ranks
    /// anew.
    pub fn running_release(
        ctx: &AppContext,
        device_id: &str,
        item_id: Uuid,
        requested: Option<Uuid>,
    ) -> Option<Uuid> {
        if requested.is_some_and(|id| id != item_id) {
            return None;
        }
        let running = ctx
            .sessions
            .get_by_device(device_id)
            .filter(|session| session.item_id == item_id)
            .filter(|session| {
                chrono::Utc::now() - session.last_activity < RUNNING_RELEASE_WINDOW
            })?;
        Self::selected_stream_for(ctx, &running.play_session_id, item_id)
    }

    /// Persist the resolved stream UUID in the device-preference store (24 h TTL).
    /// Also records the group→item association so /Items/{group_uuid} can redirect
    /// to the correct content item without a DB scan.
    /// No-op when this was not a group request.
    pub fn save_preference(&self, device_key: &str) {
        let Some((gid, _, _)) = &self.group else {
            return;
        };
        self.ctx
            .store
            .save(
                crate::store_keys::device_stream(self.item_id, device_key),
                self.candidate()
                    .id,
                std::time::Duration::from_secs(24 * 3600),
            );
        if let Some(uid) = self.user_id {
            Self::save_group_item(
                &self
                    .ctx
                    .store,
                UserId(uid),
                StreamGroupId(*gid),
                ItemId(self.item_id),
            );
        }
    }

    /// Record that `group_id` (a stream group UUID) belongs to `item_id` for the given user.
    ///
    /// Keyed per-user to avoid collisions when the same global group appears across multiple
    /// media items. Used by `/Items/{group_uuid}` to redirect back to the owning content item.
    /// TTL is 7 days — long enough to survive normal browsing sessions.
    pub fn save_group_item(
        store: &remux_utils::Store,
        user_id: UserId,
        group_id: StreamGroupId,
        item_id: ItemId,
    ) {
        store.save(
            crate::store_keys::group_item(user_id, group_id),
            item_id,
            std::time::Duration::from_secs(7 * 24 * 3600),
        );
    }

    /// Look up the content item that owns `group_id` for `user_id`.
    ///
    /// Returns `None` when the user has not yet browsed an item that carries this stream group,
    /// or the mapping has expired. Callers should surface a 404 in that case.
    pub fn get_group_item(
        store: &remux_utils::Store,
        user_id: UserId,
        group_id: StreamGroupId,
    ) -> Option<ItemId> {
        store
            .get::<ItemId>(crate::store_keys::group_item(user_id, group_id))
            .map(|id| *id)
    }
}

/// Result of `StreamService::select_streams` — partitioned candidate/probe lists and flags.
pub(crate) struct StreamSelection {
    /// Streams to present to the client and probe.
    pub candidates: Vec<db::Media>,
    /// Full pool used for probe-fallback across sibling streams.
    pub probe_pool: Vec<db::Media>,
    /// When false (group requests), cross-resolution fallback is intentional.
    pub restrict_resolution: bool,
    /// True when the client named a specific stream — keep its UUID, don't override to item_id.
    pub specific_requested: bool,
}

/// Probed durations outside 2/3..2x the item's runtime are of another title:
/// RemuxDB has such entries (a 92 min file for 169 min Interstellar), while
/// extended cuts stay within ~1.4x.
const MIN_RUNTIME_RATIO: f64 = 2.0 / 3.0;
const MAX_RUNTIME_RATIO: f64 = 2.0;

pub(crate) fn implausible_runtime(
    runtime_secs: Option<i64>,
    probed_ticks: Option<i64>,
) -> bool {
    let (Some(runtime), Some(probed)) = (
        runtime_secs
            .filter(|&s| s > 0)
            .and_then(|s| s.to_ticks(TickUnit::Seconds)),
        probed_ticks.filter(|&t| t > 0),
    ) else {
        return false;
    };
    let ratio = probed as f64 / runtime as f64;
    !(MIN_RUNTIME_RATIO..=MAX_RUNTIME_RATIO).contains(&ratio)
}

fn media_info_from_probe(
    probe: &api::MediaSourceInfo,
    stream: &db::Media,
    item: Option<&db::Media>,
) -> Result<remuxdb::MediaInfoPayload, &'static str> {
    let (info_hash, file_idx, nzb, filename) = match stream
        .stream_info
        .as_ref()
    {
        Some(si) => {
            let (hash, idx) = match si.torrent_identity() {
                Some((hash, idx)) => (Some(hash.to_owned()), idx),
                None => (None, None),
            };
            let nzb = si
                .usenet_guid
                .as_ref()
                .zip(
                    si.usenet_indexer
                        .as_ref(),
                )
                .map(|(guid, indexer)| remuxdb::NzbSubmission {
                    indexer: indexer.clone(),
                    indexer_guid: guid.clone(),
                    title: si
                        .filename
                        .clone(),
                });
            (
                hash,
                idx,
                nzb,
                si.filename
                    .clone()
                    .unwrap_or_else(|| {
                        stream
                            .title
                            .clone()
                    }),
            )
        }
        None => (
            None,
            None,
            None,
            stream
                .title
                .clone(),
        ),
    };

    if info_hash.is_none() && nzb.is_none() {
        return Err(
            if stream
                .stream_info
                .is_none()
            {
                "stream has no stream_info at all"
            } else {
                "stream_info has neither a torrent hash nor a usenet nzb identity"
            },
        );
    }

    let (kind, external_ids, season, episode) = if let Some(item) = item {
        let kind = match item.kind {
            db::MediaKind::Episode => "episode",
            _ => "movie",
        }
        .to_string();
        let own_imdb = item
            .external_ids
            .imdb
            .as_ref()
            .map(|v| v.to_string());
        let series_imdb = item
            .grandparent
            .as_deref()
            .and_then(|gp| {
                gp.external_ids
                    .imdb
                    .as_ref()
            })
            .map(|v| v.to_string());
        // RemuxDB stores episodes under the series id: an episode's own
        // tconst would 404.
        let imdb_id = if item.kind == db::MediaKind::Episode {
            series_imdb.or(own_imdb)
        } else {
            own_imdb.or(series_imdb)
        };
        let ids = (imdb_id.is_some()
            || item
                .external_ids
                .tmdb
                .is_some()
            || item
                .external_ids
                .tvdb
                .is_some()
            || item
                .external_ids
                .kitsu
                .is_some())
        .then(|| remuxdb::ExternalIds {
            imdb_id,
            tmdb_id: item
                .external_ids
                .tmdb,
            tvdb_id: item
                .external_ids
                .tvdb,
            kitsu_id: item
                .external_ids
                .kitsu,
        });
        // Shared across servers, so by TMDB's numbers, not where this one
        // shows the episode.
        let (season, episode) = if item.kind == db::MediaKind::Episode {
            item.tmdb_numbers()
                .map(|(s, e)| (s as i32, e as i32))
                .unzip()
        } else {
            (None, None)
        };
        (kind, ids, season, episode)
    } else {
        ("movie".to_string(), None, None, None)
    };

    let size = probe
        .size
        .or_else(|| {
            stream
                .stream_info
                .as_ref()
                .and_then(|si| si.size)
        })
        .filter(|&s| s > 0)
        .ok_or("no positive size on probe or stream_info")?;

    let tracks: Vec<remuxdb::TrackPayload> = probe
        .media_streams
        .iter()
        .filter_map(|ms| remuxdb::TrackPayload::try_from(ms).ok())
        .collect();

    Ok(remuxdb::MediaInfoPayload {
        client_id: Some(crate::common::server_id()),
        kind,
        filename,
        torrent_info_hash: info_hash,
        torrent_file_idx: file_idx,
        nzb,
        container: probe
            .container
            .as_ref()
            .map(|c| c.to_string())
            .unwrap_or_default(),
        size,
        duration: crate::common::ticks_to_seconds(
            probe
                .run_time_ticks
                .unwrap_or(0),
        ),
        bitrate: probe.bitrate,
        season,
        episode,
        external_ids,
        tracks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{StreamDescriptor, StreamInfo};
    use remux_sdks::remux::MediaStreamType;

    #[test]
    fn a_passthrough_source_is_an_hls_container() {
        let stream = db::Media {
            kind: db::MediaKind::Stream,
            stream_info: Some(StreamInfo {
                descriptor: StreamDescriptor::http(
                    "https://cdn.example/live/master.m3u8",
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let source = hls_passthrough_source(&stream);
        assert!(source.is_passthrough());
        // What Jellyfin Web's `isHls` checks before playing with hls.js.
        assert!(
            source
                .container
                .as_ref()
                .is_some_and(|c| c.to_string() == "hls")
        );
    }

    /// A client holding a picked version as its item id (Android TV, after
    /// `GET /Items/{version}`) must play the owning item with that version as
    /// the requested source, whether the version is a stream or a stream group.
    #[tokio::test]
    async fn a_version_held_as_the_item_plays_its_owner_with_that_source() {
        let (_server, guard, _token) =
            crate::integration_test::authenticated_server().await;
        let ctx = &guard.0;
        let user = Uuid::new_v4();
        let mut movie = db::Media {
            kind: db::MediaKind::Movie,
            title: "Movie".into(),
            external_ids: db::ExternalIds {
                imdb: Some(
                    db::NonEmptyString::try_new("tt1234567".to_string()).unwrap(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(&ctx.db)
            .await
            .unwrap();
        let mut stream = db::Media {
            kind: db::MediaKind::Stream,
            parent_id: Some(movie.id),
            ..Default::default()
        };
        stream
            .save(&ctx.db)
            .await
            .unwrap();
        let mut group = db::Media {
            kind: db::MediaKind::StreamGroup,
            ..Default::default()
        };
        group
            .save(&ctx.db)
            .await
            .unwrap();
        StreamService::save_group_item(
            &ctx.store,
            UserId(user),
            StreamGroupId(group.id),
            ItemId(movie.id),
        );

        let target = |item, requested| {
            StreamService::version_target(ctx, Some(UserId(user)), item, requested)
        };
        assert_eq!(
            target(stream.id, Some(stream.id)).await,
            (movie.id, Some(stream.id))
        );
        assert_eq!(target(stream.id, None).await, (movie.id, Some(stream.id)));
        assert_eq!(
            target(group.id, Some(group.id)).await,
            (movie.id, Some(group.id))
        );
        // A group's version id names its title, whatever the shared group id
        // was last browsed under, also when sent as the source of the title.
        let version = crate::services::VersionId::new(movie.id, group.id).id();
        StreamService::save_group_item(
            &ctx.store,
            UserId(user),
            StreamGroupId(group.id),
            ItemId(Uuid::new_v4()),
        );
        assert_eq!(
            target(version, Some(version)).await,
            (movie.id, Some(group.id))
        );
        assert_eq!(target(version, None).await, (movie.id, Some(group.id)));
        assert_eq!(
            StreamService::version_target(ctx, None, version, None).await,
            (movie.id, Some(group.id)),
            "no user is needed"
        );
        assert_eq!(
            target(movie.id, Some(version)).await,
            (movie.id, Some(group.id))
        );
        StreamService::save_group_item(
            &ctx.store,
            UserId(user),
            StreamGroupId(group.id),
            ItemId(movie.id),
        );
        // Anything else is left alone, including an item with a source named.
        assert_eq!(target(movie.id, None).await, (movie.id, None));
        assert_eq!(
            target(movie.id, Some(stream.id)).await,
            (movie.id, Some(stream.id))
        );
        // A group this user never browsed has no owner to go back to.
        assert_eq!(
            StreamService::version_target(
                ctx,
                Some(UserId(Uuid::new_v4())),
                group.id,
                None
            )
            .await,
            (group.id, None)
        );
    }

    /// Another title's id, or one of its streams or versions, is not a source
    /// of this title: it is dropped, so playback falls back to this title's own
    /// sources. jellyfin-web sends the previous title's after a browser Back.
    #[tokio::test]
    async fn another_titles_source_is_not_a_source_of_this_one() {
        let (_server, guard, _token) =
            crate::integration_test::authenticated_server().await;
        let ctx = &guard.0;
        let title = async |imdb: &str| {
            let mut movie = db::Media {
                kind: db::MediaKind::Movie,
                title: imdb.into(),
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(imdb.to_string()).ok(),
                    ..Default::default()
                },
                ..Default::default()
            };
            movie
                .save(&ctx.db)
                .await
                .unwrap();
            let mut stream = db::Media {
                kind: db::MediaKind::Stream,
                parent_id: Some(movie.id),
                ..Default::default()
            };
            stream
                .save(&ctx.db)
                .await
                .unwrap();
            (movie.id, stream.id)
        };
        let (movie, stream) = title("tt1234571").await;
        let (other, other_stream) = title("tt1234572").await;
        let mut group = db::Media {
            kind: db::MediaKind::StreamGroup,
            ..Default::default()
        };
        group
            .save(&ctx.db)
            .await
            .unwrap();
        let version = |owner| crate::services::VersionId::new(owner, group.id).id();
        let target = |item, requested| {
            StreamService::version_target(ctx, None, item, Some(requested))
        };

        for foreign in [other, other_stream, version(other), Uuid::new_v4()] {
            assert_eq!(target(movie, foreign).await, (movie, None), "{foreign}");
        }
        // A version held as the item keeps playing that version.
        assert_eq!(target(stream, other).await, (movie, Some(stream)));
        // A search id persisted as the title is that title.
        let search_id = Uuid::new_v4();
        ctx.store
            .save(
                search_id.to_string(),
                movie,
                std::time::Duration::from_secs(60),
            );
        assert_eq!(target(search_id, stream).await, (search_id, Some(stream)));
        assert_eq!(target(search_id, other_stream).await, (search_id, None));
        assert_eq!(target(movie, search_id).await, (movie, Some(search_id)));
    }

    #[test]
    fn subtitle_query_comes_from_the_streams_filename_and_size() {
        let stream = db::Media {
            stream_info: Some(StreamInfo {
                filename: Some("Show.S01E02.1080p.mkv".into()),
                size: Some(42),
                video_hash: Some("8e245d9679d31e12".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            subtitle_query_for(&stream),
            crate::addons::SubtitleQuery {
                filename: Some("Show.S01E02.1080p.mkv".into()),
                video_size: Some(42),
                video_hash: Some("8e245d9679d31e12".into()),
            }
        );
        let empty_hash = db::Media {
            stream_info: Some(StreamInfo {
                video_hash: Some(String::new()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            subtitle_query_for(&empty_hash),
            crate::addons::SubtitleQuery::default()
        );
        assert_eq!(
            subtitle_query_for(&db::Media::default()),
            crate::addons::SubtitleQuery::default()
        );
    }

    #[tokio::test]
    async fn subtitles_for_stream_computes_persists_and_reuses_local_video_hash() {
        use std::sync::{Arc, Mutex};

        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen_paths.clone();
        let app = axum::Router::new()
            .route(
                "/manifest.json",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "id": "test.subs",
                        "version": "1.0.0",
                        "name": "Test Subs",
                        "resources": ["subtitles"],
                        "types": ["movie"]
                    }))
                }),
            )
            .fallback(move |uri: axum::http::Uri| {
                let seen = seen_clone.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push(
                            uri.path()
                                .to_string(),
                        );
                    axum::Json(serde_json::json!({
                        "subtitles": [{
                            "id": "sub1",
                            "url": "http://127.0.0.1/sub1.srt",
                            "lang": "eng"
                        }]
                    }))
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let _server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let now = chrono::Utc::now().naive_utc();
        let addon = crate::addons::Addon {
            id: Uuid::new_v4(),
            name: "Test Subs".into(),
            preset: crate::addons::AddonPresetRef {
                kind: "stremio".into(),
                config: serde_json::json!({
                    "manifest_url": format!("http://{addr}/manifest.json")
                })
                .into(),
            },
            resources: vec![crate::addons::ResourceType::Subtitles],
            types: Some(vec![db::MediaKind::Movie]),
            enabled: true,
            priority: 0,
            created_at: now,
            updated_at: now,
            system: false,
            is_default: true,
            http_redirect_stream: false,
            subtitle_extraction: false,
            probe_on_scan: false,
            service_filter: vec![],
        };
        addon
            .insert(&ctx.db)
            .await
            .unwrap();
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir
            .path()
            .join("movie.mkv");
        let mut data = vec![0u8; 131_072];
        data[0..8].copy_from_slice(&1u64.to_le_bytes());
        data[131_064..131_072].copy_from_slice(&2u64.to_le_bytes());
        std::fs::write(&file_path, &data).unwrap();

        let mut movie = db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Movie,
            title: "Hash Movie".into(),
            external_ids: crate::db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0133093".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(&ctx.db)
            .await
            .unwrap();

        // Already-probed local file with no video_hash yet.
        let mut source = crate::integration_test::insert_test_source(ctx).await;
        source.parent_id = Some(movie.id);
        source.stream_info = Some(StreamInfo {
            descriptor: crate::stream::StreamDescriptor::Local(file_path.clone()),
            size: Some(131_072),
            ..Default::default()
        });
        source
            .save(&ctx.db)
            .await
            .unwrap();

        let user1 = Uuid::new_v4();
        let subs1 = StreamService::subtitles_for_stream(
            ctx,
            &mut movie,
            &source,
            false,
            Some(user1),
        )
        .await;
        assert_eq!(subs1.len(), 1);
        let paths1 = seen_paths
            .lock()
            .unwrap()
            .clone();
        assert!(
            paths1
                .iter()
                .any(|p| p.contains("videoHash=0000000000020003")),
            "expected videoHash in request path, got {paths1:?}"
        );

        let persisted = db::Media::get_by_id(&ctx.db, &source.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            persisted
                .stream_info
                .as_ref()
                .and_then(|s| s
                    .video_hash
                    .as_deref()),
            Some("0000000000020003")
        );

        // Remove the file from disk and fetch for another user: must reuse the
        // persisted video_hash from DB without re-reading disk.
        std::fs::remove_file(&file_path).unwrap();
        let user2 = Uuid::new_v4();
        let subs2 = StreamService::subtitles_for_stream(
            ctx,
            &mut movie,
            &persisted,
            false,
            Some(user2),
        )
        .await;
        assert_eq!(subs2.len(), 1);
        let paths2 = seen_paths
            .lock()
            .unwrap()
            .clone();
        assert_eq!(
            paths2
                .iter()
                .filter(|p| p.contains("videoHash=0000000000020003"))
                .count(),
            1
        );
    }

    /// Ranking judges each source by its resolved default streams: a source
    /// whose default subtitle would have to be burned in ranks below a
    /// sibling that can direct play, even though the unresolved info names
    /// no default subtitle at all.
    #[tokio::test]
    async fn rank_media_sources_counts_burn_in_of_resolved_default_subtitle() {
        use crate::integration_test::{authenticated_server, insert_test_source};

        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let mut with_pgs = insert_test_source(ctx).await;
        with_pgs
            .probe_data
            .as_mut()
            .unwrap()
            .media_streams
            .push(api::MediaStream {
                codec: Some("pgssub".to_string()),
                type_: MediaStreamType::Subtitle,
                index: 2,
                language: Some("eng".to_string()),
                ..Default::default()
            });
        let plain = insert_test_source(ctx).await;
        let user_cfg = api::UserConfiguration {
            subtitle_language_preference: Some("eng".to_string()),
            subtitle_mode: remux_sdks::remux::SubtitleMode::Always,
            ..Default::default()
        };
        let prefs = DefaultStreamPrefs {
            user_cfg: &user_cfg,
            server_metadata_language: None,
            original_language: None,
            requested_audio: None,
            requested_subtitle: None,
            remembered_audio: None,
            remembered_subtitle: None,
            remembered_languages: &Default::default(),
            continuation: Default::default(),
        };
        let ranking = SourceRankingContext {
            permissions: Default::default(),
            mode: remux_sdks::remux::SortMediaSourcesMode::Compatibility,
            device_profile: None,
            is_4k_capable: true,
            subtitle_mode: remux_sdks::remux::EmbeddedSubtitleHandling::Burn,
            explicit_subtitle_index: None,
            max_bitrate: None,
        };
        let mut sources = vec![with_pgs.clone(), plain.clone()];
        let extraction =
            StreamService::rank_media_sources(&ctx.db, &mut sources, ranking, prefs)
                .await;
        assert_eq!(
            sources
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![plain.id, with_pgs.id],
            "the source needing a subtitle burn-in must not be auto-played first"
        );
        assert_eq!(
            extraction.len(),
            2,
            "extraction flags are returned for reuse"
        );
    }

    /// Stream-group representatives keep the admin-set order unless group
    /// sorting is on, which ranks them like any other source.
    #[tokio::test]
    async fn group_representatives_are_ranked_only_when_group_sorting_is_on() {
        use crate::integration_test::{authenticated_server, insert_test_source};

        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let mut with_pgs = insert_test_source(ctx).await;
        with_pgs
            .probe_data
            .as_mut()
            .unwrap()
            .media_streams
            .push(api::MediaStream {
                codec: Some("pgssub".to_string()),
                type_: MediaStreamType::Subtitle,
                index: 2,
                language: Some("eng".to_string()),
                ..Default::default()
            });
        let plain = insert_test_source(ctx).await;
        with_pgs.group_id = Some(Uuid::new_v4());
        let mut plain = plain;
        plain.group_id = Some(Uuid::new_v4());

        let user_cfg = api::UserConfiguration {
            subtitle_language_preference: Some("eng".to_string()),
            subtitle_mode: remux_sdks::remux::SubtitleMode::Always,
            ..Default::default()
        };
        let prefs = DefaultStreamPrefs {
            user_cfg: &user_cfg,
            server_metadata_language: None,
            original_language: None,
            requested_audio: None,
            requested_subtitle: None,
            remembered_audio: None,
            remembered_subtitle: None,
            remembered_languages: &Default::default(),
            continuation: Default::default(),
        };
        let ranking = SourceRankingContext {
            permissions: Default::default(),
            mode: remux_sdks::remux::SortMediaSourcesMode::Compatibility,
            device_profile: None,
            is_4k_capable: true,
            subtitle_mode: remux_sdks::remux::EmbeddedSubtitleHandling::Burn,
            explicit_subtitle_index: None,
            max_bitrate: None,
        };
        let ids = |sources: &[db::Media]| {
            sources
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>()
        };

        let mut off = vec![with_pgs.clone(), plain.clone()];
        StreamService::rank_media_sources_with_groups(
            &ctx.db, &mut off, ranking, prefs, false,
        )
        .await;
        assert_eq!(ids(&off), vec![with_pgs.id, plain.id], "admin order kept");

        let mut on = vec![with_pgs.clone(), plain.clone()];
        StreamService::rank_media_sources_with_groups(
            &ctx.db, &mut on, ranking, prefs, true,
        )
        .await;
        assert_eq!(ids(&on), vec![plain.id, with_pgs.id], "ranked like sources");
    }

    /// With group sorting on and the grouped streams listed too, the group
    /// entries are ranked among themselves and stay above the streams, which
    /// are ranked among themselves.
    #[tokio::test]
    async fn group_sorting_keeps_the_groups_above_the_listed_streams() {
        use crate::integration_test::{authenticated_server, insert_test_source};

        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let mut with_pgs = insert_test_source(ctx).await;
        with_pgs
            .probe_data
            .as_mut()
            .unwrap()
            .media_streams
            .push(api::MediaStream {
                codec: Some("pgssub".to_string()),
                type_: MediaStreamType::Subtitle,
                index: 2,
                language: Some("eng".to_string()),
                ..Default::default()
            });
        let plain = insert_test_source(ctx).await;
        let group = |s: &db::Media| db::Media {
            group_id: Some(Uuid::new_v4()),
            ..s.clone()
        };
        let (group_pgs, group_plain) = (group(&with_pgs), group(&plain));

        let user_cfg = api::UserConfiguration {
            subtitle_language_preference: Some("eng".to_string()),
            subtitle_mode: remux_sdks::remux::SubtitleMode::Always,
            ..Default::default()
        };
        let prefs = DefaultStreamPrefs {
            user_cfg: &user_cfg,
            server_metadata_language: None,
            original_language: None,
            requested_audio: None,
            requested_subtitle: None,
            remembered_audio: None,
            remembered_subtitle: None,
            remembered_languages: &Default::default(),
            continuation: Default::default(),
        };
        let ranking = SourceRankingContext {
            permissions: Default::default(),
            mode: remux_sdks::remux::SortMediaSourcesMode::Compatibility,
            device_profile: None,
            is_4k_capable: true,
            subtitle_mode: remux_sdks::remux::EmbeddedSubtitleHandling::Burn,
            explicit_subtitle_index: None,
            max_bitrate: None,
        };

        // The burn-in source ranks below the plain one, in both parts.
        let mut sources = vec![
            with_pgs.clone(),
            group_pgs.clone(),
            plain.clone(),
            group_plain.clone(),
        ];
        StreamService::rank_media_sources_with_groups(
            &ctx.db,
            &mut sources,
            ranking,
            prefs,
            true,
        )
        .await;
        assert_eq!(
            sources
                .iter()
                .map(|s| (s.id, s.group_id))
                .collect::<Vec<_>>(),
            vec![
                (plain.id, group_plain.group_id),
                (with_pgs.id, group_pgs.group_id),
                (plain.id, None),
                (with_pgs.id, None),
            ]
        );
    }

    /// Candidates come out in the order PlaybackInfo lists them, and the
    /// first is the one probed and auto-played: addon order with sorting
    /// disabled or for group representatives, capability ranking otherwise.
    #[tokio::test]
    async fn rank_candidates_orders_like_playback_info() {
        use crate::integration_test::{authenticated_server, insert_test_source};

        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let unprobed = |mut media: db::Media, filename: &str| {
            media.probe_data = None;
            media
                .stream_info
                .as_mut()
                .unwrap()
                .filename = Some(filename.to_string());
            media
        };
        let low = unprobed(
            insert_test_source(ctx).await,
            "Movie.2026.480p.WEB-DL.x264-GROUP.mkv",
        );
        let high = unprobed(
            insert_test_source(ctx).await,
            "Movie.2026.1080p.BluRay.x264-GROUP.mkv",
        );
        let service = StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id: Uuid::new_v4(),
            requested_id: None,
            show_ungrouped: true,
            stream_filter: None,
            user_id: None,
        });
        let ranking = SourceRankingContext {
            permissions: Default::default(),
            mode: Default::default(),
            device_profile: None,
            is_4k_capable: true,
            subtitle_mode: Default::default(),
            explicit_subtitle_index: None,
            max_bitrate: None,
        };
        let user_cfg = api::UserConfiguration::default();
        let prefs = DefaultStreamPrefs {
            user_cfg: &user_cfg,
            server_metadata_language: None,
            original_language: None,
            requested_audio: None,
            requested_subtitle: None,
            remembered_audio: None,
            remembered_subtitle: None,
            remembered_languages: &Default::default(),
            continuation: Default::default(),
        };
        let candidates = vec![low.clone(), high.clone()];
        let order = async |candidates: Vec<db::Media>, ranking| {
            service
                .rank_candidates(candidates, ranking, prefs)
                .await
                .0
                .into_iter()
                .map(|s| s.id)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            order(candidates.clone(), None).await,
            vec![low.id, high.id],
            "sorting disabled keeps addon order"
        );
        assert_eq!(
            order(candidates.clone(), Some(ranking)).await,
            vec![high.id, low.id],
            "sorting enabled puts the ranking winner first"
        );
        let addon_order = SourceRankingContext {
            permissions: Default::default(),
            mode: remux_sdks::remux::SortMediaSourcesMode::AddonOrder,
            ..ranking
        };
        assert_eq!(
            order(candidates.clone(), Some(addon_order)).await,
            vec![low.id, high.id],
            "addon order keeps sources that play alike in addon order"
        );
        assert_eq!(
            order(vec![high.clone(), low.clone()], Some(addon_order)).await,
            vec![high.id, low.id],
            "addon order keeps sources that play alike in addon order"
        );

        let grouped: Vec<_> = candidates
            .into_iter()
            .map(|mut s| {
                s.group_id = Some(Uuid::new_v4());
                s
            })
            .collect();
        assert_eq!(
            order(grouped, Some(ranking)).await,
            vec![low.id, high.id],
            "group order is admin-authored and never re-ranked"
        );
    }

    /// A source that continues what the user got another episode from (its
    /// binge group, else its torrent) ranks first among sources that fit, are
    /// ready and cost alike, but never above a ready one, and not in Quality
    /// mode.
    #[tokio::test]
    async fn rank_media_sources_keeps_a_show_on_one_release() {
        use crate::integration_test::{authenticated_server, insert_test_source};

        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let release = |mut media: db::Media, filename: &str, hash: &str| {
            media.probe_data = None;
            let si = media
                .stream_info
                .as_mut()
                .unwrap();
            si.filename = Some(filename.to_string());
            si.torrent_info_hash = Some(hash.to_string());
            media
        };
        let other = release(
            insert_test_source(ctx).await,
            "Show.S01E02.2160p.BluRay.x265-GROUP.mkv",
            "aaaa",
        );
        let pack = release(
            insert_test_source(ctx).await,
            "Show.S01.1080p.WEB-DL.x264-GROUP.mkv",
            "BBBB",
        );
        let ranking = SourceRankingContext {
            permissions: Default::default(),
            mode: remux_sdks::remux::SortMediaSourcesMode::Best,
            device_profile: None,
            is_4k_capable: true,
            subtitle_mode: Default::default(),
            explicit_subtitle_index: None,
            max_bitrate: None,
        };
        let user_cfg = api::UserConfiguration::default();
        let order = async |mut sources: Vec<db::Media>,
                           ranking: SourceRankingContext<'_>,
                           continuation: Continuation<'_>| {
            let prefs = DefaultStreamPrefs {
                user_cfg: &user_cfg,
                server_metadata_language: None,
                original_language: None,
                requested_audio: None,
                requested_subtitle: None,
                remembered_audio: None,
                remembered_subtitle: None,
                remembered_languages: &Default::default(),
                continuation,
            };
            StreamService::rank_media_sources(&ctx.db, &mut sources, ranking, prefs)
                .await;
            sources
                .into_iter()
                .map(|s| s.id)
                .collect::<Vec<_>>()
        };
        let both = vec![other.clone(), pack.clone()];
        let hash = |info_hash| Continuation {
            binge_group: None,
            info_hash: Some(info_hash),
        };

        assert_eq!(
            order(both.clone(), ranking, Default::default()).await,
            vec![other.id, pack.id],
            "without a season pick the better release wins"
        );
        assert_eq!(
            order(both.clone(), ranking, hash("bbbb")).await,
            vec![pack.id, other.id],
            "the season's torrent wins among sources that play alike"
        );
        let addon_order = SourceRankingContext {
            permissions: Default::default(),
            mode: remux_sdks::remux::SortMediaSourcesMode::AddonOrder,
            ..ranking
        };
        assert_eq!(
            order(both.clone(), addon_order, hash("bbbb")).await,
            vec![pack.id, other.id],
            "addon order also keeps the season's torrent"
        );
        let quality = SourceRankingContext {
            permissions: Default::default(),
            mode: remux_sdks::remux::SortMediaSourcesMode::Quality,
            ..ranking
        };
        assert_eq!(
            order(both.clone(), quality, hash("bbbb")).await,
            vec![other.id, pack.id],
            "quality mode ranks the source alone"
        );

        let mut cached = other.clone();
        cached
            .stream_info
            .as_mut()
            .unwrap()
            .service_cached = Some(true);
        assert_eq!(
            order(vec![pack.clone(), cached.clone()], ranking, hash("bbbb")).await,
            vec![cached.id, pack.id],
            "a ready release still beats the season's torrent"
        );

        let grouped = |mut media: db::Media, group: &str| {
            media
                .stream_info
                .as_mut()
                .unwrap()
                .binge_group = Some(group.to_string());
            media
        };
        let other = grouped(other, "addon|1080p|GROUP");
        let pack = grouped(pack, "addon|720p|OTHER");
        let both = vec![other.clone(), pack.clone()];
        let group = |binge_group| Continuation {
            binge_group: Some(binge_group),
            info_hash: Some("bbbb"),
        };
        assert_eq!(
            order(both.clone(), ranking, group("addon|720p|OTHER")).await,
            vec![pack.id, other.id],
            "the series' binge group wins among sources that play alike"
        );
        assert_eq!(
            order(both.clone(), ranking, group("addon|2160p|NEW")).await,
            vec![other.id, pack.id],
            "a source with a binge group matches on it, not on its torrent"
        );
    }

    /// A `MediaSourceId` that is an item id (auto-play, or the PlaybackInfo
    /// rewrite of `source[0].Id`) must resolve to a stream.
    /// Before the fix the Movie arm looked
    /// for the item's own id among its streams, failed with "stream not found",
    /// and the stream endpoint served the no-streams placeholder (#212): source
    /// #1 of every affected title played blank while the rest worked.
    #[tokio::test]
    async fn lookup_treats_item_id_as_auto_play_not_stream_id() {
        use crate::integration_test::{
            authenticated_server, insert_test_source, seed_movie,
        };

        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;

        // Movie A owns one stream. `Media::save` is an upsert that doesn't
        // update `parent_id`, so attach the row directly. Stamp
        // `streams_refreshed_at` 30s back: `refresh_streams` (no addons here)
        // takes its TTL fast path, and `Media::streams()` keeps the row.
        let owner = seed_movie(ctx).await;
        let stream = insert_test_source(ctx).await;
        sqlx::query("UPDATE media SET parent_id = ? WHERE id = ?")
            .bind(owner.id)
            .bind(stream.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(chrono::Utc::now().naive_utc() - chrono::Duration::seconds(30))
            .bind(owner.id)
            .execute(&ctx.db)
            .await
            .unwrap();

        // Plain auto-play (MediaSourceId == item being played) still works.
        let resolved = StreamService::lookup(ctx, owner.id, Some(owner.id), None, None)
            .await
            .unwrap();
        assert_eq!(resolved.id, stream.id);

        // A real stream id is still honoured.
        let resolved =
            StreamService::lookup(ctx, owner.id, Some(stream.id), None, None)
                .await
                .unwrap();
        assert_eq!(resolved.id, stream.id);
    }

    const DEBRID_HASH: &str = "63259f55cd5c31826321286ae1fde40c931dee1d";
    const DESCRIPTOR_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// Minimal successful probe: only `size` is required by `media_info_from_probe`.
    fn probe_with_size(size: i64) -> api::MediaSourceInfo {
        api::MediaSourceInfo {
            size: Some(size),
            ..Default::default()
        }
    }

    fn stream_media(info: StreamInfo) -> db::Media {
        db::Media {
            title: "Example".to_string(),
            stream_info: Some(info),
            ..Default::default()
        }
    }

    #[test]
    fn media_info_from_probe_preserves_torrent_identity_for_http_debrid_stream() {
        let stream = stream_media(StreamInfo {
            descriptor: StreamDescriptor::http("https://debrid.example/playback/123"),
            torrent_info_hash: Some(DEBRID_HASH.to_string()),
            torrent_file_idx: Some(4),
            filename: Some("Example.2026.2160p.mkv".to_string()),
            ..Default::default()
        });
        let payload = media_info_from_probe(
            &probe_with_size(12_340_295_313),
            &stream,
            None,
        )
        .expect("HTTP debrid stream with preserved torrent identity must be submitted");
        assert_eq!(
            payload
                .torrent_info_hash
                .as_deref(),
            Some(DEBRID_HASH)
        );
        assert_eq!(payload.torrent_file_idx, Some(4));
        assert!(
            payload
                .nzb
                .is_none()
        );
    }

    #[test]
    fn media_info_from_probe_prefers_torrent_descriptor_identity() {
        let stream = stream_media(StreamInfo {
            descriptor: StreamDescriptor::Torrent {
                info_hash: DESCRIPTOR_HASH.to_string(),
                file_hint: None,
                file_idx: Some(7),
                trackers: vec![],
            },
            torrent_info_hash: Some(DEBRID_HASH.to_string()),
            torrent_file_idx: Some(4),
            ..Default::default()
        });
        let payload =
            media_info_from_probe(&probe_with_size(1), &stream, None).unwrap();
        assert_eq!(
            payload
                .torrent_info_hash
                .as_deref(),
            Some(DESCRIPTOR_HASH)
        );
        assert_eq!(payload.torrent_file_idx, Some(7));
    }

    #[test]
    fn media_info_from_probe_http_debrid_without_file_idx_still_submits() {
        let stream = stream_media(StreamInfo {
            descriptor: StreamDescriptor::http("https://debrid.example/playback/123"),
            torrent_info_hash: Some(DEBRID_HASH.to_string()),
            torrent_file_idx: None,
            ..Default::default()
        });
        let payload =
            media_info_from_probe(&probe_with_size(1), &stream, None).unwrap();
        assert_eq!(
            payload
                .torrent_info_hash
                .as_deref(),
            Some(DEBRID_HASH)
        );
        assert_eq!(payload.torrent_file_idx, None);
    }

    #[test]
    fn media_info_from_probe_nzb_only_stream_submits_without_torrent_identity() {
        let stream = stream_media(StreamInfo {
            descriptor: StreamDescriptor::http("https://usenet.example/file"),
            usenet_guid: Some("guid-123".to_string()),
            usenet_indexer: Some("NZBgeek".to_string()),
            filename: Some("Example.2026.1080p.mkv".to_string()),
            ..Default::default()
        });
        let payload = media_info_from_probe(&probe_with_size(1), &stream, None)
            .expect("usenet stream must still be submitted");
        let nzb = payload
            .nzb
            .expect("nzb submission populated");
        assert_eq!(nzb.indexer, "NZBgeek");
        assert_eq!(nzb.indexer_guid, "guid-123");
        assert_eq!(
            nzb.title
                .as_deref(),
            Some("Example.2026.1080p.mkv")
        );
        assert!(
            payload
                .torrent_info_hash
                .is_none()
        );
        assert!(
            payload
                .torrent_file_idx
                .is_none()
        );
    }

    #[test]
    fn media_info_from_probe_skips_http_stream_without_any_identity() {
        let stream = stream_media(StreamInfo {
            descriptor: StreamDescriptor::http("https://cdn.example/file.mkv"),
            ..Default::default()
        });
        assert!(media_info_from_probe(&probe_with_size(1), &stream, None).is_err());
    }

    #[test]
    fn implausible_runtime_bounds() {
        const SEC: i64 = 10_000_000;
        let cases = [
            // Other films stored under Interstellar and Inception.
            (Some(169 * 60), Some(5496 * SEC), true),
            (Some(148 * 60), Some(5244 * SEC), true),
            (Some(148 * 60), Some(17_790 * SEC), true),
            // An extended cut.
            (Some(150 * 60), Some(210 * 60 * SEC), false),
            (Some(150 * 60), Some(101 * 60 * SEC), false),
            (Some(150 * 60), Some(99 * 60 * SEC), true),
            (Some(150 * 60), Some(300 * 60 * SEC), false),
            (Some(150 * 60), Some(301 * 60 * SEC), true),
            (None, Some(5496 * SEC), false),
            (Some(0), Some(5496 * SEC), false),
            (Some(169 * 60), None, false),
        ];
        for (runtime, probed, implausible) in cases {
            assert_eq!(
                implausible_runtime(runtime, probed),
                implausible,
                "{runtime:?} vs {probed:?}"
            );
        }
    }

    /// A probe fallback must reach the stream request that follows PlaybackInfo.
    /// That request names the item, not a stream, so without this the resolver
    /// serves the first source — the one that just failed — and playback hangs
    /// until the upstream timeout while the second source, picked by hand, plays.
    #[tokio::test]
    async fn selected_stream_is_remembered_per_play_session() {
        use crate::integration_test::{
            authenticated_server, insert_test_source, seed_movie,
        };
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let owner = seed_movie(ctx).await;
        let dead = insert_test_source(ctx).await;
        let alive = insert_test_source(ctx).await;
        assert_ne!(dead.id, alive.id);
        let service = StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id: owner.id,
            requested_id: None,
            show_ungrouped: true,
            stream_filter: None,
            user_id: None,
        });
        // Fell over to `alive`: remembered under the play session.
        service.save_selected_stream(
            "psid-fallback",
            "device-a",
            false,
            dead.id,
            alive.id,
            None,
        );
        assert_eq!(
            StreamService::selected_stream_for(ctx, "psid-fallback", owner.id),
            Some(alive.id)
        );
        // First source probed fine: the item id still maps to it, so the
        // stream request can't drift to a different (unprobed) source.
        service.save_selected_stream(
            "psid-clean",
            "device-a",
            false,
            dead.id,
            dead.id,
            None,
        );
        assert_eq!(
            StreamService::selected_stream_for(ctx, "psid-clean", owner.id),
            Some(dead.id)
        );
        // Two devices of one user auto-playing the same item can be given
        // different versions; a session-less request from each must get its
        // own, not whichever PlaybackInfo answered last.
        service.save_selected_stream(
            "psid-tv",
            "device-tv",
            false,
            dead.id,
            dead.id,
            None,
        );
        service.save_selected_stream(
            "psid-phone",
            "device-phone",
            false,
            alive.id,
            alive.id,
            None,
        );
        assert_eq!(
            StreamService::selected_stream_id(
                ctx,
                Some("device-tv"),
                owner.id,
                None,
                None
            ),
            Some(dead.id)
        );
        assert_eq!(
            StreamService::selected_stream_id(
                ctx,
                Some("device-phone"),
                owner.id,
                None,
                None
            ),
            Some(alive.id)
        );
        assert_eq!(
            StreamService::selected_stream_id(ctx, None, owner.id, None, None),
            None,
            "a request without a device token never matches"
        );
        assert_eq!(
            StreamService::selected_stream_id(
                ctx,
                Some("device-tv"),
                owner.id,
                None,
                Some("psid-unknown")
            ),
            None,
            "a request with an unknown play session must not inherit the device's recent selection"
        );
        assert_eq!(
            StreamService::selected_stream_id(
                ctx,
                Some("device-tv"),
                owner.id,
                None,
                Some("psid-phone")
            ),
            Some(alive.id),
            "a known play session wins over the device's recent selection"
        );
        // A client can keep requesting the original stream ID for direct play
        // even though PlaybackInfo returned the fallback stream ID.
        let mut specific_service = StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id: owner.id,
            requested_id: Some(dead.id),
            show_ungrouped: true,
            stream_filter: None,
            user_id: None,
        });
        specific_service.streams = vec![dead.clone(), alive.clone()];
        assert!(
            specific_service
                .select_streams()
                .specific_requested
        );
        specific_service.save_selected_stream(
            "psid-specific",
            "device-a",
            true,
            dead.id,
            alive.id,
            None,
        );
        assert_eq!(
            StreamService::selected_stream_for(ctx, "psid-specific", dead.id),
            Some(alive.id)
        );
        assert_eq!(
            StreamService::device_selected_stream_for(
                ctx, "device-a", owner.id, dead.id
            ),
            Some(alive.id),
            "Infuse's sessionless direct request must resolve to the probed stream"
        );
        assert_eq!(
            StreamService::device_selected_stream_for(
                ctx, "device-a", alive.id, dead.id
            ),
            None,
            "recent fallback must not leak to another item"
        );
        assert_eq!(
            StreamService::device_selected_stream_for(
                ctx, "device-b", owner.id, dead.id
            ),
            None,
            "recent fallback must not leak to another device's session-less request"
        );
        specific_service.save_selected_stream(
            "psid-recovered",
            "device-a",
            true,
            dead.id,
            dead.id,
            None,
        );
        assert_eq!(
            StreamService::device_selected_stream_for(
                ctx, "device-a", owner.id, dead.id
            ),
            Some(dead.id),
            "a successful probe must replace a stale fallback"
        );
        // Unknown session: nothing.
        assert_eq!(
            StreamService::selected_stream_for(ctx, "psid-unknown", owner.id),
            None
        );
    }

    /// A client sending `MediaSourceId == item_id` (Android TV auto-play, or
    /// any client that doesn't omit the field) must get the same
    /// capability-ranked candidate an omitted MediaSourceId would — not just
    /// whichever stream happened to be first in DB order. Regression test for
    /// a bug where this case truncated to `all_streams[0]` before probing,
    /// leaving playback.rs's later ranking sort nothing else to rank.
    #[tokio::test]
    async fn auto_play_with_item_id_ranks_candidates_like_no_id_at_all() {
        use crate::integration_test::{authenticated_server, insert_test_source};

        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;

        let mut low_quality = insert_test_source(ctx).await;
        low_quality
            .stream_info
            .as_mut()
            .unwrap()
            .filename = Some("Movie.2026.CAM.x264-GROUP.mkv".to_string());
        let mut high_quality = insert_test_source(ctx).await;
        high_quality
            .stream_info
            .as_mut()
            .unwrap()
            .filename = Some("Movie.2026.2160p.BluRay.x265-GROUP.mkv".to_string());

        let item_id = uuid::Uuid::new_v4();
        let mut service = StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id,
            requested_id: Some(item_id),
            show_ungrouped: false,
            stream_filter: None,
            user_id: None,
        });
        // Low quality deliberately listed first — this is exactly what used
        // to get returned verbatim as "the" candidate.
        service.streams = vec![low_quality.clone(), high_quality.clone()];

        let selection = service.select_streams();
        assert!(
            !selection.specific_requested,
            "item_id as MediaSourceId must still be treated as auto-play"
        );
        assert_eq!(
            selection
                .candidates
                .len(),
            2,
            "all candidates must remain available for probing and the later ranking sort"
        );
        assert_eq!(
            selection
                .probe_pool
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![low_quality.id, high_quality.id],
            "probe fallback follows the ranked list, not the filenames"
        );
    }

    /// Auto-play probes a group representative against its group's pool,
    /// whatever the resolution (#910); a version the client picked keeps the
    /// selection's pool.
    #[tokio::test]
    async fn an_auto_played_group_falls_back_within_its_group() {
        use crate::integration_test::{authenticated_server, insert_test_source};
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let group = uuid::Uuid::new_v4();
        let mut representative = insert_test_source(ctx).await;
        representative.group_id = Some(group);
        let sibling = insert_test_source(ctx).await;
        let item_id = uuid::Uuid::new_v4();
        let mut service = StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id,
            requested_id: None,
            show_ungrouped: false,
            stream_filter: None,
            user_id: None,
        });
        service.streams = vec![representative.clone()];
        service.group_pools = [(group, vec![representative.clone(), sibling.clone()])]
            .into_iter()
            .collect();

        let sel = service.select_streams();
        assert!(!sel.specific_requested);
        let (pool, restrict) = service.fallback_for(
            &representative,
            &sel.probe_pool,
            sel.restrict_resolution,
            sel.specific_requested,
        );
        assert_eq!(
            pool.iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![representative.id, sibling.id]
        );
        assert!(!restrict, "a group falls back across resolutions");

        let (pool, restrict) =
            service.fallback_for(&representative, &sel.probe_pool, true, true);
        assert_eq!(
            pool.iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![representative.id],
            "a specific request keeps the selection's pool"
        );
        assert!(restrict);
    }

    /// With `stream_groups_list_grouped` a group's representative is also
    /// listed as itself; a request for that stream gets the stream, not the
    /// group entry.
    #[tokio::test]
    async fn a_requested_stream_listed_below_its_group_is_served_as_itself() {
        use crate::integration_test::{authenticated_server, insert_test_source};
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let plain = insert_test_source(ctx).await;
        let mut representative = plain.clone();
        representative.group_id = Some(uuid::Uuid::new_v4());
        let other = insert_test_source(ctx).await;
        let mut service = StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id: uuid::Uuid::new_v4(),
            requested_id: Some(plain.id),
            show_ungrouped: true,
            stream_filter: None,
            user_id: None,
        });
        service.streams = vec![representative, plain.clone(), other];

        let sel = service.select_streams();
        assert!(sel.specific_requested);
        assert_eq!(
            sel.candidates
                .iter()
                .map(|s| (s.id, s.group_id))
                .collect::<Vec<_>>(),
            vec![(plain.id, None)]
        );
    }

    /// What a caller removes (a download drops releases the debrid service
    /// doesn't hold yet) leaves the groups' fallbacks too, so a failed probe
    /// never opens one.
    #[tokio::test]
    async fn retained_streams_leave_the_group_fallbacks_too() {
        use crate::integration_test::{authenticated_server, insert_test_source};
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let group = uuid::Uuid::new_v4();
        let ready = insert_test_source(ctx).await;
        let not_ready = insert_test_source(ctx).await;
        let mut service = StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id: uuid::Uuid::new_v4(),
            requested_id: None,
            show_ungrouped: false,
            stream_filter: None,
            user_id: None,
        });
        service.streams = vec![ready.clone(), not_ready.clone()];
        service.group_pools = [(group, vec![ready.clone(), not_ready.clone()])]
            .into_iter()
            .collect();

        service.retain_streams(|s| s.id != not_ready.id);

        assert_eq!(
            service
                .streams
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![ready.id]
        );
        assert_eq!(
            service.group_pools[&group]
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![ready.id]
        );
    }

    /// With stream groups on, the initial PlaybackInfo lists one representative
    /// stream per group and is not a specific request, so a fallback is
    /// remembered under the item id exactly as without groups. A request for a
    /// group by its UUID answers with the group id, so its fallback is
    /// remembered under the group id.
    #[tokio::test]
    async fn probe_fallback_with_stream_groups() {
        use crate::integration_test::{
            authenticated_server, insert_test_source, seed_movie,
        };
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let owner = seed_movie(ctx).await;
        let group_a = uuid::Uuid::new_v4();
        let group_b = uuid::Uuid::new_v4();
        let mut dead = insert_test_source(ctx).await;
        let mut alive = insert_test_source(ctx).await;
        dead.group_id = Some(group_a);
        alive.group_id = Some(group_b);
        // Initial load: group representatives, no group context.
        let mut service = StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id: owner.id,
            requested_id: None,
            show_ungrouped: false,
            stream_filter: None,
            user_id: None,
        });
        service.streams = vec![dead.clone(), alive.clone()];
        let selection = service.select_streams();
        assert!(!selection.specific_requested);
        service.save_selected_stream(
            "psid-grouped",
            "device-a",
            selection.specific_requested,
            dead.id,
            alive.id,
            None,
        );
        assert_eq!(
            StreamService::selected_stream_for(ctx, "psid-grouped", owner.id),
            Some(alive.id)
        );

        // Group A requested by its UUID.
        let mut service = StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id: owner.id,
            requested_id: Some(group_a),
            show_ungrouped: false,
            stream_filter: None,
            user_id: None,
        });
        service.group = Some((
            group_a,
            "Group A".to_string(),
            vec![dead.clone(), alive.clone()],
        ));
        service.stream = Some(dead.clone());
        service.streams = vec![dead.clone(), alive.clone()];
        let selection = service.select_streams();
        assert!(selection.specific_requested);
        service.save_selected_stream(
            "psid-group-request",
            "device-a",
            selection.specific_requested,
            dead.id,
            alive.id,
            None,
        );
        assert_eq!(
            StreamService::selected_stream_for(ctx, "psid-group-request", group_a),
            Some(alive.id)
        );
    }

    /// A release whose probe just failed goes below the others, keeping their
    /// order, so the next PlaybackInfo doesn't start with it again.
    #[test]
    fn a_release_whose_probe_failed_goes_last() {
        let store = remux_utils::Store::new(16);
        let release = |title: &str| db::Media {
            id: uuid::Uuid::new_v4(),
            title: title.to_string(),
            ..Default::default()
        };
        let (broken, second, third) =
            (release("broken"), release("second"), release("third"));
        let ranked = vec![broken.clone(), second.clone(), third.clone()];
        let ids = |streams: Vec<db::Media>| {
            streams
                .into_iter()
                .map(|s| s.id)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            ids(below_failed_probes(ranked.clone(), &store)),
            vec![broken.id, second.id, third.id]
        );
        store.save(
            format!("probe_failed:{}", broken.id),
            (),
            std::time::Duration::from_secs(60),
        );
        assert!(crate::playback::probe::probe_failed_recently(
            &store, &broken.id
        ));
        assert_eq!(
            ids(below_failed_probes(ranked, &store)),
            vec![second.id, third.id, broken.id]
        );
    }
}

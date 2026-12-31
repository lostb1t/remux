use anyhow::Result;
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use std::{
    collections::{BTreeSet, HashMap},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tracing::{debug, warn};
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonPreset, AddonPresetRegistration,
    CatalogAddon, CatalogInfo, MediaKind, MetaAddon, ResourceType, SearchAddon,
    TreeAddon, stremio::is_distinctive_title,
};
use crate::{
    AppContext, api, common, db, sdks,
    sdks::{CachedEndpoint, ClientError, remux::MetadataLanguage},
    services::MediaResolveService,
};

pub mod discover;
pub mod lookup;

pub struct TmdbPreset;

impl AddonPreset for TmdbPreset {
    fn id(&self) -> &'static str {
        "tmdb"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "tmdb".to_string(),
            display_name: "TMDB".to_string(),
            description:
                "The Movie Database — high-resolution images, fallback metadata, \
                 and people search."
                    .to_string(),
            icon: None,
            supported_resources: vec![
                AddonMetadata::simple_resource(ResourceType::Meta),
                AddonMetadata::simple_resource(ResourceType::Search),
                AddonMetadata::simple_resource(ResourceType::Catalog),
            ],
            supported_types: vec![
                MediaKind::Movie,
                MediaKind::Series,
                MediaKind::Episode,
                MediaKind::Person,
            ],
            supported_resources_user: vec![ResourceType::Search],
            supported_types_user: vec![
                MediaKind::Movie,
                MediaKind::Series,
                MediaKind::Episode,
                MediaKind::Person,
            ],
            options: vec![super::AddonOption {
                id: discover::CFG_KEY.to_string(),
                name: "Discover catalogs".to_string(),
                description: Some(
                    "Custom catalogs built from TMDB discover queries. Added and edited \
                     in the addon's catalog table."
                        .to_string(),
                ),
                required: false,
                default: None,
                kind: super::AddonOptionType::DiscoverCatalogs,
            }],
        }
    }

    fn from_cfg(
        &self,
        _addon_id: Uuid,
        cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        let discover = discover::parse_cfg(cfg)?;
        let addon = Arc::new(TmdbAddon);
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            meta: Some(addon.clone()),
            search: Some(addon.clone()),
            tree: Some(addon.clone()),
            catalog: Some(Arc::new(TmdbCatalogs { discover })),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(TmdbPreset))
}

pub struct TmdbAddon;

/// The path of a TMDB image file as a bitmap. A logo may be an SVG, which
/// some clients cannot display; TMDB serves the same logo as a PNG when the
/// path ends `.png`.
fn tmdb_file(path: &str) -> std::borrow::Cow<'_, str> {
    match path.strip_suffix(".svg") {
        Some(stem) => format!("{stem}.png").into(),
        None => path.into(),
    }
}

fn tmdb_image(path: Option<&str>, kind: db::ImageKind) -> Option<String> {
    let size = match kind {
        // A logo is proxied as is, never resized for the client, so it has
        // to be sharp on a 4K screen: 500px was visibly soft there.
        db::ImageKind::Backdrop | db::ImageKind::Logo => "w1280",
        db::ImageKind::Primary | db::ImageKind::Thumb => "w780",
    };
    path.filter(|p| !p.is_empty())
        .map(|p| format!("https://image.tmdb.org/t/p/{}{}", size, tmdb_file(p)))
}

#[async_trait]
impl AddonKind for TmdbAddon {
    fn id(&self) -> &'static str {
        "tmdb"
    }
}

#[async_trait]
impl MetaAddon for TmdbAddon {
    async fn supports(&self, media: &db::Media) -> bool {
        matches!(
            media.kind,
            db::MediaKind::Movie
                | db::MediaKind::Series
                | db::MediaKind::Season
                | db::MediaKind::Episode
                | db::MediaKind::Person
        )
    }

    async fn meta_fetch(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        config: &crate::api::ServerConfiguration,
    ) -> Result<Option<db::Media>> {
        match fetch_tmdb_meta(media, ctx, config).await {
            Err(e) if is_404(&e) => {
                fetch_tmdb_meta_by_other_ids(media, ctx, config).await
            }
            other => other,
        }
    }

    async fn rate_limit_cooldown(&self) -> Duration {
        common::tmdb_rate_limit()
            .remaining_cooldown()
            .await
    }

    async fn images_fetch(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        options: super::ImageFetchOptions,
    ) -> Result<Vec<crate::api::RemoteImageInfo>> {
        tmdb_remote_images(ctx, media, options).await
    }
}

#[async_trait]
impl SearchAddon for TmdbAddon {
    async fn search_supports(&self, kind: &db::MediaKind) -> bool {
        matches!(
            kind,
            db::MediaKind::Person | db::MediaKind::Movie | db::MediaKind::Series
        )
    }

    async fn search(
        &self,
        kind: &db::MediaKind,
        query: &str,
        limit: usize,
        ctx: &AppContext,
    ) -> Result<Option<Vec<db::Media>>> {
        match kind {
            db::MediaKind::Person => {
                Ok(Some(search_tmdb_person(query, limit, ctx).await?))
            }
            db::MediaKind::Movie => {
                Ok(Some(search_tmdb_movie(query, limit, ctx).await?))
            }
            db::MediaKind::Series => {
                Ok(Some(search_tmdb_series(query, limit, ctx).await?))
            }
            _ => Ok(None),
        }
    }

    async fn search_titles_in(
        &self,
        kind: &db::MediaKind,
        query: &str,
        ctx: &AppContext,
        language: &MetadataLanguage,
    ) -> HashMap<Uuid, String> {
        search_tmdb_titles_in(kind, query, ctx, language)
            .await
            .unwrap_or_else(|error| {
                warn!(%error, %language, "TMDB translated search failed");
                HashMap::new()
            })
    }

    async fn person_credits(
        &self,
        person: &db::Media,
        ctx: &AppContext,
        language: Option<&MetadataLanguage>,
    ) -> Result<(Vec<db::Media>, HashMap<Uuid, String>)> {
        let Some(person_id) = person
            .external_ids
            .tmdb
        else {
            return Ok(Default::default());
        };
        let config = crate::db::Settings::get_config(&ctx.db).await?;
        let client = tmdb_client(
            config.get_tmdb_key(),
            &ctx.config
                .tmdb_base_url,
        )?;
        let fetch = |language: Option<String>| {
            client.execute(
                sdks::tmdb::PersonCombinedCreditsEndpoint {
                    person_id,
                    language,
                }
                .with_cache(Duration::from_secs(86400)),
            )
        };
        // The stubs keep the server-language titles, like search results;
        // the reader's language only changes what they see.
        let server_language = config
            .preferred_metadata_language
            .clone();
        let reader_language = language
            .map(sdks::tmdb::language_param)
            .filter(|l| server_language.as_ref() != Some(l));
        let (credits, translated) = futures::join!(fetch(server_language), async {
            match reader_language {
                Some(language) => Some(fetch(Some(language)).await),
                None => None,
            }
        });
        let credits = credits?;
        let titles = match translated {
            Some(Ok(translated)) => person_credit_titles(&credits, &translated),
            Some(Err(error)) => {
                warn!(%error, "TMDB translated person credits failed");
                HashMap::new()
            }
            None => HashMap::new(),
        };
        Ok((person_credit_stubs(&credits), titles))
    }
}

/// A credit's title, keyed by the id its stub gets.
fn person_credit_title(c: &sdks::tmdb::PersonCredit) -> Option<(Uuid, &str)> {
    use sdks::tmdb::CreditMediaType;
    let (kind, title) = match c.media_type {
        CreditMediaType::Movie => (
            db::MediaKind::Movie,
            c.title
                .as_deref()?,
        ),
        CreditMediaType::Tv => (
            db::MediaKind::Series,
            c.name
                .as_deref()?,
        ),
        CreditMediaType::Other => return None,
    };
    Some((
        common::stable_media_uuid(&kind, &format!("tmdb:{}", c.id)),
        title,
    ))
}

/// The titles in `translated` that differ from the server-language ones in
/// `credits`, keyed by stub id.
fn person_credit_titles(
    credits: &sdks::tmdb::PersonCombinedCredits,
    translated: &sdks::tmdb::PersonCombinedCredits,
) -> HashMap<Uuid, String> {
    let all = |c: &sdks::tmdb::PersonCombinedCredits| {
        c.cast
            .iter()
            .chain(
                c.crew
                    .iter(),
            )
            .filter_map(person_credit_title)
            .map(|(id, title)| (id, title.to_string()))
            .collect::<HashMap<Uuid, String>>()
    };
    let server = all(credits);
    all(translated)
        .into_iter()
        .filter(|(id, title)| {
            !title
                .trim()
                .is_empty()
                && server.get(id) != Some(title)
        })
        .collect()
}

/// Talk and news shows: a guest spot there isn't part of a filmography.
const NON_FILMOGRAPHY_TV_GENRES: [i64; 2] = [10767, 10763];

/// At most this many titles per person and kind (movies, series), the most
/// popular ones. Per kind, so a person with many series still gets their
/// movies (a page's kind filter runs after this cut).
const MAX_PERSON_CREDITS: usize = 200;

/// A person's movies and shows, cast and crew, as stubs: one per title, the
/// most popular ones of each kind, newest first.
fn person_credit_stubs(credits: &sdks::tmdb::PersonCombinedCredits) -> Vec<db::Media> {
    use sdks::tmdb::CreditMediaType;
    let mut seen = BTreeSet::new();
    let mut picked: Vec<&sdks::tmdb::PersonCredit> = credits
        .cast
        .iter()
        .chain(
            credits
                .crew
                .iter(),
        )
        // Search leaves adult titles out (`include_adult=false`); so do these.
        .filter(|c| !c.adult)
        .filter(|c| match c.media_type {
            CreditMediaType::Movie => true,
            CreditMediaType::Tv => !c
                .genre_ids
                .iter()
                .any(|g| NON_FILMOGRAPHY_TV_GENRES.contains(g)),
            CreditMediaType::Other => false,
        })
        .filter(|c| seen.insert((c.media_type == CreditMediaType::Tv, c.id)))
        .collect();
    picked.sort_by(|a, b| {
        b.popularity
            .unwrap_or(0.0)
            .total_cmp(
                &a.popularity
                    .unwrap_or(0.0),
            )
    });
    let mut per_kind: HashMap<bool, usize> = HashMap::new();
    picked.retain(|c| {
        let n = per_kind
            .entry(c.media_type == CreditMediaType::Tv)
            .or_default();
        *n += 1;
        *n <= MAX_PERSON_CREDITS
    });
    let mut stubs: Vec<db::Media> = picked
        .into_iter()
        .filter_map(|c| match c.media_type {
            CreditMediaType::Movie => {
                Some(movie_result_to_stub(sdks::tmdb::MovieSearchResult {
                    id: c.id,
                    title: c
                        .title
                        .clone()?,
                    original_title: None,
                    original_language: None,
                    release_date: c.release_date,
                    poster_path: c
                        .poster_path
                        .clone(),
                    popularity: c.popularity,
                }))
            }
            CreditMediaType::Tv => {
                Some(series_result_to_stub(sdks::tmdb::SeriesSearchResult {
                    id: c.id,
                    name: c
                        .name
                        .clone()?,
                    original_name: None,
                    original_language: None,
                    first_air_date: c.first_air_date,
                    poster_path: c
                        .poster_path
                        .clone(),
                    popularity: c.popularity,
                }))
            }
            CreditMediaType::Other => None,
        })
        .collect();
    // Undated (announced) titles last.
    stubs.sort_by(|a, b| {
        b.released_at
            .cmp(&a.released_at)
    });
    stubs
}

// ---------------------------------------------------------------------------
// CatalogAddon
// ---------------------------------------------------------------------------

struct CatalogDef {
    id: &'static str,
    name: &'static str,
    kind: db::MediaKind,
    collection_kind: db::CollectionMediaKind,
}

const TMDB_CATALOGS: &[CatalogDef] = &[
    CatalogDef {
        id: "popular_movies",
        name: "Popular Movies",
        kind: db::MediaKind::Movie,
        collection_kind: db::CollectionMediaKind::Movie,
    },
    CatalogDef {
        id: "popular_tv",
        name: "Popular TV Shows",
        kind: db::MediaKind::Series,
        collection_kind: db::CollectionMediaKind::Series,
    },
    CatalogDef {
        id: "top_rated_movies",
        name: "Top Rated Movies",
        kind: db::MediaKind::Movie,
        collection_kind: db::CollectionMediaKind::Movie,
    },
    CatalogDef {
        id: "top_rated_tv",
        name: "Top Rated TV Shows",
        kind: db::MediaKind::Series,
        collection_kind: db::CollectionMediaKind::Series,
    },
    CatalogDef {
        id: "trending_movies_week",
        name: "Trending Movies This Week",
        kind: db::MediaKind::Movie,
        collection_kind: db::CollectionMediaKind::Movie,
    },
    CatalogDef {
        id: "trending_tv_week",
        name: "Trending TV This Week",
        kind: db::MediaKind::Series,
        collection_kind: db::CollectionMediaKind::Series,
    },
];

/// The TMDB addon's catalogs: the built-in charts plus the admin's
/// discover catalogs (`discover_catalogs` option).
pub struct TmdbCatalogs {
    discover: Vec<discover::DiscoverCatalog>,
}

#[async_trait]
impl CatalogAddon for TmdbCatalogs {
    async fn catalog_list(&self, _ctx: &AppContext) -> Result<Vec<CatalogInfo>> {
        let defined = self
            .discover
            .iter()
            .map(discover::catalog_info);
        Ok(TMDB_CATALOGS
            .iter()
            .map(|c| CatalogInfo {
                media_kind: Some(
                    c.kind
                        .clone(),
                ),
                collection_media_kind: Some(
                    c.collection_kind
                        .clone(),
                ),
                default_enabled: false,
                default_max_items: Some(100),
                ..CatalogInfo::new(c.id, c.name)
            })
            .chain(defined)
            .collect())
    }

    async fn catalog_stream_tracked(
        &self,
        ctx: &AppContext,
        local_id: &str,
    ) -> Result<Option<super::CatalogStream>> {
        let Some(def) = discover::find(&self.discover, local_id) else {
            return Ok(self
                .catalog_stream(ctx, local_id)
                .await?
                .map(super::CatalogStream::from));
        };
        let config = crate::db::Settings::get_config(&ctx.db).await?;
        let client = tmdb_client(
            config.get_tmdb_key(),
            &ctx.config
                .tmdb_base_url,
        )?;
        Ok(Some(discover::stream(
            def,
            client,
            ctx.db
                .clone(),
            chrono::Local::now().date_naive(),
        )))
    }

    async fn catalog_stream(
        &self,
        ctx: &AppContext,
        local_id: &str,
    ) -> Result<Option<Pin<Box<dyn Stream<Item = db::Media> + Send>>>> {
        if discover::find(&self.discover, local_id).is_some() {
            return Ok(self
                .catalog_stream_tracked(ctx, local_id)
                .await?
                .map(super::CatalogStream::into_boxed));
        }
        let config = crate::db::Settings::get_config(&ctx.db).await?;
        let client = tmdb_client(
            config.get_tmdb_key(),
            &ctx.config
                .tmdb_base_url,
        )?;

        let stream: Pin<Box<dyn Stream<Item = db::Media> + Send>> = match local_id {
            "popular_movies" => Box::pin(builtin_discover(
                client,
                discover::DiscoverKind::Movie,
                sdks::tmdb::DiscoverQuery {
                    sort_by: Some("popularity.desc".into()),
                    ..Default::default()
                },
            )),
            "popular_tv" => Box::pin(builtin_discover(
                client,
                discover::DiscoverKind::Series,
                sdks::tmdb::DiscoverQuery {
                    sort_by: Some("popularity.desc".into()),
                    ..Default::default()
                },
            )),
            "top_rated_movies" => Box::pin(builtin_discover(
                client,
                discover::DiscoverKind::Movie,
                sdks::tmdb::DiscoverQuery {
                    sort_by: Some("vote_average.desc".into()),
                    vote_count_gte: Some(300),
                    ..Default::default()
                },
            )),
            "top_rated_tv" => Box::pin(builtin_discover(
                client,
                discover::DiscoverKind::Series,
                sdks::tmdb::DiscoverQuery {
                    sort_by: Some("vote_average.desc".into()),
                    vote_count_gte: Some(300),
                    ..Default::default()
                },
            )),
            "trending_movies_week" => Box::pin(trending_movie_stream(
                client,
                sdks::tmdb::TrendingWindow::Week,
            )),
            "trending_tv_week" => {
                Box::pin(trending_tv_stream(client, sdks::tmdb::TrendingWindow::Week))
            }
            _ => return Ok(None),
        };

        Ok(Some(stream))
    }
}

fn movie_result_to_stub(m: sdks::tmdb::MovieSearchResult) -> db::Media {
    let id =
        common::stable_media_uuid(&db::MediaKind::Movie, &format!("tmdb:{}", m.id));
    let mut media = db::Media {
        id,
        title: m.title,
        kind: db::MediaKind::Movie,
        released_at: m
            .release_date
            .and_then(|d| d.and_hms_opt(0, 0, 0)),
        external_ids: db::ExternalIds {
            tmdb: Some(m.id),
            ..Default::default()
        },
        ..Default::default()
    };
    if let Some(url) = tmdb_image(
        m.poster_path
            .as_deref(),
        db::ImageKind::Primary,
    ) {
        media.set_image(db::ImageKind::Primary, url);
    }
    media
}

fn series_result_to_stub(s: sdks::tmdb::SeriesSearchResult) -> db::Media {
    let id =
        common::stable_media_uuid(&db::MediaKind::Series, &format!("tmdb:{}", s.id));
    let mut media = db::Media {
        id,
        title: s.name,
        kind: db::MediaKind::Series,
        released_at: s
            .first_air_date
            .and_then(|d| d.and_hms_opt(0, 0, 0)),
        external_ids: db::ExternalIds {
            tmdb: Some(s.id),
            ..Default::default()
        },
        ..Default::default()
    };
    if let Some(url) = tmdb_image(
        s.poster_path
            .as_deref(),
        db::ImageKind::Primary,
    ) {
        media.set_image(db::ImageKind::Primary, url);
    }
    media
}

/// A built-in chart: every page TMDB serves, until the import's cap.
fn builtin_discover(
    client: sdks::RestClient<sdks::BearerAuth>,
    kind: discover::DiscoverKind,
    query: sdks::tmdb::DiscoverQuery,
) -> impl Stream<Item = db::Media> + Send {
    discover::discover_pages(
        client,
        kind,
        query,
        discover::TMDB_LAST_PAGE,
        Default::default(),
    )
    .flat_map(futures::stream::iter)
}

fn trending_movie_stream(
    client: sdks::RestClient<sdks::BearerAuth>,
    window: sdks::tmdb::TrendingWindow,
) -> impl Stream<Item = db::Media> + Send {
    futures::stream::unfold(
        (client, Some(1u32)),
        move |(client, maybe_page)| async move {
            let page = maybe_page?;
            let resp = client
                .execute(sdks::tmdb::TrendingMovieEndpoint {
                    window,
                    page: Some(page),
                })
                .await
                .ok()?;
            if resp
                .results
                .is_empty()
            {
                return None;
            }
            let items: Vec<db::Media> = resp
                .results
                .into_iter()
                .map(movie_result_to_stub)
                .collect();
            let next = (page < resp.total_pages).then_some(page + 1);
            Some((futures::stream::iter(items), (client, next)))
        },
    )
    .flatten()
}

fn trending_tv_stream(
    client: sdks::RestClient<sdks::BearerAuth>,
    window: sdks::tmdb::TrendingWindow,
) -> impl Stream<Item = db::Media> + Send {
    futures::stream::unfold(
        (client, Some(1u32)),
        move |(client, maybe_page)| async move {
            let page = maybe_page?;
            let resp = client
                .execute(sdks::tmdb::TrendingTvEndpoint {
                    window,
                    page: Some(page),
                })
                .await
                .ok()?;
            if resp
                .results
                .is_empty()
            {
                return None;
            }
            let items: Vec<db::Media> = resp
                .results
                .into_iter()
                .map(series_result_to_stub)
                .collect();
            let next = (page < resp.total_pages).then_some(page + 1);
            Some((futures::stream::iter(items), (client, next)))
        },
    )
    .flatten()
}

// ---------------------------------------------------------------------------
// TMDB SDK type → db::Media conversions
// ---------------------------------------------------------------------------

fn tmdb_external_ids(
    tmdb_id: i64,
    external: Option<&sdks::tmdb::ExternalIds>,
) -> db::ExternalIds {
    db::ExternalIds {
        tmdb: Some(tmdb_id),
        imdb: external
            .and_then(|ids| {
                ids.imdb_id
                    .as_ref()
            })
            .and_then(|id| db::NonEmptyString::try_new(id.clone()).ok()),
        tvdb: external.and_then(|ids| ids.tvdb_id),
        ..Default::default()
    }
}

impl From<&sdks::tmdb::Season> for db::Media {
    fn from(s: &sdks::tmdb::Season) -> Self {
        let air_date = s
            .air_date
            .and_then(|d| d.and_hms_opt(0, 0, 0));
        let mut media = db::Media {
            kind: db::MediaKind::Season,
            title: crate::addons::season_title(s.season_number),
            description: s
                .overview
                .clone()
                .and_then(|o| db::NonEmptyString::try_new(o).ok()),
            idx: Some(s.season_number),
            external_ids: tmdb_external_ids(
                s.id,
                s.external_ids
                    .as_ref(),
            ),
            released_at: air_date,
            digital_released_at: air_date,
            ..Default::default()
        };
        if let Some(url) = tmdb_image(
            s.poster_path
                .as_deref(),
            db::ImageKind::Primary,
        ) {
            media.set_image(db::ImageKind::Primary, url);
        }
        media
    }
}

impl From<&sdks::tmdb::Episode> for db::Media {
    fn from(ep: &sdks::tmdb::Episode) -> Self {
        let external_ratings = db::ExternalRatings {
            tmdb: ep
                .vote_average
                .map(|score| db::Rating {
                    score,
                    vote_count: ep
                        .vote_count
                        .map(|v| v as u32),
                }),
            ..Default::default()
        };
        let mut media = db::Media {
            kind: db::MediaKind::Episode,
            title: ep
                .name
                .clone(),
            description: ep
                .overview
                .clone()
                .and_then(|o| db::NonEmptyString::try_new(o).ok()),
            idx: Some(ep.episode_number),
            parent_idx: Some(ep.season_number),
            external_ids: db::ExternalIds {
                tmdb_season: Some(ep.season_number),
                tmdb_episode: Some(ep.episode_number),
                ..tmdb_external_ids(
                    ep.id,
                    ep.external_ids
                        .as_ref(),
                )
            },
            released_at: ep
                .air_date
                .and_then(|d| d.and_hms_opt(0, 0, 0)),
            runtime: ep
                .runtime
                .map(|r| r * 60),
            rating_audience: external_ratings.audience_rating(),
            external_ratings: Some(external_ratings),
            refreshed_at: Some(chrono::Utc::now().naive_utc()),
            ..Default::default()
        };
        if let Some(url) = tmdb_image(
            ep.still_path
                .as_deref(),
            db::ImageKind::Primary,
        ) {
            media.set_image(db::ImageKind::Primary, url);
        }
        media
    }
}

// ---------------------------------------------------------------------------
// Seasons from TMDB's "Seasons" episode group
// ---------------------------------------------------------------------------

/// The seasons a series is shown in when TMDB keeps a run that aired as
/// several seasons as one, and the series' "Seasons" episode group lists the
/// seasons it aired in (TMDB's rule: anime without an official season
/// number is one season). Entry `k` lists where TMDB has the episodes of
/// shown season `k + 1`, in order. Specials stay as TMDB has them.
///
/// Episodes keep TMDB's order: a shown season is a run of one TMDB season,
/// so only where seasons start changes. Every episode keeps its TMDB place
/// (`ExternalIds::tmdb_season`), so trackers and lookups are not affected.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SeasonSplit {
    seasons: Vec<Vec<(i64, i64)>>,
}

impl SeasonSplit {
    /// The group's seasons, taken only when each lists episodes of one TMDB
    /// season, together they list TMDB's regular episodes in TMDB's order,
    /// each once, and at least one TMDB season is split. Episodes TMDB added
    /// after the group's last one stay as TMDB has them: in the last shown
    /// season while they are in its TMDB season, in their own season after.
    /// Anything else, such as a group that reorders, merges or leaves out
    /// episodes, keeps TMDB's seasons.
    fn from_group(
        seasons: &[sdks::tmdb::Season],
        group: &sdks::tmdb::EpisodeGroup,
    ) -> Option<Self> {
        let regular: Vec<(i64, i64)> = seasons
            .iter()
            .filter(|s| s.season_number > 0)
            .flat_map(|s| {
                (1..=i64::from(
                    s.episode_count
                        .unwrap_or(0),
                ))
                    .map(move |e| (s.season_number, e))
            })
            .collect();
        let mut parts: Vec<&sdks::tmdb::EpisodeGroupPart> = group
            .groups
            .iter()
            .filter(|p| {
                p.episodes
                    .iter()
                    .any(|e| e.season_number > 0)
            })
            .collect();
        parts.sort_by_key(|p| p.order);
        let mut split: Vec<Vec<(i64, i64)>> = Vec::with_capacity(parts.len());
        for part in parts {
            let mut episodes: Vec<&sdks::tmdb::EpisodeGroupEpisode> = part
                .episodes
                .iter()
                .collect();
            episodes.sort_by_key(|e| e.order);
            let numbers: Vec<(i64, i64)> = episodes
                .iter()
                .map(|e| (e.season_number, e.episode_number))
                .collect();
            if numbers
                .iter()
                .any(|(s, _)| *s != numbers[0].0)
            {
                return None;
            }
            split.push(numbers);
        }
        let covered = split
            .iter()
            .map(Vec::len)
            .sum::<usize>();
        if covered == 0
            || !split
                .iter()
                .flatten()
                .eq(regular[..covered.min(regular.len())].iter())
        {
            return None;
        }
        for &(season, episode) in &regular[covered..] {
            match split.last_mut() {
                Some(last) if last[0].0 == season => last.push((season, episode)),
                _ => split.push(vec![(season, episode)]),
            }
        }
        let regular_seasons = seasons
            .iter()
            .filter(|s| {
                s.season_number > 0
                    && s.episode_count
                        .unwrap_or(0)
                        > 0
            })
            .count();
        (split.len() > regular_seasons).then_some(Self { seasons: split })
    }

    /// How many regular seasons the series is shown in.
    fn len(&self) -> usize {
        self.seasons
            .len()
    }

    /// Where TMDB has the episodes of shown `season`, in order.
    fn season(&self, season: i64) -> Option<&[(i64, i64)]> {
        let index = usize::try_from(season.checked_sub(1)?).ok()?;
        self.seasons
            .get(index)
            .map(Vec::as_slice)
    }

    /// The TMDB season shown `season` comes from, and whether it is all of
    /// it: shown alone, it keeps that season's ids and text.
    fn tmdb_season(&self, season: i64) -> Option<(i64, bool)> {
        let tmdb = self.season(season)?[0].0;
        let parts = self
            .seasons
            .iter()
            .filter(|s| s[0].0 == tmdb)
            .count();
        Some((tmdb, parts == 1))
    }
}

/// A day: groups change rarely, and a change only moves where episodes are
/// shown, which the next refresh picks up.
const EPISODE_GROUP_TTL: Duration = Duration::from_secs(86400);

/// The series' seasons as its "Seasons" episode group splits them, or `None`
/// when it has no such group or none fits (see [`SeasonSplit::from_group`]).
/// The group list comes with the series' details; only a series that has
/// one costs a call, cached for a day. Only a 404 counts as no group: any
/// other failure is returned, or a refresh during a TMDB problem would move
/// every episode back to TMDB's seasons.
async fn season_split(
    client: &sdks::RestClient<sdks::BearerAuth>,
    series: &SeriesSeasons,
) -> Result<Option<SeasonSplit>> {
    for id in &series.seasons_groups {
        let group = match client
            .execute_arc(
                sdks::tmdb::EpisodeGroupEndpoint { id: id.clone() }
                    .with_cache(EPISODE_GROUP_TTL),
            )
            .await
        {
            Ok(group) => group,
            Err(ClientError::Http { status: 404, .. }) => continue,
            Err(error) => return Err(error.into()),
        };
        if let Some(split) = SeasonSplit::from_group(&series.seasons, &group) {
            return Ok(Some(split));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// TMDB tree (seasons + episodes)
// ---------------------------------------------------------------------------

#[async_trait]
impl TreeAddon for TmdbAddon {
    fn supports(&self, root: &db::Media) -> bool {
        matches!(root.kind, db::MediaKind::Series | db::MediaKind::Season)
    }

    async fn get_children(
        &self,
        root: &db::Media,
        ctx: &AppContext,
    ) -> Result<Option<Vec<db::Media>>> {
        match root.kind {
            db::MediaKind::Series => tmdb_series_seasons(root, ctx).await,
            db::MediaKind::Season => tmdb_season_episodes(root, ctx).await,
            _ => Ok(None),
        }
    }

    async fn rate_limit_cooldown(&self) -> Duration {
        common::tmdb_rate_limit()
            .remaining_cooldown()
            .await
    }
}

fn tmdb_client(
    api_key: &str,
    base_url: &str,
) -> Result<sdks::RestClient<sdks::BearerAuth>> {
    Ok(sdks::RestClient::new(base_url)?
        .with_auth(sdks::BearerAuth {
            token: api_key.to_string(),
        })
        .with_retry(sdks::ExponentialBackoff::builder().build_with_max_retries(3))
        // TMDB never sends a `Retry-After` header on 429s (they dropped
        // fixed rate limiting in 2019), so without this every 429 falls
        // back to the SDK's generic 60s default, which is far longer than
        // TMDB's actual throttle window. Keep this in sync with
        // `common::tmdb_client_from_config`'s value — both share one
        // cooldown, and a 429 seen on either client installs its own
        // fallback as the block duration.
        .with_default_retry_after(std::time::Duration::from_secs(2))
        // This is the client TmdbAddon's own meta_fetch/tree/catalog use —
        // the highest-traffic TMDB path during a refresh. Without sharing
        // the same cooldown as `common::tmdb_client`, a 429 seen here would
        // never throttle calls made through that other factory, and vice
        // versa: two independent clients, two independent (and inconsistent)
        // views of whether TMDB is currently rate-limiting us.
        .with_shared_rate_limit(common::tmdb_rate_limit()))
}

/// The TMDB client and the server configuration a tree call reads its
/// metadata language from, in one settings lookup. Built per call like
/// `fetch_tmdb_meta`'s, so a changed API key or base url applies at once.
async fn tmdb_client_from_ctx(
    ctx: &AppContext,
) -> Result<(
    sdks::RestClient<sdks::BearerAuth>,
    crate::api::ServerConfiguration,
)> {
    let config = crate::db::Settings::get_config(&ctx.db).await?;
    let client = tmdb_client(
        config.get_tmdb_key(),
        &ctx.config
            .tmdb_base_url,
    )?;
    Ok((client, config))
}

async fn tmdb_series_seasons(
    series: &db::Media,
    ctx: &AppContext,
) -> Result<Option<Vec<db::Media>>> {
    let Some(tmdb_id) = series
        .external_ids
        .tmdb
    else {
        return Ok(None);
    };
    let (client, config) = tmdb_client_from_ctx(ctx).await?;
    let tmdb_series = series_seasons(
        &client,
        tmdb_id,
        config
            .preferred_metadata_language
            .clone(),
    )
    .await?;
    // Fetched once here, before the seasons below list their episodes
    // concurrently and would each miss the cache at the same time.
    cinemeta_episodes(series, ctx).await;
    let split = season_split(&client, &tmdb_series).await?;

    let series_key = series.series_canonical_key();
    let shown = |s: &sdks::tmdb::Season, number: i64| {
        let mut stub = db::Media::from(s);
        stub.idx = Some(number);
        stub.title = crate::addons::season_title(number);
        stub.id = db::Media::season_id(&series_key, number);
        stub.parent_id = Some(series.id);
        stub.grandparent_id = Some(series.id);
        stub
    };

    // A part of a TMDB season starts the day its first episode aired. Set
    // here, not only by the season's own refresh: the part can take over the
    // row of a season that had another date.
    let mut aired = HashMap::new();
    if let Some(split) = &split {
        for number in 1..=split.len() as i64 {
            let Some((tmdb, false)) = split.tmdb_season(number) else {
                continue;
            };
            let first = split
                .season(number)
                .and_then(<[_]>::first)
                .map(|&(_, e)| e);
            if let (Some(first), Ok(season)) = (
                first,
                localized_season(
                    &client,
                    tmdb_id,
                    tmdb,
                    config
                        .preferred_metadata_language
                        .clone(),
                )
                .await,
            ) {
                let date = season
                    .episodes
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .find(|e| e.episode_number == first)
                    .and_then(|e| e.air_date)
                    .and_then(|d| d.and_hms_opt(0, 0, 0));
                aired.insert(number, date);
            }
        }
    }

    let seasons: Vec<db::Media> = match &split {
        Some(split) => {
            let specials = tmdb_series
                .seasons
                .iter()
                .filter(|s| s.season_number == 0)
                .map(|s| shown(s, 0));
            let regular = (1..=split.len() as i64).filter_map(|number| {
                let (tmdb, whole) = split.tmdb_season(number)?;
                let source = tmdb_series
                    .seasons
                    .iter()
                    .find(|s| s.season_number == tmdb)?;
                let mut stub = shown(source, number);
                // A part of a TMDB season has no TMDB season of its own.
                if !whole {
                    let date = aired
                        .get(&number)
                        .copied()
                        .flatten();
                    stub.description = None;
                    stub.released_at = date;
                    stub.digital_released_at = date;
                    stub.external_ids = db::ExternalIds::default();
                }
                Some(stub)
            });
            specials
                .chain(regular)
                .collect()
        }
        None => tmdb_series
            .seasons
            .iter()
            .map(|s| shown(s, s.season_number))
            .collect(),
    };

    if seasons.is_empty() {
        Ok(None)
    } else {
        Ok(Some(seasons))
    }
}

async fn tmdb_season_episodes(
    season: &db::Media,
    ctx: &AppContext,
) -> Result<Option<Vec<db::Media>>> {
    let (Some(gp), Some(season_number)) = (
        season
            .grandparent
            .as_deref(),
        season.idx,
    ) else {
        return Ok(None);
    };
    let Some(series_tmdb_id) = gp
        .external_ids
        .tmdb
    else {
        return Ok(None);
    };
    let (client, config) = tmdb_client_from_ctx(ctx).await?;
    let preferred_language = config.preferred_metadata_language;
    // A season the series' "Seasons" group cuts out of a TMDB season lists
    // the episodes of that season it holds. Everything below works in TMDB's
    // numbers; the episodes take their shown place last.
    let series =
        series_seasons(&client, series_tmdb_id, preferred_language.clone()).await?;
    let split = season_split(&client, &series).await?;
    let shown = split
        .as_ref()
        .and_then(|split| split.season(season_number));
    let tmdb_season = shown.map_or(season_number, |numbers| numbers[0].0);
    let season_details =
        localized_season(&client, series_tmdb_id, tmdb_season, preferred_language)
            .await?;

    let anchor = gp.series_canonical_key();
    let mut episodes: Vec<db::Media> = season_details
        .episodes
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|ep| {
            shown.is_none_or(|numbers| {
                numbers.contains(&(ep.season_number, ep.episode_number))
            })
        })
        .map(|ep| {
            let mut stub = db::Media::from(ep);
            stub.id =
                db::Media::episode_id(&anchor, ep.season_number, ep.episode_number);
            stub.parent_id = Some(db::Media::season_id(&anchor, ep.season_number));
            stub.grandparent_id = season.parent_id;
            stub
        })
        .collect::<Vec<_>>();
    add_episode_external_ids(&client, series_tmdb_id, tmdb_season, &mut episodes).await;
    if let (Some(cinemeta), Some(imdb)) = (
        cinemeta_episodes(gp, ctx).await,
        gp.external_ids
            .imdb
            .as_deref(),
    ) {
        add_stremio_ids(&cinemeta, imdb, &mut episodes);
    }
    if let Some(numbers) = shown {
        place_in_shown_season(&mut episodes, numbers, &anchor, season_number);
    }

    if episodes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(episodes))
    }
}

/// Moves a TMDB season's episodes to shown `season`, which holds the
/// episodes at `numbers` (TMDB's places, in order), numbered from 1. Their
/// TMDB place stays in `ExternalIds::tmdb_season`.
fn place_in_shown_season(
    episodes: &mut Vec<db::Media>,
    numbers: &[(i64, i64)],
    anchor: &str,
    season: i64,
) {
    for episode in episodes.iter_mut() {
        let Some(place) = episode
            .tmdb_numbers()
            .and_then(|n| {
                numbers
                    .iter()
                    .position(|shown| *shown == n)
            })
        else {
            continue;
        };
        let number = place as i64 + 1;
        episode.parent_idx = Some(season);
        episode.idx = Some(number);
        episode.id = db::Media::episode_id(anchor, season, number);
        episode.parent_id = Some(db::Media::season_id(anchor, season));
    }
    episodes.sort_by_key(|e| e.idx);
}

/// The most [`SEASONS`] holds, in episodes for a season and in seasons for a
/// series' season list.
const SEASONS_MAX_EPISODES: u64 = 20_000;

/// An answer [`SEASONS`] holds, by the request url it stands in for.
#[derive(Clone)]
enum Held {
    /// A season with its episodes.
    Season(Arc<sdks::tmdb::Season>),
    /// A series' season list, from its detail call.
    SeriesSeasons(Arc<SeriesSeasons>),
    /// The translations of some episodes of a season.
    EpisodeTranslations(Arc<sdks::tmdb::series::EpisodeTranslationsBatch>),
}

impl Held {
    fn weight(&self) -> usize {
        match self {
            Self::Season(season) => season
                .episodes
                .as_ref()
                .map_or(0, Vec::len),
            Self::SeriesSeasons(series) => series
                .seasons
                .len(),
            Self::EpisodeTranslations(batch) => batch
                .episodes
                .len(),
        }
    }
}

/// Seasons being refreshed, by request url. A series refresh, its tree and
/// each season's refresh read the series' season list; a season's refresh,
/// its episode listing and then each of its episodes read the same season
/// answer, one after the other and minutes apart in a long series. In the
/// shared response cache those answers were often gone by the time the next
/// reader asked: a full refresh walks the whole library once, and the cache's
/// TinyLFU admission turns most such one-off entries away, so every episode
/// fetched its season again in every language. Least recently used goes first
/// here, never the answer just fetched, and the cap is in episodes since that
/// is what a season weighs.
static SEASONS: std::sync::LazyLock<moka::sync::Cache<String, Held>> =
    std::sync::LazyLock::new(|| season_store(SEASONS_MAX_EPISODES));

fn season_store(max_episodes: u64) -> moka::sync::Cache<String, Held> {
    moka::sync::Cache::builder()
        .max_capacity(max_episodes)
        .weigher(|_, held: &Held| u32::try_from(held.weight() + 1).unwrap_or(u32::MAX))
        .eviction_policy(moka::policy::EvictionPolicy::lru())
        .time_to_live(Duration::from_secs(360))
        .build()
}

/// Drops every held season and season list, as clearing the server's caches
/// does.
pub fn clear_seasons() {
    SEASONS.invalidate_all();
}

/// `endpoint`'s season, from [`SEASONS`] while it holds it.
async fn fetch_season(
    client: &sdks::RestClient<sdks::BearerAuth>,
    endpoint: sdks::tmdb::SeasonEndpoint,
) -> Result<Arc<sdks::tmdb::Season>, sdks::ClientError> {
    let key = client
        .url(&endpoint)
        .to_string();
    if let Some(Held::Season(season)) = SEASONS.get(&key) {
        return Ok(season);
    }
    let season = client
        .execute_arc(endpoint)
        .await?;
    SEASONS.insert(key, Held::Season(Arc::clone(&season)));
    Ok(season)
}

/// Where [`SEASONS`] holds a series' season list: the url of the plain detail
/// call it stands in for.
fn series_seasons_key(
    client: &sdks::RestClient<sdks::BearerAuth>,
    tmdb_id: i64,
    language: Option<String>,
) -> String {
    client
        .url(&sdks::tmdb::SeriesEndpoint::new(tmdb_id, language))
        .to_string()
}

/// What a series' detail answer says about its seasons: TMDB's season list,
/// and the episode groups that may show them otherwise (see
/// [`SeasonSplit`]).
#[derive(Debug, Default)]
struct SeriesSeasons {
    seasons: Vec<sdks::tmdb::Season>,
    /// The ids of the series' episode groups named "Seasons".
    seasons_groups: Vec<String>,
}

impl From<&sdks::tmdb::Series> for SeriesSeasons {
    fn from(tv: &sdks::tmdb::Series) -> Self {
        Self {
            seasons: tv
                .seasons
                .clone(),
            seasons_groups: tv
                .episode_groups
                .iter()
                .flat_map(|groups| &groups.results)
                .filter(|g| {
                    g.name
                        .trim()
                        .eq_ignore_ascii_case("seasons")
                })
                .map(|g| {
                    g.id.clone()
                })
                .collect(),
        }
    }
}

/// Holds the season list of a full series detail answer, so the series tree
/// and the season refreshes that follow need no detail call of their own.
fn remember_series_seasons(
    client: &sdks::RestClient<sdks::BearerAuth>,
    tmdb_id: i64,
    language: Option<String>,
    tv: &sdks::tmdb::Series,
) {
    SEASONS.insert(
        series_seasons_key(client, tmdb_id, language),
        Held::SeriesSeasons(Arc::new(SeriesSeasons::from(tv))),
    );
}

/// The series' season list: the one its last detail call answered while
/// [`SEASONS`] holds it, otherwise from TMDB's plain details.
async fn series_seasons(
    client: &sdks::RestClient<sdks::BearerAuth>,
    tmdb_id: i64,
    language: Option<String>,
) -> Result<Arc<SeriesSeasons>, sdks::ClientError> {
    let key = series_seasons_key(client, tmdb_id, language.clone());
    if let Some(Held::SeriesSeasons(series)) = SEASONS.get(&key) {
        return Ok(series);
    }
    let tv = client
        .execute(
            sdks::tmdb::SeriesEndpoint::new(tmdb_id, language).with_episode_groups(),
        )
        .await?;
    let series = Arc::new(SeriesSeasons::from(&tv));
    SEASONS.insert(key, Held::SeriesSeasons(Arc::clone(&series)));
    Ok(series)
}

/// A season in the metadata language. TMDB answers an episode nobody
/// translated with a made-up name ("Folge 26") and an empty overview, so an
/// episode without an overview takes its name and overview from TMDB's
/// default-language answer. That answer has the real name even when nobody
/// wrote an overview yet, as for new episodes and specials. That is one more
/// call, cached, and only for a season with such an episode.
///
/// The season's own external ids come with it (`append_to_response`), so the
/// season's refresh, its episode listing and every episode share this one
/// call.
async fn localized_season(
    client: &sdks::RestClient<sdks::BearerAuth>,
    series_id: i64,
    season_number: i64,
    language: Option<String>,
) -> Result<Arc<sdks::tmdb::Season>> {
    let season = |language| {
        fetch_season(
            client,
            sdks::tmdb::SeasonEndpoint {
                series_id,
                season_number,
                language,
                append_to_response: Some(vec!["external_ids".to_string()]),
            },
        )
    };
    let has_language = language
        .as_deref()
        .is_some_and(|l| !l.is_empty());
    let localized = season(language).await?;
    let untranslated = |e: &sdks::tmdb::Episode| {
        e.overview
            .as_deref()
            .is_none_or(|o| {
                o.trim()
                    .is_empty()
            })
    };
    if !has_language
        || !localized
            .episodes
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(untranslated)
    {
        return Ok(localized);
    }
    let default = match season(None).await {
        Ok(default) => default,
        Err(e) => {
            debug!(series_id, season_number, error = %e, "default-language season failed");
            return Ok(localized);
        }
    };
    let mut merged = (*localized).clone();
    for episode in merged
        .episodes
        .iter_mut()
        .flatten()
        .filter(|e| untranslated(e))
    {
        if let Some(fallback) = default
            .episodes
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|d| d.episode_number == episode.episode_number)
        {
            episode.name = fallback
                .name
                .clone();
            episode.overview = fallback
                .overview
                .clone();
        }
    }
    Ok(Arc::new(merged))
}

/// A movie or series overview in the metadata language. When nobody
/// translated it, TMDB answers with an empty overview, so it falls back to the
/// same language written for another country (`pt-PT` for `pt-BR`), then to
/// the language's other code (`no` for `nb`), then to English, as an episode
/// does (see `localized_season`), then to the original language.
fn overview_or_fallback(
    overview: Option<String>,
    metadata_language: Option<&str>,
    original_language: &str,
    translations: Option<&sdks::tmdb::Translations>,
) -> Option<db::NonEmptyString> {
    let language = metadata_language
        .and_then(|l| {
            l.split(['-', '_'])
                .next()
        })
        .unwrap_or("en");
    let other_code = language
        .parse::<MetadataLanguage>()
        .ok()
        .and_then(|l| l.other_code());
    overview
        .and_then(|o| db::NonEmptyString::try_new(o).ok())
        .or_else(|| {
            let translations = translations?;
            [
                Some(language),
                other_code,
                Some("en"),
                Some(original_language),
            ]
            .into_iter()
            .flatten()
            .find_map(|l| translations.overview(l))
        })
}

/// Gives each episode of a season its own TVDB and IMDb id. TMDB's season
/// listing has none, and they are what pins an episode to the right video of
/// an addon that numbers the show differently (Cinemeta follows IMDb/TVDB):
/// see `match_episode_video`. Asked [`MAX_APPENDS`] episodes per call rather
/// than one call per episode, and cached for a day since they don't change.
/// A failed call leaves those episodes without, to be matched by title.
///
/// [`MAX_APPENDS`]: sdks::tmdb::series::MAX_APPENDS
async fn add_episode_external_ids(
    client: &sdks::RestClient<sdks::BearerAuth>,
    series_tmdb_id: i64,
    season_number: i64,
    episodes: &mut [db::Media],
) {
    let numbers: Vec<i64> = episodes
        .iter()
        .filter_map(|e| e.idx)
        .collect();
    let batches = futures::future::join_all(
        numbers
            .chunks(sdks::tmdb::series::MAX_APPENDS)
            .map(|chunk| {
                client.execute(
                    sdks::tmdb::series::EpisodeExternalIdsBatchEndpoint {
                        series_id: series_tmdb_id,
                        season_number,
                        episode_numbers: chunk.to_vec(),
                    }
                    .with_cache(Duration::from_secs(86400)),
                )
            }),
    )
    .await;
    for batch in batches {
        let batch = match batch {
            Ok(batch) => batch,
            Err(e) => {
                debug!(series_tmdb_id, season_number, error = %e, "episode external ids failed");
                continue;
            }
        };
        for episode in episodes.iter_mut() {
            let Some(ids) = episode
                .idx
                .and_then(|idx| batch.get(season_number, idx))
            else {
                continue;
            };
            episode
                .external_ids
                .tvdb = ids.tvdb_id;
            episode
                .external_ids
                .imdb = ids
                .imdb_id
                .clone()
                .and_then(|s| db::NonEmptyString::try_new(s).ok());
        }
    }
}

/// Cinemeta's episodes of `series`, by its IMDb id: TVDB's aired order,
/// which stream addons read episode ids in. `None` without an IMDb id or
/// when Cinemeta can't be reached; the episodes are then asked for by our
/// own numbers, as before.
async fn cinemeta_episodes(
    series: &db::Media,
    ctx: &AppContext,
) -> Option<Arc<sdks::cinemeta::SeriesEpisodes>> {
    let imdb_id = series
        .external_ids
        .imdb
        .as_deref()?
        .to_string();
    let client = sdks::cinemeta::client(
        &ctx.config
            .cinemeta_base_url,
    )
    .ok()?;
    match client
        .execute_arc(
            sdks::cinemeta::SeriesEpisodesEndpoint {
                imdb_id: imdb_id.clone(),
            }
            .with_cache(Duration::from_secs(6 * 3600)),
        )
        .await
    {
        Ok(episodes) => Some(episodes),
        Err(e) => {
            debug!(imdb_id, error = %e, "cinemeta episodes failed");
            None
        }
    }
}

/// Gives each episode the Stremio id stream addons know it by: the series'
/// IMDb id with the season and episode in TVDB's aired order, as Cinemeta
/// lists it. Ours are TMDB's, which can differ (PAW Patrol's S2E14 is their
/// S2E9), and asking by them gets another episode's streams. Found by TVDB
/// id, or for an episode TMDB has none for, by a title no other episode
/// shares, ignoring case. Only a distinctive title counts: until the real one
/// is known TMDB and Cinemeta both name a new episode "Episode 5", and the
/// only "Episode 5" Cinemeta lists can then be a special of season 0. Set even
/// when the numbers agree, so a stored one can't go stale.
fn add_stremio_ids(
    cinemeta: &sdks::cinemeta::SeriesEpisodes,
    series_imdb: &str,
    episodes: &mut [db::Media],
) {
    for episode in episodes.iter_mut() {
        let listed = match episode
            .external_ids
            .tvdb
        {
            Some(id) => cinemeta.by_tvdb_id(id),
            None if is_distinctive_title(&episode.title) => {
                cinemeta.by_name(&episode.title)
            }
            None => None,
        };
        let Some(listed) = listed else {
            continue;
        };
        episode
            .external_ids
            .custom_stremio_id = Some(format!(
            "{series_imdb}:{}:{}",
            listed.season, listed.episode
        ));
    }
}

// ---------------------------------------------------------------------------
// TMDB meta fetch
// ---------------------------------------------------------------------------

fn select_rating<'a, T, FCountry, FRating>(
    ratings: &'a [T],
    metadata_country: &str,
    country: FCountry,
    rating: FRating,
) -> Option<(String, String)>
where
    FCountry: Fn(&'a T) -> &'a str,
    FRating: Fn(&'a T) -> Option<&'a str>,
{
    let valid = |item: &'a T| {
        rating(item)
            .map(str::trim)
            .filter(|rating| !rating.is_empty())
            .map(|rating| (country(item).to_string(), rating.to_string()))
    };
    ratings
        .iter()
        .find(|item| {
            country(item).eq_ignore_ascii_case(metadata_country)
                && valid(item).is_some()
        })
        .and_then(valid)
        .or_else(|| {
            ratings
                .iter()
                .find(|item| {
                    country(item).eq_ignore_ascii_case("US") && valid(item).is_some()
                })
                .and_then(valid)
        })
        .or_else(|| {
            ratings
                .iter()
                .find_map(valid)
        })
}

fn tmdb_rating_label(country: &str, rating: &str) -> String {
    if country.eq_ignore_ascii_case("US") {
        rating.to_string()
    } else if country.eq_ignore_ascii_case("DE")
        && !rating
            .to_uppercase()
            .starts_with("FSK")
    {
        format!("FSK-{rating}")
    } else {
        rating.to_string()
    }
}

fn rating_age(label: &str, country: &str) -> Option<i32> {
    crate::localization::ratings::resolve_rating_age(Some(label), Some(country))
        .or_else(|| crate::localization::ratings::resolve_rating_age(Some(label), None))
}

/// A series' credits with the cast taken from `aggregate_credits`, so actors
/// who left before the latest season are kept. Each actor gets the character
/// they played in the most episodes. Falls back to `credits` when TMDB sent no
/// aggregate cast. The crew always comes from `credits`.
///
/// Only the `limit` actors in the most episodes are kept (`None` keeps all).
/// Long-running shows list hundreds of one-episode actors in
/// `aggregate_credits` (Friends has 701); those stay on their episodes as
/// guest stars.
fn series_credits(
    credits: Option<&sdks::tmdb::Credits>,
    aggregate: Option<&sdks::tmdb::AggregateCredits>,
    limit: Option<usize>,
) -> Option<sdks::tmdb::Credits> {
    let Some(aggregate) = aggregate.filter(|a| {
        !a.cast
            .is_empty()
    }) else {
        return credits.cloned();
    };
    let mut cast: Vec<&sdks::tmdb::AggregateCastMember> = aggregate
        .cast
        .iter()
        .collect();
    cast.sort_by_key(|m| (std::cmp::Reverse(m.total_episode_count), m.order));
    let cast = cast
        .into_iter()
        .take(limit.unwrap_or(usize::MAX))
        .enumerate()
        .map(|(i, m)| sdks::tmdb::CastMember {
            id: m.id,
            name: m
                .name
                .clone(),
            character: m
                .roles
                .iter()
                .max_by_key(|r| r.episode_count)
                .and_then(|r| {
                    r.character
                        .clone()
                })
                .filter(|c| !c.is_empty()),
            profile_path: m
                .profile_path
                .clone(),
            order: i as i32,
        })
        .collect();
    Some(sdks::tmdb::Credits {
        cast,
        crew: credits
            .map(|c| {
                c.crew
                    .clone()
            })
            .unwrap_or_default(),
    })
}

fn build_person_relations(
    left_media_id: uuid::Uuid,
    credits: &sdks::tmdb::Credits,
) -> Vec<(db::MediaRelation, db::Media)> {
    let mut relations = Vec::new();
    for (_i, member) in credits
        .cast
        .iter()
        .enumerate()
    {
        let name = &member.name;
        let person_id = common::stable_media_uuid(
            &db::MediaKind::Person,
            &member
                .id
                .to_string(),
        );
        let mut person = db::Media {
            id: person_id,
            title: name.clone(),
            kind: db::MediaKind::Person,
            external_ids: db::ExternalIds {
                tmdb: Some(member.id),
                ..Default::default()
            },
            ..Default::default()
        };
        if let Some(url) = tmdb_image(
            member
                .profile_path
                .as_deref(),
            db::ImageKind::Primary,
        ) {
            person.set_image(db::ImageKind::Primary, url);
        }
        relations.push((
            db::MediaRelation {
                left_media_id,
                right_media_id: person_id,
                weight: Some(member.order as i64),
                role: Some(db::RelationRole::Actor),
                character: member
                    .character
                    .clone(),
                ..Default::default()
            },
            person,
        ));
    }
    for (i, member) in credits
        .crew
        .iter()
        .enumerate()
    {
        let role = match member
            .job
            .as_str()
        {
            "Director" => Some(db::RelationRole::Director),
            "Writer" | "Screenplay" | "Teleplay" | "Author" => {
                Some(db::RelationRole::Writer)
            }
            "Producer" | "Executive Producer" | "Co-Producer" => {
                Some(db::RelationRole::Producer)
            }
            _ => None,
        };
        if let Some(role) = role {
            let name = &member.name;
            let person_id = common::stable_media_uuid(
                &db::MediaKind::Person,
                &member
                    .id
                    .to_string(),
            );
            let mut person = db::Media {
                id: person_id,
                title: name.clone(),
                kind: db::MediaKind::Person,
                external_ids: db::ExternalIds {
                    tmdb: Some(member.id),
                    ..Default::default()
                },
                ..Default::default()
            };
            if let Some(url) = tmdb_image(
                member
                    .profile_path
                    .as_deref(),
                db::ImageKind::Primary,
            ) {
                person.set_image(db::ImageKind::Primary, url);
            }
            relations.push((
                db::MediaRelation {
                    left_media_id,
                    right_media_id: person_id,
                    weight: Some(i as i64),
                    role: Some(role),
                    ..Default::default()
                },
                person,
            ));
        }
    }
    relations
}

/// An episode's credits from its season answer: the guest stars, and the
/// directors and writers (each person once per role). The season lists every
/// crew job; the rest (editors, producers, ...) would add rows nobody shows.
fn episode_credits(ep: &sdks::tmdb::Episode) -> sdks::tmdb::Credits {
    let mut seen = std::collections::HashSet::new();
    let crew = ep
        .crew
        .iter()
        .flatten()
        .filter(|c| {
            match c
                .job
                .as_str()
            {
                "Director" => seen.insert((c.id, "Director")),
                "Writer" | "Screenplay" | "Teleplay" => seen.insert((c.id, "Writer")),
                _ => false,
            }
        })
        .cloned()
        .collect();
    sdks::tmdb::Credits {
        cast: ep
            .guest_stars
            .clone()
            .unwrap_or_default(),
        crew,
    }
}

fn build_genre_relations(
    left_media_id: uuid::Uuid,
    genres: &[sdks::tmdb::Genre],
) -> Vec<(db::MediaRelation, db::Media)> {
    genres
        .iter()
        .map(|genre| {
            let name = &genre.name;
            let genre_id =
                common::stable_media_uuid(&db::MediaKind::Genre, &name.to_lowercase());
            (
                db::MediaRelation {
                    left_media_id,
                    right_media_id: genre_id,
                    ..Default::default()
                },
                db::Media {
                    id: genre_id,
                    title: name.clone(),
                    kind: db::MediaKind::Genre,
                    ..Default::default()
                },
            )
        })
        .collect()
}

fn build_studio_relations(
    left_media_id: uuid::Uuid,
    companies: &[sdks::tmdb::ProductionCompany],
) -> Vec<(db::MediaRelation, db::Media)> {
    companies
        .iter()
        .map(|company| {
            let name = &company.name;
            let studio_id =
                common::stable_media_uuid(&db::MediaKind::Studio, &name.to_lowercase());
            (
                db::MediaRelation {
                    left_media_id,
                    right_media_id: studio_id,
                    ..Default::default()
                },
                db::Media {
                    id: studio_id,
                    title: name.clone(),
                    kind: db::MediaKind::Studio,
                    ..Default::default()
                },
            )
        })
        .collect()
}

fn build_location_relations(
    left_media_id: uuid::Uuid,
    countries: &[sdks::tmdb::ProductionCountry],
) -> Vec<(db::MediaRelation, db::Media)> {
    countries
        .iter()
        .map(|country| {
            let name = &country.name;
            let country_id = common::stable_media_uuid(
                &db::MediaKind::Country,
                &name.to_lowercase(),
            );
            (
                db::MediaRelation {
                    left_media_id,
                    right_media_id: country_id,
                    ..Default::default()
                },
                db::Media {
                    id: country_id,
                    title: name.clone(),
                    kind: db::MediaKind::Country,
                    ..Default::default()
                },
            )
        })
        .collect()
}

/// The stored tmdb id 404s. That usually means TMDB merged the entry into
/// another one or deleted it. `/find` by IMDb or TVDB id still points at the
/// entry that is left, so look the id up again and fetch that one. The patch
/// carries the new tmdb id. Returns `None` if nothing else resolves, so
/// lower-priority meta addons can still fill the item.
async fn fetch_tmdb_meta_by_other_ids(
    media: &db::Media,
    ctx: &AppContext,
    config: &crate::api::ServerConfiguration,
) -> Result<Option<db::Media>> {
    let is_tv = match media.kind {
        db::MediaKind::Movie => false,
        db::MediaKind::Series => true,
        _ => return Ok(None),
    };
    let client = tmdb_client(
        config.get_tmdb_key(),
        &ctx.config
            .tmdb_base_url,
    )?;
    let ids = &media.external_ids;
    let keys = [
        ids.imdb
            .clone()
            .map(|imdb| (imdb.into(), "imdb_id")),
        ids.tvdb
            .map(|tvdb| (tvdb.to_string(), "tvdb_id")),
    ];
    for (external_id, external_source) in keys
        .into_iter()
        .flatten()
    {
        let found = MediaResolveService::find_tmdb_id_by(
            external_id,
            external_source,
            is_tv,
            &client,
        )
        .await
        .ok()
        .flatten();
        let Some(tmdb_id) = found.filter(|id| Some(*id) != ids.tmdb) else {
            continue;
        };
        debug!(
            old = ?ids.tmdb,
            new = tmdb_id,
            title = %media.title,
            "stored tmdb id is gone, re-resolved by {external_source}"
        );
        let mut moved = media.clone();
        moved
            .external_ids
            .tmdb = Some(tmdb_id);
        return match fetch_tmdb_meta(&moved, ctx, config).await {
            Err(e) if is_404(&e) => Ok(None),
            other => other,
        };
    }
    Ok(None)
}

fn is_404(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<ClientError>(),
        Some(ClientError::Http { status: 404, .. })
    )
}

/// Extract unique provider names from a watch/providers response for the given
/// country (falls back to "US", then to the first available country). Returns
/// tags of the form `"provider:Name"` covering flatrate, rent, and buy entries.
fn watch_provider_tags(
    resp: Option<&sdks::tmdb::WatchProvidersResponse>,
    country: &str,
) -> Vec<String> {
    let Some(resp) = resp else { return vec![] };

    let pick = resp
        .results
        .get(&country.to_uppercase())
        .or_else(|| {
            resp.results
                .get("US")
        })
        .or_else(|| {
            resp.results
                .values()
                .next()
        });

    let Some(entry) = pick else { return vec![] };

    let mut names: Vec<String> = entry
        .flatrate
        .iter()
        .chain(
            entry
                .rent
                .iter(),
        )
        .chain(
            entry
                .buy
                .iter(),
        )
        .map(|p| {
            p.provider_name
                .clone()
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .map(|n| format!("provider:{}", n))
        .collect()
}

/// Image languages to request alongside the configured metadata language so
/// `best_logo`/`best_thumb` (which look for English-tagged title-card art)
/// can find a match even when the server's preferred language isn't English.
/// Without `include_image_language`, TMDB restricts `images.backdrops`/
/// `logos` to the request's `language` plus untagged entries, so an "en"
/// entry never comes back unless the configured language already is "en".
/// Videos are requested in the same languages, for the same reason.
fn thumb_and_logo_languages(preferred_language: Option<&str>) -> String {
    let mut langs = vec!["en", "null"];
    if let Some(primary) = preferred_language.and_then(|l| {
        l.split('-')
            .next()
    }) && !primary.is_empty()
        && !langs.contains(&primary)
    {
        langs.insert(0, primary);
    }
    langs.join(",")
}

/// At most this many TMDB trailers per item; the rest are mostly the same
/// trailer in other cuts or languages.
const MAX_TMDB_TRAILERS: usize = 5;

/// The YouTube trailers of a movie or series, best first. `None` when TMDB
/// sent no videos, so the trailers other addons found are kept.
fn tmdb_trailers(
    videos: Option<&sdks::tmdb::Videos>,
    preferred_language: Option<&str>,
) -> Option<Vec<db::Trailer>> {
    let language = preferred_language.and_then(|l| {
        l.split('-')
            .next()
    });
    Some(
        videos?
            .youtube_trailers(language)
            .into_iter()
            .take(MAX_TMDB_TRAILERS)
            .map(|v| db::Trailer {
                source: db::TrailerSource::Youtube(
                    v.key
                        .clone(),
                ),
                name: v
                    .name
                    .clone(),
            })
            .collect(),
    )
}

async fn fetch_tmdb_meta(
    media: &db::Media,
    ctx: &AppContext,
    config: &crate::api::ServerConfiguration,
) -> Result<Option<db::Media>> {
    let metadata_country = config
        .metadata_country_code
        .as_deref()
        .map(db::normalize_country_alpha2)
        .unwrap_or_else(|| "US".to_string());

    let ids = &media.external_ids;

    let client = tmdb_client(
        config.get_tmdb_key(),
        &ctx.config
            .tmdb_base_url,
    )?;

    match media.kind {
        db::MediaKind::Movie => {
            // `resolve_external_ids` (called at the top of
            // `refresh_meta`, before any addon runs) already resolves a
            // tmdb id from whatever else is known, if one is resolvable at
            // all — nothing left to discover here.
            let tmdb_movie_id: Option<i64> = ids.tmdb;

            if let Some(tmdb_id) = tmdb_movie_id {
                let langs = translation_languages(ctx, config).await;
                let endpoint = sdks::tmdb::MovieEndpoint::new(
                    tmdb_id,
                    config
                        .preferred_metadata_language
                        .clone(),
                )
                .with_image_languages(with_translation_image_languages(
                    thumb_and_logo_languages(
                        config
                            .preferred_metadata_language
                            .as_deref(),
                    ),
                    &langs,
                ))
                .with_videos(thumb_and_logo_languages(
                    config
                        .preferred_metadata_language
                        .as_deref(),
                ))
                .with_translations();
                let movie_details = client
                    .execute(endpoint.with_cache(Duration::from_secs(360)))
                    .await?;
                let external_ids = db::ExternalIds {
                    tmdb: Some(movie_details.id),
                    imdb: movie_details
                        .imdb_id
                        .as_deref()
                        .and_then(|s| db::NonEmptyString::try_new(s.to_string()).ok())
                        .or_else(|| {
                            ids.imdb
                                .clone()
                        }),
                    tvdb: ids.tvdb,
                    ..Default::default()
                };
                let logo = movie_details
                    .images
                    .as_ref()
                    .and_then(|i| i.best_logo())
                    .and_then(|p| tmdb_image(Some(p), db::ImageKind::Logo));
                let thumb = movie_details
                    .images
                    .as_ref()
                    .and_then(|i| i.best_thumb())
                    .and_then(|p| tmdb_image(Some(p), db::ImageKind::Thumb));
                let rating = movie_details
                    .release_dates
                    .as_ref()
                    .and_then(|release_dates| {
                        let releases = release_dates
                            .results
                            .iter()
                            .flat_map(|country| {
                                country
                                    .release_dates
                                    .iter()
                                    .map(|release| {
                                        (
                                            country
                                                .iso_3166_1
                                                .as_str(),
                                            release
                                                .certification
                                                .as_deref(),
                                        )
                                    })
                            })
                            .collect::<Vec<_>>();
                        select_rating(
                            &releases,
                            &metadata_country,
                            |(country, _)| country,
                            |(_, certification)| *certification,
                        )
                    });
                let (certification, certification_age) = rating
                    .map(|(country, rating)| {
                        let label = tmdb_rating_label(&country, &rating);
                        let age = rating_age(&label, &country);
                        (Some(label), age)
                    })
                    .unwrap_or((None, None));
                let digital_released_at = movie_details
                    .release_dates
                    .as_ref()
                    .and_then(|rd| {
                        rd.results
                            .iter()
                            .flat_map(|country| {
                                country
                                    .release_dates
                                    .iter()
                            })
                            .filter(|e| e.release_type >= 4)
                            .filter_map(|e| e.release_date)
                            .min()
                    })
                    .map(|dt| dt.naive_utc());
                let external_ratings = db::ExternalRatings {
                    tmdb: movie_details
                        .vote_average
                        .map(|score| db::Rating {
                            score,
                            vote_count: movie_details
                                .vote_count
                                .map(|v| v as u32),
                        }),
                    ..Default::default()
                };
                let mut patch = db::Media {
                    title: movie_details.title,
                    description: overview_or_fallback(
                        movie_details.overview,
                        config
                            .preferred_metadata_language
                            .as_deref(),
                        &movie_details.original_language,
                        movie_details
                            .translations
                            .as_ref(),
                    ),
                    released_at: movie_details
                        .release_date
                        .and_then(|d| d.and_hms_opt(0, 0, 0)),
                    digital_released_at,
                    runtime: movie_details
                        .runtime
                        .map(|r| r * 60),
                    rating_audience: external_ratings.audience_rating(),
                    external_ratings: Some(external_ratings),
                    certification,
                    certification_age,
                    external_ids: external_ids,
                    original_language: Some(
                        movie_details
                            .original_language
                            .clone(),
                    ),
                    trailers: tmdb_trailers(
                        movie_details
                            .videos
                            .as_ref(),
                        config
                            .preferred_metadata_language
                            .as_deref(),
                    ),
                    ..Default::default()
                };
                if let Some(url) = tmdb_image(
                    movie_details
                        .poster_path
                        .as_deref(),
                    db::ImageKind::Primary,
                ) {
                    patch.set_image(db::ImageKind::Primary, url);
                }
                if let Some(url) = tmdb_image(
                    movie_details
                        .backdrop_path
                        .as_deref(),
                    db::ImageKind::Backdrop,
                ) {
                    patch.set_image(db::ImageKind::Backdrop, url);
                }
                if let Some(url) = logo {
                    patch.set_image(db::ImageKind::Logo, url);
                }
                if let Some(url) = thumb {
                    patch.set_image(db::ImageKind::Thumb, url);
                }
                patch.translations = translated_texts(
                    movie_details
                        .translations
                        .as_ref(),
                    movie_details
                        .images
                        .as_ref(),
                    &langs,
                    &movie_details.original_language,
                    movie_details
                        .original_title
                        .as_deref(),
                );
                let mut relations = vec![];
                if let Some(genres) = &movie_details.genres {
                    relations.extend(build_genre_relations(media.id, genres));
                    attach_genre_translations(
                        &mut relations,
                        genres,
                        sdks::tmdb::GenreListKind::Movie,
                        &langs,
                        &client,
                    )
                    .await;
                }
                if let Some(credits) = &movie_details.credits {
                    relations.extend(build_person_relations(media.id, credits));
                }
                if let Some(companies) = &movie_details.production_companies {
                    relations.extend(build_studio_relations(media.id, companies));
                }
                if let Some(countries) = &movie_details.production_countries {
                    relations.extend(build_location_relations(media.id, countries));
                }
                if !relations.is_empty() {
                    patch.relations = Some(relations);
                }
                let providers = client
                    .execute(
                        sdks::tmdb::MovieWatchProvidersEndpoint { movie_id: tmdb_id }
                            .with_cache(Duration::from_secs(86400)),
                    )
                    .await
                    .ok();
                patch.tags = watch_provider_tags(providers.as_ref(), &metadata_country);
                return Ok(Some(patch));
            }
        }
        db::MediaKind::Series => {
            // `resolve_external_ids` (called at the top of
            // `refresh_meta`, before any addon runs) already resolves a
            // tmdb id from whatever else is known, if one is resolvable at
            // all — nothing left to discover here.
            let tmdb_series_id: Option<i64> = ids.tmdb;

            if let Some(tmdb_id) = tmdb_series_id {
                let langs = translation_languages(ctx, config).await;
                let endpoint = sdks::tmdb::SeriesEndpoint::new(
                    tmdb_id,
                    config
                        .preferred_metadata_language
                        .clone(),
                )
                .with_image_languages(with_translation_image_languages(
                    thumb_and_logo_languages(
                        config
                            .preferred_metadata_language
                            .as_deref(),
                    ),
                    &langs,
                ))
                .with_videos(thumb_and_logo_languages(
                    config
                        .preferred_metadata_language
                        .as_deref(),
                ))
                .with_translations()
                .with_aggregate_credits()
                .with_episode_groups();
                let tv_details = client
                    .execute(endpoint.with_cache(Duration::from_secs(360)))
                    .await?;
                // The series tree and the season refreshes that follow read
                // the season list from this answer, not from another call.
                remember_series_seasons(
                    &client,
                    tmdb_id,
                    config
                        .preferred_metadata_language
                        .clone(),
                    &tv_details,
                );
                let tmdb_ext = tv_details
                    .external_ids
                    .as_ref();
                let external_ids = db::ExternalIds {
                    tmdb: Some(tv_details.id),
                    imdb: tmdb_ext
                        .and_then(|e| {
                            e.imdb_id
                                .as_deref()
                        })
                        .and_then(|s| db::NonEmptyString::try_new(s.to_string()).ok()),
                    tvdb: tmdb_ext.and_then(|e| e.tvdb_id),
                    ..Default::default()
                };
                let country = tv_details
                    .origin_country
                    .into_iter()
                    .next();
                let logo = tv_details
                    .images
                    .as_ref()
                    .and_then(|i| i.best_logo())
                    .and_then(|p| tmdb_image(Some(p), db::ImageKind::Logo));
                let thumb = tv_details
                    .images
                    .as_ref()
                    .and_then(|i| i.best_thumb())
                    .and_then(|p| tmdb_image(Some(p), db::ImageKind::Thumb));
                let rating = tv_details
                    .content_ratings
                    .as_ref()
                    .and_then(|content_ratings| {
                        select_rating(
                            &content_ratings.results,
                            &metadata_country,
                            |rating| {
                                rating
                                    .iso_3166_1
                                    .as_str()
                            },
                            |rating| {
                                rating
                                    .rating
                                    .as_deref()
                            },
                        )
                    });
                let (certification, certification_age) = rating
                    .map(|(country, rating)| {
                        let label = tmdb_rating_label(&country, &rating);
                        let age = rating_age(&label, &country);
                        (Some(label), age)
                    })
                    .unwrap_or((None, None));
                let external_ratings = db::ExternalRatings {
                    tmdb: tv_details
                        .vote_average
                        .map(|score| db::Rating {
                            score,
                            vote_count: Some(tv_details.vote_count as u32),
                        }),
                    ..Default::default()
                };
                let tmdb_status = tv_details
                    .status
                    .as_ref();
                let status = match tmdb_status {
                    Some(sdks::tmdb::Status::Ended | sdks::tmdb::Status::Canceled) => {
                        Some(db::MediaStatus::Ended)
                    }
                    Some(
                        sdks::tmdb::Status::ReturningSeries | sdks::tmdb::Status::Pilot,
                    ) => Some(db::MediaStatus::Continuing),
                    Some(
                        sdks::tmdb::Status::InProduction
                        | sdks::tmdb::Status::Planned
                        | sdks::tmdb::Status::PostProduction,
                    ) => Some(db::MediaStatus::Unreleased),
                    _ => None,
                };
                let end_date = if matches!(
                    tmdb_status,
                    Some(sdks::tmdb::Status::Ended | sdks::tmdb::Status::Canceled)
                ) {
                    tv_details
                        .last_air_date
                        .as_deref()
                        .and_then(|s| {
                            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
                        })
                        .and_then(|d| d.and_hms_opt(0, 0, 0))
                } else {
                    None
                };
                let mut patch = db::Media {
                    title: tv_details.name,
                    description: overview_or_fallback(
                        tv_details.overview,
                        config
                            .preferred_metadata_language
                            .as_deref(),
                        &tv_details.original_language,
                        tv_details
                            .translations
                            .as_ref(),
                    ),
                    released_at: tv_details
                        .first_air_date
                        .and_then(|d| d.and_hms_opt(0, 0, 0)),
                    rating_audience: external_ratings.audience_rating(),
                    external_ratings: Some(external_ratings),
                    certification,
                    certification_age,
                    country,
                    external_ids: external_ids,
                    original_language: Some(
                        tv_details
                            .original_language
                            .clone(),
                    ),
                    status,
                    end_date,
                    trailers: tmdb_trailers(
                        tv_details
                            .videos
                            .as_ref(),
                        config
                            .preferred_metadata_language
                            .as_deref(),
                    ),
                    ..Default::default()
                };
                if let Some(url) = tmdb_image(
                    tv_details
                        .poster_path
                        .as_deref(),
                    db::ImageKind::Primary,
                ) {
                    patch.set_image(db::ImageKind::Primary, url);
                }
                if let Some(url) = tmdb_image(
                    tv_details
                        .backdrop_path
                        .as_deref(),
                    db::ImageKind::Backdrop,
                ) {
                    patch.set_image(db::ImageKind::Backdrop, url);
                }
                if let Some(url) = logo {
                    patch.set_image(db::ImageKind::Logo, url);
                }
                if let Some(url) = thumb {
                    patch.set_image(db::ImageKind::Thumb, url);
                }
                patch.translations = translated_texts(
                    tv_details
                        .translations
                        .as_ref(),
                    tv_details
                        .images
                        .as_ref(),
                    &langs,
                    &tv_details.original_language,
                    Some(&tv_details.original_name),
                );
                let mut relations = vec![];
                if let Some(genres) = &tv_details.genres {
                    relations.extend(build_genre_relations(media.id, genres));
                    attach_genre_translations(
                        &mut relations,
                        genres,
                        sdks::tmdb::GenreListKind::Tv,
                        &langs,
                        &client,
                    )
                    .await;
                }
                if let Some(credits) = series_credits(
                    tv_details
                        .credits
                        .as_ref(),
                    tv_details
                        .aggregate_credits
                        .as_ref(),
                    config.series_cast_limit(),
                ) {
                    relations.extend(build_person_relations(media.id, &credits));
                }
                if let Some(companies) = &tv_details.production_companies {
                    relations.extend(build_studio_relations(media.id, companies));
                }
                if let Some(countries) = &tv_details.production_countries {
                    relations.extend(build_location_relations(media.id, countries));
                }
                if let Some(creators) = &tv_details.created_by {
                    for (i, creator) in creators
                        .iter()
                        .enumerate()
                    {
                        let name = &creator.name;
                        let tmdb_id = creator.id as i64;
                        let person_id = common::stable_media_uuid(
                            &db::MediaKind::Person,
                            &tmdb_id.to_string(),
                        );
                        let mut creator_media = db::Media {
                            id: person_id,
                            title: name.clone(),
                            kind: db::MediaKind::Person,
                            external_ids: db::ExternalIds {
                                tmdb: Some(tmdb_id),
                                ..Default::default()
                            },
                            ..Default::default()
                        };
                        if let Some(url) = tmdb_image(
                            creator
                                .profile_path
                                .as_deref(),
                            db::ImageKind::Primary,
                        ) {
                            creator_media.set_image(db::ImageKind::Primary, url);
                        }
                        relations.push((
                            db::MediaRelation {
                                left_media_id: media.id,
                                right_media_id: person_id,
                                weight: Some(i as i64),
                                role: Some(db::RelationRole::Creator),
                                ..Default::default()
                            },
                            creator_media,
                        ));
                    }
                }
                if !relations.is_empty() {
                    patch.relations = Some(relations);
                }
                let providers = client
                    .execute(
                        sdks::tmdb::TvWatchProvidersEndpoint { series_id: tmdb_id }
                            .with_cache(Duration::from_secs(86400)),
                    )
                    .await
                    .ok();
                patch.tags = watch_provider_tags(providers.as_ref(), &metadata_country);
                return Ok(Some(patch));
            }
        }
        db::MediaKind::Episode => {
            let series_tmdb_id =
                MediaResolveService::stored_series_tmdb_id(media, ctx).await?;
            // TMDB knows the episode by its own numbers, wherever it is shown.
            if let (Some(tmdb_id), Some((s_n, e_n))) =
                (series_tmdb_id, media.tmdb_numbers())
            {
                // Use the SeasonEndpoint (already cached from get_tree) instead of
                // a separate per-episode EpisodeEndpoint call.
                // Borrow the cached season rather than taking it by value: this runs
                // once per episode, and copying every episode's overview/credits/
                // guest stars just to read one of them is quadratic per season.
                let season = localized_season(
                    &client,
                    tmdb_id,
                    s_n,
                    config
                        .preferred_metadata_language
                        .clone(),
                )
                .await?;
                let Some(ep) = season
                    .episodes
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .find(|e| e.episode_number == e_n)
                else {
                    return Ok(None);
                };
                let mut patch = db::Media {
                    parent_idx: media.parent_idx,
                    idx: media.idx,
                    ..db::Media::from(ep)
                };
                let credits = episode_credits(ep);
                if !credits
                    .cast
                    .is_empty()
                    || !credits
                        .crew
                        .is_empty()
                {
                    patch.relations = Some(build_person_relations(media.id, &credits));
                }
                patch.translations =
                    episode_translations(&client, tmdb_id, &season, ep, ctx, config)
                        .await;
                return Ok(Some(patch));
            }
        }
        db::MediaKind::Season => {
            return fetch_tmdb_season_meta(media, ctx, &client, config).await;
        }
        db::MediaKind::Person => {
            let tmdb_id = if let Some(id) = media
                .external_ids
                .tmdb
            {
                id
            } else {
                // No stored TMDB ID — search by name to resolve it.
                let resp = client
                    .execute(sdks::tmdb::PersonSearchEndpoint {
                        query: media
                            .title
                            .clone(),
                    })
                    .await?;
                let Some(hit) = resp
                    .results
                    .into_iter()
                    .next()
                else {
                    return Ok(None);
                };
                hit.id
            };
            let details = client
                .execute(
                    sdks::tmdb::PersonDetailsEndpoint { person_id: tmdb_id }
                        .with_cache(Duration::from_secs(86400)),
                )
                .await?;
            let released_at = details
                .birthday
                .as_deref()
                .and_then(|b| {
                    chrono::NaiveDate::parse_from_str(b, "%Y-%m-%d")
                        .ok()
                        .and_then(|d| d.and_hms_opt(0, 0, 0))
                });
            let mut patch = db::Media {
                description: details
                    .biography
                    .and_then(|b| db::NonEmptyString::try_new(b).ok()),
                released_at,
                country: details
                    .place_of_birth
                    .filter(|p| !p.is_empty()),
                external_ids: db::ExternalIds {
                    tmdb: Some(tmdb_id),
                    imdb: details
                        .imdb_id
                        .and_then(|s| db::NonEmptyString::try_new(s).ok()),
                    ..Default::default()
                },
                ..Default::default()
            };
            if let Some(url) = tmdb_image(
                details
                    .profile_path
                    .as_deref(),
                db::ImageKind::Primary,
            ) {
                patch.set_image(db::ImageKind::Primary, url);
            }
            return Ok(Some(patch));
        }
        _ => {}
    }

    Ok(None)
}

async fn fetch_tmdb_season_meta(
    media: &db::Media,
    ctx: &AppContext,
    client: &sdks::RestClient<sdks::BearerAuth>,
    config: &crate::api::ServerConfiguration,
) -> Result<Option<db::Media>> {
    let series_tmdb_id = MediaResolveService::stored_series_tmdb_id(media, ctx).await?;

    let (Some(tmdb_id), Some(shown_idx)) = (series_tmdb_id, media.idx) else {
        return Ok(None);
    };
    let language = config
        .preferred_metadata_language
        .clone();
    let series = series_seasons(client, tmdb_id, language.clone()).await?;
    // A season shown in another place than TMDB's (see `SeasonSplit`) takes
    // its TMDB season's metadata, or, cut out of one, what fits a part.
    let split = season_split(client, &series).await?;
    let part = split
        .as_ref()
        .and_then(|split| split.season(shown_idx));
    let (season_idx, whole) = split
        .as_ref()
        .and_then(|split| split.tmdb_season(shown_idx))
        .unwrap_or((shown_idx, true));
    let langs = translation_languages(ctx, config).await;
    // Independent requests run concurrently, so one season costs one round trip.
    let (season_ids, in_languages) = futures::join!(
        // The season call its episodes read too, which carries the ids.
        localized_season(client, tmdb_id, season_idx, language),
        futures::future::join_all(
            langs
                .iter()
                .map(|lang| async move {
                    (
                        lang,
                        season_in_language(client, tmdb_id, season_idx, lang).await,
                    )
                })
        ),
    );
    let season_data = series
        .seasons
        .iter()
        .find(|s| s.season_number == season_idx);
    let Some(season) = season_data else {
        return Ok(None);
    };
    // Everything the series tree gives the season (see `From<&Season>`): a
    // full refresh clears whatever this answer leaves out. Except the title,
    // which the tree already set and this answer should not overwrite.
    let mut patch = db::Media {
        title: String::new(),
        idx: Some(shown_idx),
        ..db::Media::from(season)
    };
    match season_ids {
        // A part of a TMDB season shows that season's poster, and the day its
        // first episode aired. TMDB's text and ids belong to the whole season.
        Ok(localized) if !whole => {
            let aired = part
                .and_then(<[_]>::first)
                .and_then(|&(_, first)| {
                    localized
                        .episodes
                        .as_deref()?
                        .iter()
                        .find(|e| e.episode_number == first)?
                        .air_date
                })
                .and_then(|d| d.and_hms_opt(0, 0, 0));
            patch.description = None;
            patch.external_ids = db::ExternalIds::default();
            patch.released_at = aired;
            patch.digital_released_at = aired;
        }
        Ok(localized) => patch
            .external_ids
            .merge(
                &tmdb_external_ids(
                    season.id,
                    localized
                        .external_ids
                        .as_ref(),
                ),
                true,
            ),
        Err(error) => {
            warn!(%error, series_id = tmdb_id, season = season_idx, "TMDB season external IDs unavailable");
            if !whole {
                return Ok(None);
            }
        }
    }
    let server_poster = season
        .poster_path
        .clone();
    for (lang, season) in in_languages {
        if let Some(season) = season {
            let primary_image = season
                .poster_path
                .as_deref()
                .filter(|p| Some(*p) != server_poster.as_deref())
                .and_then(|p| tmdb_image(Some(p), db::ImageKind::Primary));
            patch
                .translations
                .push(db::TranslatedText {
                    language: lang.clone(),
                    title: renumbered_season_name(&season.name, season_idx, shown_idx),
                    description: season
                        .overview
                        .clone()
                        .filter(|_| whole),
                    primary_image,
                });
        }
    }
    Ok(Some(patch))
}

/// TMDB's name for season `from` in some language, for the season shown as
/// `to`: "Staffel 1" becomes "Staffel 2". A name that doesn't end in its
/// number ("Shibuya Incident") can't be renumbered and is left out.
fn renumbered_season_name(name: &str, from: i64, to: i64) -> Option<String> {
    if from == to {
        return Some(name.to_string());
    }
    let prefix = name.strip_suffix(&from.to_string())?;
    prefix
        .ends_with(char::is_whitespace)
        .then(|| format!("{prefix}{to}"))
}

// ---------------------------------------------------------------------------
// TMDB person search
// ---------------------------------------------------------------------------

async fn search_tmdb_person(
    query: &str,
    limit: usize,
    ctx: &AppContext,
) -> Result<Vec<db::Media>> {
    let config = crate::db::Settings::get_config(&ctx.db).await?;
    let client = tmdb_client(
        config.get_tmdb_key(),
        &ctx.config
            .tmdb_base_url,
    )?;

    let resp = match client
        .execute(sdks::tmdb::PersonSearchEndpoint {
            query: query.to_string(),
        })
        .await
    {
        Ok(r) => r,
        // TMDB occasionally returns a non-JSON body (HTML rate-limit/CDN page) with
        // status 200 for person searches. Treat as zero results rather than surfacing
        // a spurious WARN on every general search that includes the Person type.
        Err(ClientError::Json { ref source, .. }) => {
            debug!(error = %source, query, "tmdb person search returned non-JSON body");
            return Ok(vec![]);
        }
        Err(e) => return Err(e.into()),
    };

    let media = resp
        .results
        .into_iter()
        .take(limit)
        .map(|p| {
            let id = common::stable_media_uuid(
                &db::MediaKind::Person,
                &p.id
                    .to_string(),
            );
            let profile_url = p
                .profile_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!("{}{}", "https://image.tmdb.org/t/p/original", s));
            let mut media = db::Media {
                id,
                title: p.name,
                kind: db::MediaKind::Person,
                external_ids: db::ExternalIds {
                    tmdb: Some(p.id),
                    ..Default::default()
                },
                ..Default::default()
            };
            if let Some(url) = profile_url {
                media.set_image(db::ImageKind::Primary, url);
            }
            media
        })
        .collect();

    Ok(media)
}

async fn search_tmdb_movie(
    query: &str,
    limit: usize,
    ctx: &AppContext,
) -> Result<Vec<db::Media>> {
    let config = crate::db::Settings::get_config(&ctx.db).await?;
    let client = tmdb_client(
        config.get_tmdb_key(),
        &ctx.config
            .tmdb_base_url,
    )?;
    let resp = client
        .execute(sdks::tmdb::SearchMovieEndpoint {
            query: query.to_string(),
            year: None,
            language: config
                .preferred_metadata_language
                .clone(),
        })
        .await?;
    Ok(resp
        .results
        .into_iter()
        .take(limit)
        .map(movie_result_to_stub)
        .collect())
}

async fn search_tmdb_series(
    query: &str,
    limit: usize,
    ctx: &AppContext,
) -> Result<Vec<db::Media>> {
    let config = crate::db::Settings::get_config(&ctx.db).await?;
    let client = tmdb_client(
        config.get_tmdb_key(),
        &ctx.config
            .tmdb_base_url,
    )?;
    let resp = client
        .execute(sdks::tmdb::SearchTvEndpoint {
            query: query.to_string(),
            language: config
                .preferred_metadata_language
                .clone(),
        })
        .await?;
    Ok(resp
        .results
        .into_iter()
        .take(limit)
        .map(series_result_to_stub)
        .collect())
}

/// Titles of a movie/series search's results in `language`, keyed by stub
/// id. Where TMDB has no translation it returns the original title; those
/// are left out so the server-language title is shown instead, unless
/// `language` is the original language.
async fn search_tmdb_titles_in(
    kind: &db::MediaKind,
    query: &str,
    ctx: &AppContext,
    language: &MetadataLanguage,
) -> Result<HashMap<Uuid, String>> {
    let config = crate::db::Settings::get_config(&ctx.db).await?;
    let client = tmdb_client(
        config.get_tmdb_key(),
        &ctx.config
            .tmdb_base_url,
    )?;
    let param = Some(sdks::tmdb::language_param(language));
    let results: Vec<(i64, String, Option<String>, Option<String>)> = match kind {
        db::MediaKind::Movie => client
            .execute(sdks::tmdb::SearchMovieEndpoint {
                query: query.to_string(),
                year: None,
                language: param,
            })
            .await?
            .results
            .into_iter()
            .map(|m| (m.id, m.title, m.original_title, m.original_language))
            .collect(),
        db::MediaKind::Series => client
            .execute(sdks::tmdb::SearchTvEndpoint {
                query: query.to_string(),
                language: param,
            })
            .await?
            .results
            .into_iter()
            .map(|s| (s.id, s.name, s.original_name, s.original_language))
            .collect(),
        _ => return Ok(HashMap::new()),
    };
    Ok(results
        .into_iter()
        .filter(|(_, title, original, original_language)| {
            !title
                .trim()
                .is_empty()
                && (original.as_deref() != Some(title.as_str())
                    || original_language
                        .as_deref()
                        .is_some_and(|l| l.eq_ignore_ascii_case(language.base())))
        })
        .map(|(id, title, _, _)| {
            (
                common::stable_media_uuid(kind, &format!("tmdb:{id}")),
                title,
            )
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Translations for users reading in other languages
// ---------------------------------------------------------------------------

/// Store key for the cached active-language set; cleared when a user's
/// metadata language or the server configuration changes.
pub(crate) const TRANSLATION_LANGUAGES_CACHE_KEY: &str = "tmdb:translation_languages";

/// Languages to fetch translations in. Cached briefly so a refresh batch
/// reads the users table once rather than once per item.
async fn translation_languages(
    ctx: &AppContext,
    config: &crate::api::ServerConfiguration,
) -> Arc<BTreeSet<MetadataLanguage>> {
    const KEY: &str = TRANSLATION_LANGUAGES_CACHE_KEY;
    if let Some(langs) = ctx
        .store
        .get::<BTreeSet<MetadataLanguage>>(KEY)
    {
        return langs;
    }
    let langs = db::active_metadata_languages(
        &ctx.db,
        config
            .preferred_metadata_language
            .as_deref(),
    )
    .await
    .unwrap_or_else(|e| {
        warn!(error = %e, "failed to load active metadata languages");
        BTreeSet::new()
    });
    ctx.store
        .save(KEY, langs.clone(), Duration::from_secs(60));
    Arc::new(langs)
}

/// `include_image_language` for a detail call: `base` plus every active
/// language, so posters in those languages come back.
fn with_translation_image_languages(
    base: String,
    langs: &BTreeSet<MetadataLanguage>,
) -> String {
    let mut out: Vec<&str> = base
        .split(',')
        .collect();
    for lang in langs {
        if !out.contains(&lang.base()) {
            out.insert(out.len() - 1, lang.base());
        }
    }
    out.join(",")
}

/// Best-voted poster tagged with `language`'s base language.
fn poster_in_language(
    images: Option<&sdks::tmdb::Images>,
    language: &MetadataLanguage,
) -> Option<String> {
    let poster = images?
        .posters
        .iter()
        .filter(|p| {
            p.iso_639_1
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case(language.base()))
        })
        .max_by(|a, b| {
            a.vote_average
                .unwrap_or_default()
                .total_cmp(
                    &b.vote_average
                        .unwrap_or_default(),
                )
                .then(
                    a.vote_count
                        .cmp(&b.vote_count),
                )
        })?;
    tmdb_image(Some(&poster.file_path), db::ImageKind::Primary)
}

/// TMDB leaves a translation's title empty when it equals the original
/// title, so a reader of the original language gets `original_title`.
fn translated_texts(
    translations: Option<&sdks::tmdb::Translations>,
    images: Option<&sdks::tmdb::Images>,
    langs: &BTreeSet<MetadataLanguage>,
    original_language: &str,
    original_title: Option<&str>,
) -> Vec<db::TranslatedText> {
    langs
        .iter()
        .filter_map(|lang| {
            let (title, description) = translations
                .map(|t| t.text_for(lang))
                .unwrap_or_default();
            let title = title.or_else(|| {
                lang.base()
                    .eq_ignore_ascii_case(original_language)
                    .then(|| original_title.map(str::to_string))
                    .flatten()
            });
            let primary_image = poster_in_language(images, lang);
            (title.is_some() || description.is_some() || primary_image.is_some()).then(
                || db::TranslatedText {
                    language: lang.clone(),
                    title,
                    description,
                    primary_image,
                },
            )
        })
        .collect()
}

/// Give each genre relation row its name in every active language, matched
/// by TMDB genre id.
async fn attach_genre_translations(
    relations: &mut [(db::MediaRelation, db::Media)],
    genres: &[sdks::tmdb::Genre],
    kind: sdks::tmdb::GenreListKind,
    langs: &BTreeSet<MetadataLanguage>,
    client: &sdks::RestClient<sdks::BearerAuth>,
) {
    if langs.is_empty() || genres.is_empty() {
        return;
    }
    let genre_row_ids: Vec<(u64, Uuid)> = genres
        .iter()
        .map(|g| {
            (
                g.id,
                common::stable_media_uuid(
                    &db::MediaKind::Genre,
                    &g.name
                        .to_lowercase(),
                ),
            )
        })
        .collect();
    for lang in langs {
        let list = match client
            .execute_arc(
                sdks::tmdb::GenreListEndpoint {
                    kind,
                    language: sdks::tmdb::language_param(lang),
                }
                .with_cache(Duration::from_secs(86400)),
            )
            .await
        {
            Ok(list) => list,
            Err(error) => {
                warn!(%error, %lang, "TMDB genre list unavailable");
                continue;
            }
        };
        for (tmdb_genre_id, row_id) in &genre_row_ids {
            let Some(name) = list
                .genres
                .iter()
                .find(|g| g.id == *tmdb_genre_id)
                .map(|g| {
                    g.name
                        .clone()
                })
            else {
                continue;
            };
            for (_, genre) in relations
                .iter_mut()
                .filter(|(_, m)| m.id == *row_id)
            {
                genre
                    .translations
                    .push(db::TranslatedText {
                        language: lang.clone(),
                        title: Some(name.clone()),
                        description: None,
                        primary_image: None,
                    });
            }
        }
    }
}

/// What TMDB has of `episode` in every active language, read from its
/// translations. The season asked in a language can't tell: where nobody
/// wrote a name it answers a placeholder ("Folge 5"), which would hide the real
/// one. It is only used where TMDB has no name to show instead, in the server
/// language or in one `lang` falls back to. Elsewhere a missing title comes as
/// an empty one, so a placeholder stored earlier goes.
async fn episode_translations(
    client: &sdks::RestClient<sdks::BearerAuth>,
    series_id: i64,
    season: &sdks::tmdb::Season,
    episode: &sdks::tmdb::Episode,
    ctx: &AppContext,
    config: &crate::api::ServerConfiguration,
) -> Vec<db::TranslatedText> {
    let langs = translation_languages(ctx, config).await;
    if langs.is_empty() {
        return vec![];
    }
    let (season_number, number) = (episode.season_number, episode.episode_number);
    let batch = match fetch_episode_translations(client, series_id, season, episode)
        .await
    {
        Ok(batch) => batch,
        Err(error) => {
            warn!(%error, series_id, season_number, "TMDB episode translations unavailable");
            return vec![];
        }
    };
    let Some(written) = batch.get(season_number, number) else {
        return vec![];
    };
    let named: Vec<&MetadataLanguage> = langs
        .iter()
        .filter(|l| {
            written
                .text_for(l)
                .0
                .is_some()
        })
        .collect();
    // `localized_season` names the episode in one of these.
    let server_named = config
        .preferred_metadata_language
        .as_deref()
        .into_iter()
        .chain(["en"])
        .filter_map(|l| {
            l.parse()
                .ok()
        })
        .any(|l| {
            written
                .text_for(&l)
                .0
                .is_some()
        });
    let mut out = Vec::new();
    for lang in langs.iter() {
        let (title, description) = written.text_for(lang);
        let fallbacks = lang.fallbacks();
        let has_name = server_named
            || named
                .iter()
                .any(|l| fallbacks.contains(&l.as_str()));
        let title = match title {
            Some(title) => Some(title),
            None if has_name => Some(String::new()),
            None => season_in_language(client, series_id, season_number, lang)
                .await
                .and_then(|s| {
                    s.episodes
                        .as_deref()?
                        .iter()
                        .find(|e| e.episode_number == number)
                        .map(|e| {
                            e.name
                                .clone()
                        })
                }),
        };
        out.push(db::TranslatedText {
            language: lang.clone(),
            title,
            description,
            primary_image: None,
        });
    }
    out
}

/// The translations of `episode` and of those asked with it: `season`'s
/// episodes in groups of [`MAX_APPENDS`], each held in [`SEASONS`] for the
/// others to read.
///
/// [`MAX_APPENDS`]: sdks::tmdb::series::MAX_APPENDS
async fn fetch_episode_translations(
    client: &sdks::RestClient<sdks::BearerAuth>,
    series_id: i64,
    season: &sdks::tmdb::Season,
    episode: &sdks::tmdb::Episode,
) -> Result<Arc<sdks::tmdb::series::EpisodeTranslationsBatch>, sdks::ClientError> {
    let numbers: Vec<i64> = season
        .episodes
        .iter()
        .flatten()
        .map(|e| e.episode_number)
        .collect();
    let endpoint = sdks::tmdb::series::EpisodeTranslationsBatchEndpoint {
        series_id,
        season_number: episode.season_number,
        episode_numbers: numbers
            .chunks(sdks::tmdb::series::MAX_APPENDS)
            .find(|group| group.contains(&episode.episode_number))
            .unwrap_or_default()
            .to_vec(),
    };
    let key = client
        .url(&endpoint)
        .to_string();
    if let Some(Held::EpisodeTranslations(batch)) = SEASONS.get(&key) {
        return Ok(batch);
    }
    let batch = client
        .execute_arc(endpoint)
        .await?;
    SEASONS.insert(key, Held::EpisodeTranslations(Arc::clone(&batch)));
    Ok(batch)
}

/// A season in one active language: season and episode names/overviews.
/// Held like the default-language season, so every episode of a season
/// shares one call per language.
async fn season_in_language(
    client: &sdks::RestClient<sdks::BearerAuth>,
    series_id: i64,
    season_number: i64,
    lang: &MetadataLanguage,
) -> Option<Arc<sdks::tmdb::Season>> {
    fetch_season(
        client,
        sdks::tmdb::SeasonEndpoint {
            series_id,
            season_number,
            language: Some(sdks::tmdb::language_param(lang)),
            append_to_response: None,
        },
    )
    .await
        .inspect_err(|error| {
            warn!(%error, series_id, season_number, %lang, "TMDB translated season unavailable")
        })
        .ok()
}

// ---------------------------------------------------------------------------
// Remote images
// ---------------------------------------------------------------------------

fn tmdb_remote_image_languages(
    image_type: Option<&api::ImageType>,
    include_all_languages: bool,
) -> Option<&'static str> {
    (!include_all_languages && matches!(image_type, Some(api::ImageType::Backdrop)))
        .then_some("null")
}

fn tmdb_remote_metadata_language(
    preferred_language: Option<&str>,
    include_all_languages: bool,
) -> Option<String> {
    (!include_all_languages)
        .then(|| preferred_language.map(str::to_string))
        .flatten()
}

fn map_remote_image(
    type_label: &str,
    entry: &sdks::tmdb::ImageEntry,
) -> api::RemoteImageInfo {
    let file = tmdb_file(&entry.file_path);
    let url = format!("https://image.tmdb.org/t/p/original{file}");
    let thumb = format!("https://image.tmdb.org/t/p/w300{file}");
    api::RemoteImageInfo {
        provider_name: Some("TheMovieDb".to_string()),
        url: Some(url),
        thumbnail_url: Some(thumb),
        type_: Some(type_label.to_string()),
        width: entry.width,
        height: entry.height,
    }
}

fn extend_from_tmdb_images(
    out: &mut Vec<api::RemoteImageInfo>,
    images: &sdks::tmdb::Images,
    language_neutral_backdrops: bool,
) {
    out.extend(
        images
            .backdrops
            .iter()
            .filter(|entry| {
                !language_neutral_backdrops
                    || entry
                        .iso_639_1
                        .is_none()
            })
            .map(|entry| map_remote_image("Backdrop", entry)),
    );
    out.extend(
        images
            .posters
            .iter()
            .map(|entry| map_remote_image("Primary", entry)),
    );
    out.extend(
        images
            .logos
            .iter()
            .map(|entry| map_remote_image("Logo", entry)),
    );
    out.extend(
        images
            .stills
            .iter()
            .filter(|entry| {
                !language_neutral_backdrops
                    || entry
                        .iso_639_1
                        .is_none()
            })
            .map(|entry| map_remote_image("Backdrop", entry)),
    );
    out.extend(
        images
            .stills
            .iter()
            .map(|entry| map_remote_image("Screenshot", entry)),
    );
    out.extend(
        images
            .stills
            .iter()
            .map(|entry| map_remote_image("Thumb", entry)),
    );
}

async fn tmdb_remote_images(
    ctx: &AppContext,
    media: &db::Media,
    options: super::ImageFetchOptions,
) -> Result<Vec<api::RemoteImageInfo>> {
    let config = crate::db::Settings::get_config(&ctx.db).await?;
    let api_key = config.get_tmdb_key();
    if api_key.is_empty() {
        return Ok(vec![]);
    }
    let client = tmdb_client(
        api_key,
        &ctx.config
            .tmdb_base_url,
    )?;
    let image_languages = tmdb_remote_image_languages(
        options
            .image_type
            .as_ref(),
        options.include_all_languages,
    );
    let language_neutral_backdrops = image_languages.is_some();
    let preferred_language = tmdb_remote_metadata_language(
        config
            .preferred_metadata_language
            .as_deref(),
        options.include_all_languages,
    );

    let mut out = Vec::new();

    match media.kind {
        db::MediaKind::Movie => {
            let tmdb_id = if let Some(id) = media
                .external_ids
                .tmdb
            {
                Some(id)
            } else if let Some((external_id, external_source)) =
                MediaResolveService::tmdb_search_key(&media.external_ids, None).await
            {
                MediaResolveService::find_tmdb_id_by(
                    external_id,
                    external_source,
                    false,
                    &client,
                )
                .await?
            } else {
                None
            };
            if let Some(tmdb_id) = tmdb_id {
                let mut endpoint =
                    sdks::tmdb::MovieEndpoint::new(tmdb_id, preferred_language.clone());
                if let Some(languages) = image_languages {
                    endpoint = endpoint.with_image_languages(languages);
                }
                let movie = client
                    .execute(endpoint.with_cache(Duration::from_secs(360)))
                    .await?;
                if let Some(images) = &movie.images {
                    extend_from_tmdb_images(
                        &mut out,
                        images,
                        language_neutral_backdrops,
                    );
                }
                if out
                    .iter()
                    .all(|i| {
                        i.type_
                            .as_deref()
                            != Some("Primary")
                    })
                {
                    if let Some(p) = &movie.poster_path {
                        out.push(api::RemoteImageInfo {
                            provider_name: Some("TheMovieDb".to_string()),
                            url: Some(format!(
                                "https://image.tmdb.org/t/p/original{p}"
                            )),
                            thumbnail_url: Some(format!(
                                "https://image.tmdb.org/t/p/w300{p}"
                            )),
                            type_: Some("Primary".to_string()),
                            width: None,
                            height: None,
                        });
                    }
                }
                if out
                    .iter()
                    .all(|i| {
                        i.type_
                            .as_deref()
                            != Some("Backdrop")
                    })
                {
                    if let Some(b) = &movie.backdrop_path {
                        out.push(api::RemoteImageInfo {
                            provider_name: Some("TheMovieDb".to_string()),
                            url: Some(format!(
                                "https://image.tmdb.org/t/p/original{b}"
                            )),
                            thumbnail_url: Some(format!(
                                "https://image.tmdb.org/t/p/w300{b}"
                            )),
                            type_: Some("Backdrop".to_string()),
                            width: None,
                            height: None,
                        });
                    }
                }
            }
        }
        db::MediaKind::Series => {
            let tmdb_id = if let Some(id) = media
                .external_ids
                .tmdb
            {
                Some(id)
            } else if let Some((external_id, external_source)) =
                MediaResolveService::tmdb_search_key(&media.external_ids, None).await
            {
                MediaResolveService::find_tmdb_id_by(
                    external_id,
                    external_source,
                    true,
                    &client,
                )
                .await?
            } else {
                None
            };
            if let Some(tmdb_id) = tmdb_id {
                let mut endpoint = sdks::tmdb::SeriesEndpoint::new(
                    tmdb_id,
                    preferred_language.clone(),
                );
                if let Some(languages) = image_languages {
                    endpoint = endpoint.with_image_languages(languages);
                }
                let tv = client
                    .execute(endpoint.with_cache(Duration::from_secs(360)))
                    .await?;
                if let Some(images) = &tv.images {
                    extend_from_tmdb_images(
                        &mut out,
                        images,
                        language_neutral_backdrops,
                    );
                }
            }
        }
        db::MediaKind::Episode => {
            let series_tmdb_id =
                MediaResolveService::stored_series_tmdb_id(media, ctx).await?;
            if let (Some(tmdb_id), Some((s_n, e_n))) =
                (series_tmdb_id, media.tmdb_numbers())
            {
                let mut endpoint = sdks::tmdb::EpisodeEndpoint::new(
                    tmdb_id,
                    s_n,
                    e_n,
                    preferred_language,
                );
                if let Some(languages) = image_languages {
                    endpoint = endpoint.with_image_languages(languages);
                }
                let ep = client
                    .execute(endpoint.with_cache(Duration::from_secs(360)))
                    .await?;
                if let Some(images) = ep
                    .as_ref()
                    .and_then(|e| {
                        e.images
                            .as_ref()
                    })
                {
                    extend_from_tmdb_images(
                        &mut out,
                        images,
                        language_neutral_backdrops,
                    );
                }
                if out
                    .iter()
                    .all(|i| {
                        i.type_
                            .as_deref()
                            != Some("Thumb")
                    })
                {
                    if let Some(p) = ep
                        .as_ref()
                        .and_then(|e| {
                            e.still_path
                                .as_ref()
                        })
                    {
                        let url = format!("https://image.tmdb.org/t/p/original{p}");
                        let thumb = format!("https://image.tmdb.org/t/p/w300{p}");
                        out.push(api::RemoteImageInfo {
                            provider_name: Some("TheMovieDb".to_string()),
                            url: Some(url.clone()),
                            thumbnail_url: Some(thumb.clone()),
                            type_: Some("Backdrop".to_string()),
                            width: None,
                            height: None,
                        });
                        out.push(api::RemoteImageInfo {
                            provider_name: Some("TheMovieDb".to_string()),
                            url: Some(url.clone()),
                            thumbnail_url: Some(thumb.clone()),
                            type_: Some("Screenshot".to_string()),
                            width: None,
                            height: None,
                        });
                        out.push(api::RemoteImageInfo {
                            provider_name: Some("TheMovieDb".to_string()),
                            url: Some(url),
                            thumbnail_url: Some(thumb),
                            type_: Some("Thumb".to_string()),
                            width: None,
                            height: None,
                        });
                    }
                }
            }
        }
        _ => {}
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use remux_sdks::Endpoint;

    /// TMDB's season list: `(season, episode count)`.
    fn tmdb_seasons(seasons: &[(i64, u32)]) -> Vec<sdks::tmdb::Season> {
        seasons
            .iter()
            .map(|&(season_number, count)| sdks::tmdb::Season {
                id: season_number,
                name: format!("Season {season_number}"),
                season_number,
                episode_count: Some(count),
                ..Default::default()
            })
            .collect()
    }

    /// A "Seasons" group whose parts list these `(season, episode)` places.
    fn seasons_group(parts: &[Vec<(i64, i64)>]) -> sdks::tmdb::EpisodeGroup {
        sdks::tmdb::EpisodeGroup {
            id: "g".into(),
            name: "Seasons".into(),
            groups: parts
                .iter()
                .enumerate()
                .map(|(order, episodes)| sdks::tmdb::EpisodeGroupPart {
                    name: format!("Season {}", order + 1),
                    order: order as i64,
                    episodes: episodes
                        .iter()
                        .enumerate()
                        .map(|(i, &(season_number, episode_number))| {
                            sdks::tmdb::EpisodeGroupEpisode {
                                season_number,
                                episode_number,
                                order: i as i64,
                            }
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    fn run(season: i64, episodes: std::ops::RangeInclusive<i64>) -> Vec<(i64, i64)> {
        episodes
            .map(|e| (season, e))
            .collect()
    }

    /// Jujutsu Kaisen: TMDB keeps 59 episodes as season 1, the group has the
    /// three seasons it aired in.
    #[test]
    fn a_long_tmdb_season_is_shown_in_the_groups_seasons() {
        let split = SeasonSplit::from_group(
            &tmdb_seasons(&[(0, 2), (1, 59)]),
            &seasons_group(&[run(1, 1..=24), run(1, 25..=47), run(1, 48..=59)]),
        )
        .expect("the group splits season 1");

        assert_eq!(split.len(), 3);
        assert_eq!(
            split
                .season(2)
                .unwrap()[2],
            (1, 27)
        );
        assert_eq!(split.tmdb_season(3), Some((1, false)));
        assert_eq!(split.season(0), None);
        assert_eq!(split.season(4), None);
    }

    /// Only a group that just cuts TMDB's seasons is taken: one that merges
    /// seasons, reorders or leaves out episodes, or splits nothing, keeps
    /// TMDB's seasons.
    #[test]
    fn a_group_that_does_more_than_cut_seasons_is_not_taken() {
        let four = tmdb_seasons(&[(1, 12), (2, 12), (3, 12), (4, 12)]);
        let merged = seasons_group(&[
            run(1, 1..=12),
            run(2, 1..=12),
            [run(3, 1..=12), run(4, 1..=12)].concat(),
        ]);
        assert_eq!(SeasonSplit::from_group(&four, &merged), None);

        let one = tmdb_seasons(&[(1, 24)]);
        let mut reordered = run(1, 1..=24);
        reordered.swap(0, 1);
        let reordered =
            seasons_group(&[reordered[..12].to_vec(), reordered[12..].to_vec()]);
        assert_eq!(SeasonSplit::from_group(&one, &reordered), None);

        let gap = seasons_group(&[run(1, 1..=12), run(1, 14..=24)]);
        assert_eq!(SeasonSplit::from_group(&one, &gap), None);

        let more = seasons_group(&[run(1, 1..=12), run(1, 13..=25)]);
        assert_eq!(SeasonSplit::from_group(&one, &more), None);

        let same = seasons_group(&[run(1, 1..=24)]);
        assert_eq!(SeasonSplit::from_group(&one, &same), None);
    }

    /// A part holding only specials is left to TMDB's season 0.
    #[test]
    fn a_specials_part_does_not_count() {
        let split = SeasonSplit::from_group(
            &tmdb_seasons(&[(0, 1), (1, 24)]),
            &seasons_group(&[vec![(0, 1)], run(1, 1..=12), run(1, 13..=24)]),
        )
        .expect("the group splits season 1");

        assert_eq!(split.len(), 2);
        assert_eq!(
            split
                .season(1)
                .unwrap()[0],
            (1, 1)
        );
    }

    /// Episodes TMDB lists past the group's last one stay as TMDB has them,
    /// so a running season is not put back together each week until the
    /// group catches up: in the last shown season while they are in its TMDB
    /// season, and a new TMDB season after it as its own.
    #[test]
    fn episodes_the_group_does_not_list_yet_stay_as_tmdb_has_them() {
        let split = SeasonSplit::from_group(
            &tmdb_seasons(&[(1, 59), (2, 12)]),
            &seasons_group(&[run(1, 1..=24), run(1, 25..=47)]),
        )
        .expect("the group splits season 1");

        assert_eq!(split.len(), 3);
        assert_eq!(
            split
                .season(2)
                .map(<[_]>::len),
            Some(35)
        );
        assert_eq!(split.tmdb_season(3), Some((2, true)));
    }

    #[test]
    fn a_shown_season_takes_tmdbs_name_renumbered() {
        assert_eq!(
            renumbered_season_name("Staffel 1", 1, 2).as_deref(),
            Some("Staffel 2")
        );
        assert_eq!(
            renumbered_season_name("Season 1", 1, 1).as_deref(),
            Some("Season 1")
        );
        assert_eq!(renumbered_season_name("Season 11", 1, 2), None);
        assert_eq!(renumbered_season_name("Shibuya Incident", 1, 2), None);
    }

    /// A cut season's episodes are numbered from 1 there and keep where TMDB
    /// has them.
    #[test]
    fn episodes_move_to_their_shown_season() {
        let episode = |number: i64| {
            db::Media::from(&sdks::tmdb::Episode {
                season_number: 1,
                episode_number: number,
                ..Default::default()
            })
        };
        let mut episodes = vec![episode(26), episode(25), episode(48)];

        place_in_shown_season(&mut episodes, &run(1, 25..=47), "tmdb:95479", 2);

        let places: Vec<_> = episodes
            .iter()
            .map(|e| (e.parent_idx, e.idx, e.tmdb_numbers()))
            .collect();
        assert_eq!(
            places,
            [
                (Some(2), Some(1), Some((1, 25))),
                (Some(2), Some(2), Some((1, 26))),
                (Some(1), Some(48), Some((1, 48))),
            ]
        );
        assert_eq!(episodes[0].id, db::Media::episode_id("tmdb:95479", 2, 1));
        assert_eq!(
            episodes[0].parent_id,
            Some(db::Media::season_id("tmdb:95479", 2))
        );
    }

    #[test]
    fn episodes_get_the_stremio_id_of_their_tvdb_numbering() {
        let cinemeta: sdks::cinemeta::SeriesEpisodes =
            serde_json::from_value(serde_json::json!({"meta": {"videos": [
                {"season": 2, "episode": 9, "tvdb_id": 5050934},
                {"season": 12, "episode": 1, "name": "Pups Save a Pop Star", "tvdb_id": 11754905},
                {"season": 0, "episode": 5, "name": "Episode 5", "tvdb_id": 10915342}
            ]}}))
            .unwrap();
        let episode = |idx, tvdb, title: &str| db::Media {
            kind: db::MediaKind::Episode,
            title: title.to_string(),
            parent_idx: Some(2),
            idx: Some(idx),
            external_ids: db::ExternalIds {
                tvdb,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut episodes = vec![
            episode(14, Some(5050934), "The New Pup"),
            episode(15, Some(1), "Pups Save a Pop Star"),
            episode(16, None, "Pups Save a Pop Star"),
            episode(17, None, "Unknown"),
            // A new episode TMDB has no title for yet, which is not the
            // season 0 special Cinemeta lists under the same placeholder.
            episode(18, None, "Episode 5"),
        ];
        add_stremio_ids(&cinemeta, "tt3121722", &mut episodes);
        let ids: Vec<_> = episodes
            .iter()
            .map(|e| {
                e.external_ids
                    .custom_stremio_id
                    .as_deref()
            })
            .collect();
        assert_eq!(
            ids,
            [
                Some("tt3121722:2:9"),
                None,
                Some("tt3121722:12:1"),
                None,
                None
            ]
        );
    }

    #[test]
    fn tmdb_trailers_are_youtube_trailers_and_absent_without_videos() {
        assert!(tmdb_trailers(None, Some("en-US")).is_none());
        let videos: sdks::tmdb::Videos = serde_json::from_value(serde_json::json!({"results": [
            {"key": "abc", "site": "YouTube", "type": "Trailer", "name": "Official Trailer"}
        ]}))
        .unwrap();
        assert_eq!(
            tmdb_trailers(Some(&videos), Some("en-US")),
            Some(vec![db::Trailer {
                source: db::TrailerSource::Youtube("abc".to_string()),
                name: Some("Official Trailer".to_string()),
            }])
        );
    }

    #[test]
    fn detail_requests_ask_for_videos_in_the_image_languages() {
        let endpoint = sdks::tmdb::MovieEndpoint::new(1, Some("de-DE".to_string()))
            .with_videos(thumb_and_logo_languages(Some("de-DE")));
        let query = serde_json::to_value(endpoint.query_params()).unwrap();
        assert_eq!(query["include_video_language"], "de,en,null");
        assert!(
            query["append_to_response"]
                .as_str()
                .unwrap()
                .ends_with(",videos")
        );
    }

    #[test]
    fn season_and_episode_external_ids_are_mapped() {
        let ids = sdks::tmdb::ExternalIds {
            imdb_id: Some("tt1234567".into()),
            tvdb_id: Some(456),
        };
        let season = sdks::tmdb::Season {
            id: 123,
            external_ids: Some(ids.clone()),
            ..Default::default()
        };
        let episode = sdks::tmdb::Episode {
            id: 789,
            external_ids: Some(ids),
            ..Default::default()
        };
        for (patch, tmdb) in [
            (db::Media::from(&season), 123),
            (db::Media::from(&episode), 789),
        ] {
            assert_eq!(
                patch
                    .external_ids
                    .tmdb,
                Some(tmdb)
            );
            assert_eq!(
                patch
                    .external_ids
                    .tvdb,
                Some(456)
            );
            assert_eq!(
                patch
                    .external_ids
                    .imdb
                    .as_deref()
                    .map(String::as_str),
                Some("tt1234567")
            );
        }
    }

    #[test]
    fn external_id_refresh_preserves_missing_values_and_respects_force() {
        let existing = db::ExternalIds {
            tmdb: Some(123),
            tvdb: Some(456),
            ..Default::default()
        };
        for force in [false, true] {
            let mut media = db::Media {
                external_ids: existing.clone(),
                ..Default::default()
            };
            let empty = sdks::tmdb::ExternalIds {
                imdb_id: Some(String::new()),
                tvdb_id: None,
            };
            super::super::apply_meta(
                &mut media,
                db::Media {
                    external_ids: tmdb_external_ids(123, Some(&empty)),
                    ..Default::default()
                },
                force,
            );
            assert_eq!(
                media
                    .external_ids
                    .tvdb,
                Some(456)
            );
            assert!(
                media
                    .external_ids
                    .imdb
                    .is_none()
            );
            super::super::apply_meta(
                &mut media,
                db::Media {
                    external_ids: tmdb_external_ids(
                        123,
                        Some(&sdks::tmdb::ExternalIds {
                            imdb_id: Some("tt1234567".into()),
                            tvdb_id: Some(999),
                        }),
                    ),
                    ..Default::default()
                },
                force,
            );
            assert_eq!(
                media
                    .external_ids
                    .tvdb,
                Some(if force { 999 } else { 456 })
            );
            assert_eq!(
                media
                    .external_ids
                    .imdb
                    .as_deref()
                    .map(String::as_str),
                Some("tt1234567")
            );
        }
    }

    fn image_entry(path: &str, language: Option<&str>) -> sdks::tmdb::ImageEntry {
        sdks::tmdb::ImageEntry {
            file_path: path.to_string(),
            iso_639_1: language.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn an_svg_logo_is_asked_for_as_png() {
        assert_eq!(
            tmdb_image(Some("/logo.svg"), db::ImageKind::Logo).as_deref(),
            Some("https://image.tmdb.org/t/p/w1280/logo.png")
        );
        assert_eq!(
            tmdb_image(Some("/logo.png"), db::ImageKind::Logo).as_deref(),
            Some("https://image.tmdb.org/t/p/w1280/logo.png")
        );
        assert_eq!(
            tmdb_image(Some("/poster.jpg"), db::ImageKind::Primary).as_deref(),
            Some("https://image.tmdb.org/t/p/w780/poster.jpg")
        );

        let remote = map_remote_image("Logo", &image_entry("/logo.svg", Some("en")));
        assert_eq!(
            remote
                .url
                .as_deref(),
            Some("https://image.tmdb.org/t/p/original/logo.png")
        );
        assert_eq!(
            remote
                .thumbnail_url
                .as_deref(),
            Some("https://image.tmdb.org/t/p/w300/logo.png")
        );
    }

    #[test]
    fn remote_backdrops_only_include_language_neutral_images() {
        let images = sdks::tmdb::Images {
            backdrops: vec![
                image_entry("/neutral.jpg", None),
                image_entry("/localized.jpg", Some("en")),
            ],
            posters: vec![
                image_entry("/localized-poster.jpg", Some("en")),
                image_entry("/neutral-poster.jpg", None),
            ],
            logos: vec![
                image_entry("/localized-logo.svg", Some("en")),
                image_entry("/neutral-logo.svg", None),
            ],
            ..Default::default()
        };
        let mut remote_images = Vec::new();

        extend_from_tmdb_images(&mut remote_images, &images, true);

        let backdrop_urls = remote_images
            .iter()
            .filter(|image| {
                image
                    .type_
                    .as_deref()
                    == Some("Backdrop")
            })
            .filter_map(|image| {
                image
                    .url
                    .as_deref()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            backdrop_urls,
            ["https://image.tmdb.org/t/p/original/neutral.jpg"]
        );
        let primary_count = remote_images
            .iter()
            .filter(|image| {
                image
                    .type_
                    .as_deref()
                    == Some("Primary")
            })
            .count();
        assert_eq!(primary_count, 2);

        let mut all_languages = Vec::new();
        extend_from_tmdb_images(&mut all_languages, &images, false);
        assert_eq!(
            all_languages
                .iter()
                .filter(|image| image
                    .type_
                    .as_deref()
                    == Some("Backdrop"))
                .count(),
            2
        );
    }

    #[test]
    fn remote_image_queries_respect_include_all_languages() {
        assert_eq!(
            tmdb_remote_image_languages(Some(&api::ImageType::Backdrop), false),
            Some("null")
        );
        assert_eq!(
            tmdb_remote_image_languages(Some(&api::ImageType::Primary), false),
            None
        );
        assert_eq!(
            tmdb_remote_image_languages(Some(&api::ImageType::Backdrop), true),
            None
        );
        assert_eq!(tmdb_remote_image_languages(None, false), None);
        assert_eq!(
            tmdb_remote_metadata_language(Some("nl-NL"), false),
            Some("nl-NL".to_string())
        );
        assert_eq!(tmdb_remote_metadata_language(Some("nl-NL"), true), None);

        let backdrop_query =
            sdks::tmdb::MovieEndpoint::new(1, Some("nl-NL".to_string()))
                .with_image_languages("null")
                .query();
        let primary_query =
            sdks::tmdb::MovieEndpoint::new(1, Some("nl-NL".to_string())).query();

        assert!(
            backdrop_query.contains(&("include_image_language".into(), "null".into()))
        );
        assert!(
            primary_query
                .iter()
                .all(|(key, _)| key != "include_image_language")
        );
    }

    /// TMDB restricts `images.backdrops`/`logos` to the request's `language`
    /// plus untagged entries, so an "en"-tagged title card never comes back
    /// unless "en" is explicitly requested — regardless of the server's
    /// configured metadata language.
    #[test]
    fn thumb_and_logo_languages_always_include_english_and_null() {
        assert_eq!(thumb_and_logo_languages(None), "en,null");
        assert_eq!(thumb_and_logo_languages(Some("en")), "en,null");
        assert_eq!(thumb_and_logo_languages(Some("nl")), "nl,en,null");
        assert_eq!(thumb_and_logo_languages(Some("nl-NL")), "nl,en,null");
    }

    /// A server whose TMDB calls go to `mock`.
    async fn ctx_with_tmdb(
        mock: &httpmock::MockServer,
    ) -> crate::integration_test::TestGuard {
        crate::integration_test::new_test_server_with_config(crate::Config {
            database_url: Some("sqlite::memory:".into()),
            torrent_http_port: None,
            // The default peer port range is shared by every test process
            // and server, so parallel tests clash on it.
            torrent_peer_port: None,
            disable_dht: true,
            disable_startup_tasks: true,
            tmdb_base_url: mock.base_url(),
            ..Default::default()
        })
        .await
        .unwrap()
        .1
    }

    fn tmdb_not_found(mock: &httpmock::MockServer, path: &str) {
        mock.mock(|when, then| {
            when.path(path);
            then.status(404)
                .json_body(serde_json::json!({
                    "success": false,
                    "status_code": 34,
                    "status_message": "The resource you requested could not be found."
                }));
        });
    }

    /// TMDB answers 404 for an entry it merged into another one, but `/find`
    /// by IMDb id already points at the surviving entry.
    #[tokio::test]
    async fn meta_fetch_follows_imdb_id_when_stored_series_tmdb_id_is_gone() {
        let tmdb = httpmock::MockServer::start();
        tmdb_not_found(&tmdb, "/tv/1001");
        tmdb.mock(|when, then| {
            when.path("/find/tt7770010")
                .query_param("external_source", "imdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{ "id": 2002, "name": "Show" }],
                    "movie_results": []
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/tv/2002");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 2002,
                    "name": "Show",
                    "overview": "From the surviving entry.",
                    "external_ids": { "imdb_id": "tt7770010", "tvdb_id": 3003 }
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let media = db::Media {
            kind: db::MediaKind::Series,
            title: "Show".to_string(),
            external_ids: db::ExternalIds {
                tmdb: Some(1001),
                imdb: db::NonEmptyString::try_new("tt7770010").ok(),
                ..Default::default()
            },
            ..Default::default()
        };

        let patch = TmdbAddon
            .meta_fetch(&media, &guard.0, &Default::default())
            .await
            .unwrap()
            .expect("re-resolved patch");

        assert_eq!(
            patch
                .external_ids
                .tmdb,
            Some(2002)
        );
        assert_eq!(
            patch
                .description
                .as_deref()
                .map(String::as_str),
            Some("From the surviving entry.")
        );

        // A full refresh stores the new id in place of the dead one.
        let mut stored = media.clone();
        crate::addons::apply_meta(&mut stored, patch, true);
        assert_eq!(
            stored
                .external_ids
                .tmdb,
            Some(2002)
        );
    }

    /// Without an IMDb match the TVDB id is tried next; a movie goes through
    /// the same path as a series.
    #[tokio::test]
    async fn meta_fetch_falls_back_to_tvdb_id_when_stored_movie_tmdb_id_is_gone() {
        let tmdb = httpmock::MockServer::start();
        tmdb_not_found(&tmdb, "/movie/1001");
        tmdb.mock(|when, then| {
            when.path("/find/tt7770011");
            then.status(200)
                .json_body(
                    serde_json::json!({ "tv_results": [], "movie_results": [] }),
                );
        });
        tmdb.mock(|when, then| {
            when.path("/find/3004")
                .query_param("external_source", "tvdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [],
                    "movie_results": [{
                        "id": 2004,
                        "title": "Film",
                        "adult": false,
                        "original_language": "en"
                    }]
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/movie/2004");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 2004,
                    "title": "Film",
                    "adult": false,
                    "original_language": "en"
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let media = db::Media {
            kind: db::MediaKind::Movie,
            title: "Film".to_string(),
            external_ids: db::ExternalIds {
                tmdb: Some(1001),
                imdb: db::NonEmptyString::try_new("tt7770011").ok(),
                tvdb: Some(3004),
                ..Default::default()
            },
            ..Default::default()
        };

        let patch = TmdbAddon
            .meta_fetch(&media, &guard.0, &Default::default())
            .await
            .unwrap()
            .expect("re-resolved patch");

        assert_eq!(
            patch
                .external_ids
                .tmdb,
            Some(2004)
        );
    }

    /// Nothing else resolves: keep returning no patch so lower-priority meta
    /// addons can still fill the item.
    #[tokio::test]
    async fn meta_fetch_returns_none_when_gone_tmdb_id_cannot_be_re_resolved() {
        let tmdb = httpmock::MockServer::start();
        tmdb_not_found(&tmdb, "/tv/1001");
        tmdb.mock(|when, then| {
            when.path("/find/tt7770012");
            then.status(200)
                .json_body(
                    serde_json::json!({ "tv_results": [], "movie_results": [] }),
                );
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let media = db::Media {
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                tmdb: Some(1001),
                imdb: db::NonEmptyString::try_new("tt7770012").ok(),
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(
            TmdbAddon
                .meta_fetch(&media, &guard.0, &Default::default())
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A movie or series without an overview in the metadata language takes
    /// the same language from another country, else English, before the
    /// original language.
    #[tokio::test]
    async fn untranslated_overview_falls_back_to_the_language_then_english() {
        let tmdb = httpmock::MockServer::start();
        let translations = |entries: &[(&str, &str)]| {
            serde_json::json!({
                "translations": entries.iter().map(|(lang, overview)| serde_json::json!({
                    "iso_3166_1": "XX", "iso_639_1": lang, "data": { "overview": overview }
                })).collect::<Vec<_>>()
            })
        };
        fn asks_for_translations(req: &httpmock::prelude::HttpMockRequest) -> bool {
            req.query_params
                .as_ref()
                .is_some_and(|q| {
                    q.iter()
                        .any(|(k, v)| {
                            k == "append_to_response" && v.contains("translations")
                        })
                })
        }
        tmdb.mock(|when, then| {
            when.path("/movie/900401")
                .query_param("language", "es-ES")
                .matches(asks_for_translations);
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 900401,
                    "title": "Película",
                    "adult": false,
                    "original_language": "ja",
                    "overview": "",
                    "translations": translations(&[
                        ("es", ""),
                        ("en", "In English."),
                        ("ja", "日本語で。"),
                    ])
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/tv/900402")
                .query_param("language", "es-ES")
                .matches(asks_for_translations);
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 900402,
                    "name": "Serie",
                    "original_language": "ko",
                    "overview": "",
                    "translations": translations(&[
                        ("ko", "한국어로."),
                        ("en", "In English."),
                        ("es", "En español de México."),
                    ])
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let config = crate::api::ServerConfiguration {
            preferred_metadata_language: Some("es-ES".into()),
            ..Default::default()
        };
        let overview = |kind, tmdb_id| {
            let media = db::Media {
                kind,
                external_ids: db::ExternalIds {
                    tmdb: Some(tmdb_id),
                    ..Default::default()
                },
                ..Default::default()
            };
            let (ctx, config) = (&guard.0, &config);
            async move {
                TmdbAddon
                    .meta_fetch(&media, ctx, config)
                    .await
                    .unwrap()
                    .expect("patch")
                    .description
                    .map(String::from)
            }
        };

        assert_eq!(
            overview(db::MediaKind::Movie, 900401)
                .await
                .as_deref(),
            Some("In English.")
        );
        assert_eq!(
            overview(db::MediaKind::Series, 900402)
                .await
                .as_deref(),
            Some("En español de México.")
        );
    }

    fn season_json(episodes: &[(i64, &str, &str)]) -> serde_json::Value {
        serde_json::json!({
            "id": 1, "season_number": 1, "name": "Season 1",
            "episodes": episodes.iter().map(|(n, name, overview)| serde_json::json!({
                "id": n, "name": name, "overview": overview, "season_number": 1, "episode_number": n
            })).collect::<Vec<_>>()
        })
    }

    #[test]
    fn an_overview_is_read_under_the_languages_other_code_before_english() {
        let translations: sdks::tmdb::Translations =
            serde_json::from_value(serde_json::json!({ "translations": [
                { "iso_639_1": "en", "iso_3166_1": "US", "data": { "overview": "English" } },
                { "iso_639_1": "no", "iso_3166_1": "NO", "data": { "overview": "Norsk" } }
            ] }))
            .unwrap();
        let overview = |language| {
            overview_or_fallback(None, Some(language), "en", Some(&translations))
                .map(|o| o.to_string())
        };
        assert_eq!(overview("nb").as_deref(), Some("Norsk"));
        assert_eq!(overview("nb-NO").as_deref(), Some("Norsk"));
        assert_eq!(overview("nn").as_deref(), Some("English"));
    }

    /// An episode without an overview in the metadata language takes its name
    /// and overview from TMDB's default-language answer, also when that has no
    /// overview either. A translated one keeps its own.
    #[tokio::test]
    async fn untranslated_episodes_fall_back_to_the_default_language() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/tv/900301/season/1")
                .query_param("language", "de");
            then.status(200)
                .json_body(season_json(&[
                    (1, "Der Anfang", "Es beginnt."),
                    (2, "Folge 2", ""),
                    (3, "Folge 3", ""),
                    (4, "Folge 4", ""),
                ]));
        });
        let default = tmdb.mock(|when, then| {
            when.path("/tv/900301/season/1")
                .matches(|req| {
                    !req.query_params
                        .as_ref()
                        .is_some_and(|q| {
                            q.iter()
                                .any(|(k, _)| k == "language")
                        })
                });
            then.status(200)
                .json_body(season_json(&[
                    (1, "The Beginning", "It begins."),
                    (2, "The Promise", "Subaru wakes up."),
                    (3, "Curb Your Expectations", ""),
                    (4, "Episode 4", ""),
                ]));
        });
        let client = tmdb_client("test", &tmdb.base_url()).unwrap();
        let season = localized_season(&client, 900301, 1, Some("de".into()))
            .await
            .unwrap();
        let got: Vec<(&str, Option<&str>)> = season
            .episodes
            .as_deref()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e.name
                        .as_str(),
                    e.overview
                        .as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("Der Anfang", Some("Es beginnt.")),
                ("The Promise", Some("Subaru wakes up.")),
                ("Curb Your Expectations", Some("")),
                ("Episode 4", Some("")),
            ]
        );
        default.assert_hits(1);
    }

    /// In a language nobody named an episode in, TMDB fills the season
    /// in with "Folge 2", but has no such translation. A reader of that language keeps
    /// the server-language name, also where an earlier refresh stored the
    /// placeholder. That stays where the server language has no name either. A
    /// written name is kept whatever it looks like.
    #[tokio::test]
    async fn a_placeholder_episode_name_is_no_translation() {
        let tmdb = httpmock::MockServer::start();
        for (language, names) in [
            (
                "en",
                ["The Beginning", "The Promise", "Day Three", "Episode 4"],
            ),
            ("de", ["Der Anfang", "Folge 2", "Tag 3", "Folge 4"]),
        ] {
            let episodes: Vec<_> = (1..)
                .zip(names)
                .map(|(n, name)| (n, name, "Text."))
                .collect();
            tmdb.mock(|when, then| {
                when.path("/tv/900501/season/1")
                    .query_param("language", language);
                then.status(200)
                    .json_body(season_json(&episodes));
            });
        }
        let written = |texts: &[(&str, &str, &str)]| {
            let translations: Vec<_> = texts
                .iter()
                .map(|(language, name, overview)| {
                    serde_json::json!({
                        "iso_639_1": language,
                        "iso_3166_1": if *language == "en" { "US" } else { "DE" },
                        "data": { "name": name, "overview": overview }
                    })
                })
                .collect();
            serde_json::json!({ "translations": translations })
        };
        let translations = tmdb.mock(|when, then| {
            when.path("/tv/900501")
                .query_param(
                    "append_to_response",
                    "season/1/episode/1/translations,season/1/episode/2/translations,\
                     season/1/episode/3/translations,season/1/episode/4/translations",
                );
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 900501,
                    "season/1/episode/1/translations":
                        written(&[("en", "The Beginning", ""), ("de", "Der Anfang", "")]),
                    "season/1/episode/2/translations":
                        written(&[("en", "The Promise", ""), ("de", "", "Sie wacht auf.")]),
                    "season/1/episode/3/translations":
                        written(&[("en", "Day Three", ""), ("de", "Tag 3", "")]),
                    "season/1/episode/4/translations":
                        written(&[("en", "", "It ends.")]),
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        set_user_language(ctx, "de").await;
        let series = db::Media {
            id: Uuid::new_v4(),
            title: "Show".into(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                tmdb: Some(900501),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut names = Vec::new();
        for number in 1..=4 {
            let episode = db::Media {
                kind: db::MediaKind::Episode,
                idx: Some(number),
                parent_idx: Some(1),
                grandparent: Some(Arc::new(series.clone())),
                ..Default::default()
            };
            let patch = TmdbAddon
                .meta_fetch(&episode, ctx, &Default::default())
                .await
                .unwrap()
                .expect("episode patch");
            names.push(
                patch.translations[0]
                    .title
                    .clone()
                    .unwrap(),
            );
        }
        assert_eq!(names, ["Der Anfang", "", "Tag 3", "Folge 4"]);
        translations.assert_hits(1);
    }

    /// The default-language answer is asked only when it can help: never
    /// without a metadata language, nor for a season fully translated.
    #[tokio::test]
    async fn the_default_language_is_asked_only_for_a_gap() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/tv/900302/season/1")
                .query_param("language", "de");
            then.status(200)
                .json_body(season_json(&[(1, "Der Anfang", "Es beginnt.")]));
        });
        let default = tmdb.mock(|when, then| {
            when.path_contains("/tv/900302/season/1")
                .matches(|req| {
                    !req.query_params
                        .as_ref()
                        .is_some_and(|q| {
                            q.iter()
                                .any(|(k, _)| k == "language")
                        })
                });
            then.status(200)
                .json_body(season_json(&[(1, "Episode 1", "")]));
        });
        let client = tmdb_client("test", &tmdb.base_url()).unwrap();
        localized_season(&client, 900302, 1, Some("de".into()))
            .await
            .unwrap();
        default.assert_hits(0);
        let season = localized_season(&client, 900302, 1, None)
            .await
            .unwrap();
        assert_eq!(
            season
                .episodes
                .as_deref()
                .unwrap()[0]
                .name,
            "Episode 1"
        );
        default.assert_hits(1);
    }

    /// A replace-all refresh clears what no addon returns, so the season
    /// answer has to carry the date and overview the series tree gave the
    /// season. Without them every season lost its date and `/Shows/{id}/Seasons`
    /// came back empty.
    #[tokio::test]
    async fn full_refresh_keeps_the_season_date_from_the_series_list() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/tv/900401");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 900401,
                    "name": "Show",
                    "seasons": [{
                        "id": 9004011,
                        "name": "Season 1",
                        "season_number": 1,
                        "air_date": "2005-03-24",
                        "overview": "The first season."
                    }]
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let series = db::Media {
            kind: db::MediaKind::Series,
            title: "Show".to_string(),
            external_ids: db::ExternalIds {
                tmdb: Some(900401),
                ..Default::default()
            },
            ..Default::default()
        };
        let aired = chrono::NaiveDate::from_ymd_opt(2005, 3, 24)
            .unwrap()
            .and_hms_opt(0, 0, 0);
        // The season as the series tree builds it before its own refresh.
        let mut season = db::Media {
            kind: db::MediaKind::Season,
            title: "Season 1".to_string(),
            idx: Some(1),
            parent_id: Some(series.id),
            grandparent: Some(std::sync::Arc::new(series)),
            description: db::NonEmptyString::try_new("The first season").ok(),
            released_at: aired,
            digital_released_at: aired,
            ..Default::default()
        };

        let patch = TmdbAddon
            .meta_fetch(&season, &guard.0, &Default::default())
            .await
            .unwrap()
            .expect("season patch");
        crate::addons::clear_missing(&mut season, &patch);
        crate::addons::apply_meta(&mut season, patch, true);

        assert_eq!(season.released_at, aired);
        assert_eq!(season.digital_released_at, aired);
        assert_eq!(
            season
                .description
                .as_deref()
                .map(String::as_str),
            Some("The first season.")
        );
    }

    async fn set_user_language(ctx: &AppContext, language: &str) {
        sqlx::query(
            "UPDATE users SET configuration = json_set(COALESCE(configuration, '{}'), \
             '$.remux', json_object('metadata_language', ?))",
        )
        .bind(language)
        .execute(&ctx.db)
        .await
        .unwrap();
        ctx.store
            .delete(TRANSLATION_LANGUAGES_CACHE_KEY);
    }

    async fn stored_translations(
        ctx: &AppContext,
        media_id: Uuid,
    ) -> Vec<(String, Option<String>, Option<String>)> {
        sqlx::query_as(
            "SELECT language, title, description FROM media_translations \
             WHERE media_id = ? ORDER BY language",
        )
        .bind(media_id)
        .fetch_all(&ctx.db)
        .await
        .unwrap()
    }

    fn mock_spirited_away(tmdb: &httpmock::MockServer) {
        mock_spirited_away_after(tmdb, Duration::ZERO);
    }

    fn mock_spirited_away_after(
        tmdb: &httpmock::MockServer,
        delay: Duration,
    ) -> httpmock::Mock<'_> {
        let movie = tmdb.mock(|when, then| {
            when.path("/movie/129");
            then.status(200)
                .delay(delay)
                .json_body(serde_json::json!({
                    "id": 129,
                    "title": "Spirited Away",
                    "overview": "A girl enters the spirit world.",
                    "adult": false,
                    "original_language": "ja",
                    "genres": [{ "id": 16, "name": "Animation" }],
                    "translations": { "translations": [
                        { "iso_639_1": "es", "iso_3166_1": "ES",
                          "data": { "title": "El viaje de Chihiro", "overview": "Chihiro entra al mundo de los espíritus." } },
                        { "iso_639_1": "fr", "iso_3166_1": "FR",
                          "data": { "title": "Le Voyage de Chihiro", "overview": "Chihiro entre dans le monde des esprits." } }
                    ]}
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/genre/movie/list")
                .query_param("language", "es");
            then.status(200)
                .json_body(serde_json::json!({
                    "genres": [{ "id": 16, "name": "Animación" }]
                }));
        });
        movie
    }

    async fn refresh_spirited_away(ctx: &AppContext) -> Uuid {
        let movie = db::Media {
            id: common::stable_media_uuid(&db::MediaKind::Movie, "tmdb:129"),
            title: "Spirited Away".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                tmdb: Some(129),
                ..Default::default()
            },
            ..Default::default()
        };
        db::Media::upsert(&ctx.db, &[movie.clone()])
            .await
            .unwrap();
        ctx.addons
            .process_meta_batch(vec![movie.clone()], ctx, true, None)
            .await
            .unwrap();
        movie.id
    }

    #[tokio::test]
    async fn refresh_stores_translations_only_in_languages_users_read() {
        let tmdb = httpmock::MockServer::start();
        mock_spirited_away(&tmdb);
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        set_user_language(ctx, "es").await;

        let movie_id = refresh_spirited_away(ctx).await;

        assert_eq!(
            stored_translations(ctx, movie_id).await,
            vec![(
                "es".to_string(),
                Some("El viaje de Chihiro".to_string()),
                Some("Chihiro entra al mundo de los espíritus.".to_string())
            )],
            "only the language a user reads is kept"
        );
        let genre_id = common::stable_media_uuid(&db::MediaKind::Genre, "animation");
        assert_eq!(
            stored_translations(ctx, genre_id).await,
            vec![("es".to_string(), Some("Animación".to_string()), None)],
            "genre row keeps its identity and gains a translated name"
        );
    }

    /// Languages stored for Spirited Away after a full refresh during which
    /// the user's language changes from `before` to `during`. A `before`
    /// translation is stored first, as an earlier refresh would have.
    async fn full_refresh_changing_language(before: &str, during: &str) -> Vec<String> {
        let tmdb = httpmock::MockServer::start();
        let movie_mock = mock_spirited_away_after(&tmdb, Duration::from_millis(500));
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = guard
            .0
            .clone();
        set_user_language(&ctx, before).await;
        let movie_id = common::stable_media_uuid(&db::MediaKind::Movie, "tmdb:129");
        db::Media::upsert(
            &ctx.db,
            &[db::Media {
                id: movie_id,
                title: "Spirited Away".into(),
                kind: db::MediaKind::Movie,
                external_ids: db::ExternalIds {
                    tmdb: Some(129),
                    ..Default::default()
                },
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        if let Ok(language) = before.parse() {
            db::MediaTranslation::upsert_provider(
                &ctx.db,
                &[(
                    movie_id,
                    db::TranslatedText {
                        language,
                        title: Some("Spirited Away (earlier)".into()),
                        description: None,
                        primary_image: None,
                    },
                )],
            )
            .await
            .unwrap();
        }
        let tasks = Arc::new(
            crate::tasks::TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        let run = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                use crate::tasks::Task;
                crate::tasks::RefreshAllMetaTask
                    .run(
                        ctx,
                        tasks,
                        crate::common::ProgressReporter::new(Default::default()),
                    )
                    .await
            }
        });
        while movie_mock.hits() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        set_user_language(&ctx, during).await;
        run.await
            .unwrap()
            .unwrap();
        stored_translations(&ctx, movie_id)
            .await
            .into_iter()
            .map(|(language, ..)| language)
            .collect()
    }

    #[tokio::test]
    async fn full_refresh_goes_round_again_for_a_language_selected_mid_run() {
        assert_eq!(full_refresh_changing_language("", "es").await, vec!["es"]);
    }

    #[tokio::test]
    async fn full_refresh_prunes_a_language_deselected_mid_run() {
        assert!(
            full_refresh_changing_language("fr", "")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn refresh_without_user_languages_stores_nothing() {
        let tmdb = httpmock::MockServer::start();
        mock_spirited_away(&tmdb);
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;

        let movie_id = refresh_spirited_away(ctx).await;

        assert!(
            stored_translations(ctx, movie_id)
                .await
                .is_empty()
        );
    }

    #[test]
    fn original_language_readers_get_the_original_title() {
        let translations: sdks::tmdb::Translations = serde_json::from_value(serde_json::json!({
            "translations": [
                { "iso_639_1": "en", "iso_3166_1": "US",
                  "data": { "title": "", "overview": "Spanning the years 1945 to 1955…" } },
                { "iso_639_1": "fr", "iso_3166_1": "FR",
                  "data": { "title": "", "overview": "En 1945, à New York…" } }
            ]
        }))
        .unwrap();
        let langs: BTreeSet<MetadataLanguage> = ["en", "fr"]
            .iter()
            .map(|l| {
                l.parse()
                    .unwrap()
            })
            .collect();
        let texts = translated_texts(
            Some(&translations),
            None,
            &langs,
            "en",
            Some("The Godfather"),
        );
        let title = |tag: &str| {
            texts
                .iter()
                .find(|t| {
                    t.language
                        .as_str()
                        == tag
                })
                .and_then(|t| {
                    t.title
                        .clone()
                })
        };
        assert_eq!(title("en").as_deref(), Some("The Godfather"));
        assert_eq!(
            title("fr"),
            None,
            "other languages fall back to the server title"
        );
    }

    #[test]
    fn posters_are_picked_per_language_by_vote() {
        let images: sdks::tmdb::Images = serde_json::from_value(serde_json::json!({
            "posters": [
                { "file_path": "/en-low.jpg", "iso_639_1": "en", "vote_average": 5.0, "vote_count": 3 },
                { "file_path": "/en-high.jpg", "iso_639_1": "en", "vote_average": 5.6, "vote_count": 1 },
                { "file_path": "/es.jpg", "iso_639_1": "es", "vote_average": 9.0, "vote_count": 9 },
                { "file_path": "/none.jpg", "iso_639_1": null, "vote_average": 9.9, "vote_count": 9 }
            ]
        }))
        .unwrap();
        let lang = |l: &str| -> MetadataLanguage {
            l.parse()
                .unwrap()
        };
        assert_eq!(
            poster_in_language(Some(&images), &lang("en-gb")).as_deref(),
            Some("https://image.tmdb.org/t/p/w780/en-high.jpg")
        );
        assert_eq!(poster_in_language(Some(&images), &lang("fr")), None);
        assert_eq!(poster_in_language(None, &lang("en")), None);
    }

    #[test]
    fn detail_calls_request_images_in_active_languages() {
        let langs: BTreeSet<MetadataLanguage> = ["fr", "pt-br", "en"]
            .iter()
            .map(|l| {
                l.parse()
                    .unwrap()
            })
            .collect();
        assert_eq!(
            with_translation_image_languages(
                thumb_and_logo_languages(Some("es")),
                &langs
            ),
            "es,en,fr,pt,null"
        );
        assert_eq!(
            with_translation_image_languages(
                thumb_and_logo_languages(Some("es")),
                &BTreeSet::new()
            ),
            "es,en,null"
        );
    }

    #[tokio::test]
    async fn search_shows_user_language_titles_without_caching_them() {
        let tmdb = httpmock::MockServer::start();
        let translated = tmdb.mock(|when, then| {
            when.path("/search/movie")
                .query_param("language", "es");
            // TMDB falls back to the original title where it has no translation.
            then.status(200)
                .json_body(serde_json::json!({ "results": [
                    { "id": 478137, "title": "Kontroll", "original_title": "Kontroll", "original_language": "hu" },
                    { "id": 129, "title": "El viaje de Chihiro", "original_title": "千と千尋の神隠し" },
                    { "id": 1417, "title": "El laberinto del fauno", "original_title": "El laberinto del fauno", "original_language": "es" }
                ]}));
        });
        tmdb.mock(|when, then| {
            when.path("/search/movie")
                .query_param("language", "en");
            then.status(200)
                .json_body(serde_json::json!({ "results": [
                    { "id": 129, "title": "Spirited Away", "original_title": "千と千尋の神隠し" },
                    { "id": 478137, "title": "Control", "original_title": "Kontroll" },
                    { "id": 1417, "title": "Pan's Labyrinth", "original_title": "El laberinto del fauno" }
                ]}));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let es: MetadataLanguage = "es"
            .parse()
            .unwrap();

        // What a reader sees: the title in their language where there is one.
        let titles = |(results, mut translated): (
            Vec<db::Media>,
            HashMap<Uuid, String>,
        )|
         -> Vec<String> {
            results
                .into_iter()
                .map(|m| {
                    translated
                        .remove(&m.id)
                        .unwrap_or(m.title)
                })
                .collect()
        };
        let results = ctx
            .addons
            .search(&db::MediaKind::Movie, "chihiro", 10, ctx, None, Some(&es))
            .await
            .unwrap();
        assert_eq!(
            titles(results),
            vec!["El viaje de Chihiro", "Control", "El laberinto del fauno"],
            "an original title is kept for a reader of the original language"
        );

        let cached = ctx
            .store
            .get::<db::Media>(
                common::stable_media_uuid(&db::MediaKind::Movie, "tmdb:129")
                    .to_string(),
            )
            .expect("stub cached");
        assert_eq!(
            cached.title, "Spirited Away",
            "shared cache holds server-language text"
        );

        let results = ctx
            .addons
            .search(&db::MediaKind::Movie, "chihiro", 10, ctx, None, None)
            .await
            .unwrap();
        assert_eq!(
            titles(results),
            vec!["Spirited Away", "Control", "Pan's Labyrinth"]
        );
        translated.assert_hits(1);
    }

    #[tokio::test]
    async fn slow_translated_search_does_not_hold_up_results() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/search/movie")
                .query_param("language", "es");
            then.status(200)
                .delay(Duration::from_secs(10))
                .json_body(serde_json::json!({ "results": [
                    { "id": 129, "title": "El viaje de Chihiro", "original_title": "千と千尋の神隠し" }
                ]}));
        });
        tmdb.mock(|when, then| {
            when.path("/search/movie")
                .query_param("language", "en");
            then.status(200)
                .json_body(serde_json::json!({ "results": [
                    { "id": 129, "title": "Spirited Away", "original_title": "千と千尋の神隠し" }
                ]}));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let es: MetadataLanguage = "es"
            .parse()
            .unwrap();

        let started = std::time::Instant::now();
        let results = ctx
            .addons
            .search(&db::MediaKind::Movie, "chihiro", 10, ctx, None, Some(&es))
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(results.0[0].title, "Spirited Away");
        assert!(
            results
                .1
                .is_empty()
        );
    }

    #[tokio::test]
    async fn seasons_and_episodes_get_text_from_one_call_per_season_and_language() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/tv/1399");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 1399,
                    "name": "Game of Thrones",
                    "seasons": [{ "id": 3624, "name": "Season 1", "season_number": 1 }],
                    "season/1/episode/1/translations": { "translations": [
                        { "iso_639_1": "es", "iso_3166_1": "ES",
                          "data": { "name": "Se acerca el invierno", "overview": "Episodio uno." } }
                    ] }
                }));
        });
        let translated_season = tmdb.mock(|when, then| {
            when.path("/tv/1399/season/1")
                .query_param("language", "es");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 3624, "name": "Temporada 1", "overview": "La primera temporada.",
                    "season_number": 1,
                    "episodes": [{ "id": 63056, "name": "Se acerca el invierno",
                                   "overview": "Episodio uno.", "episode_number": 1, "season_number": 1 }]
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/tv/1399/season/1")
                .query_param("language", "en");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 3624, "name": "Season 1", "season_number": 1,
                    "episodes": [{ "id": 63056, "name": "Winter Is Coming",
                                   "overview": "Episode one.", "episode_number": 1, "season_number": 1 }]
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        set_user_language(ctx, "es").await;
        let config = db::Settings::get_config_or_default(&ctx.db).await;

        let series = Arc::new(db::Media {
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                tmdb: Some(1399),
                ..Default::default()
            },
            ..Default::default()
        });
        let season = db::Media {
            kind: db::MediaKind::Season,
            idx: Some(1),
            grandparent: Some(Arc::clone(&series)),
            ..Default::default()
        };
        let episode = db::Media {
            kind: db::MediaKind::Episode,
            idx: Some(1),
            parent_idx: Some(1),
            grandparent: Some(series),
            ..Default::default()
        };

        let es = |patch: db::Media| {
            patch
                .translations
                .into_iter()
                .map(|t| {
                    (
                        t.language
                            .to_string(),
                        t.title,
                        t.description,
                    )
                })
                .collect::<Vec<_>>()
        };
        let season_patch = fetch_tmdb_meta(&season, ctx, &config)
            .await
            .unwrap()
            .expect("season patch");
        assert_eq!(
            es(season_patch),
            vec![(
                "es".to_string(),
                Some("Temporada 1".to_string()),
                Some("La primera temporada.".to_string())
            )]
        );
        let episode_patch = fetch_tmdb_meta(&episode, ctx, &config)
            .await
            .unwrap()
            .expect("episode patch");
        assert_eq!(episode_patch.title, "Winter Is Coming");
        assert_eq!(
            es(episode_patch),
            vec![(
                "es".to_string(),
                Some("Se acerca el invierno".to_string()),
                Some("Episodio uno.".to_string())
            )]
        );
        translated_season.assert_hits(1);
    }

    // The SDK's HTTP cache is process-wide and keyed on the url, and httpmock
    // pools its servers (so a port, and with it a url, is reused from test to
    // test). Each test that mocks person credits therefore uses its own
    // person id (31, 32 here and 33 in api::items) so no two share a url.
    #[tokio::test]
    async fn person_credits_list_unstored_titles_once_newest_first() {
        let tmdb = httpmock::MockServer::start();
        let credits = tmdb.mock(|when, then| {
            when.path("/person/31/combined_credits");
            then.status(200)
                .json_body(serde_json::json!({
                    "cast": [
                        { "id": 13, "media_type": "movie", "title": "Forrest Gump", "release_date": "1994-06-23", "popularity": 50.0 },
                        { "id": 129, "media_type": "movie", "title": "Spirited Away", "release_date": "2001-07-20", "popularity": 40.0 },
                        { "id": 4, "media_type": "tv", "name": "Late Show", "first_air_date": "2015-09-08", "genre_ids": [10767, 35] },
                        { "id": 4613, "media_type": "tv", "name": "Band of Brothers", "first_air_date": "2001-09-09", "genre_ids": [18], "popularity": 30.0 },
                        { "id": 9, "media_type": "movie", "title": "Announced", "release_date": "", "popularity": 1.0 },
                        { "id": 77, "media_type": "movie", "title": "Adult", "adult": true, "release_date": "2010-01-01", "popularity": 60.0 }
                    ],
                    "crew": [
                        { "id": 13, "media_type": "movie", "title": "Forrest Gump", "release_date": "1994-06-23", "popularity": 50.0 }
                    ]
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let stored = db::Media {
            id: common::stable_media_uuid(&db::MediaKind::Movie, "tmdb:129"),
            title: "Spirited Away".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                tmdb: Some(129),
                ..Default::default()
            },
            ..Default::default()
        };
        db::Media::upsert(&ctx.db, &[stored])
            .await
            .unwrap();
        let person = db::Media {
            id: Uuid::new_v4(),
            title: "Tom Hanks".into(),
            kind: db::MediaKind::Person,
            external_ids: db::ExternalIds {
                tmdb: Some(31),
                ..Default::default()
            },
            ..Default::default()
        };
        // Linked to the person, so their page lists it from the library.
        link_person(
            ctx,
            &person,
            common::stable_media_uuid(&db::MediaKind::Movie, "tmdb:129"),
        )
        .await;

        let titles = |credits: Vec<db::Media>| -> Vec<String> {
            credits
                .into_iter()
                .map(|m| m.title)
                .collect()
        };
        let first = ctx
            .addons
            .person_credits(&person, ctx, None, None)
            .await
            .0;
        assert_eq!(
            titles(first),
            vec!["Band of Brothers", "Forrest Gump", "Announced"],
            "stored titles, talk shows and adult titles are left out"
        );
        let again = ctx
            .addons
            .person_credits(&person, ctx, None, None)
            .await
            .0;
        assert_eq!(again.len(), 3);
        credits.assert_hits(1);

        let unknown = db::Media {
            external_ids: db::ExternalIds::default(),
            ..person
        };
        assert!(
            ctx.addons
                .person_credits(&unknown, ctx, None, None)
                .await
                .0
                .is_empty()
        );
    }

    #[tokio::test]
    async fn person_credits_show_titles_in_the_readers_language() {
        let tmdb = httpmock::MockServer::start();
        let translated = tmdb.mock(|when, then| {
            when.path("/person/32/combined_credits")
                .query_param("language", "es");
            then.status(200)
                .json_body(serde_json::json!({ "cast": [
                    { "id": 13, "media_type": "movie", "title": "Forrest Gump", "release_date": "1994-06-23", "popularity": 50.0 },
                    { "id": 4613, "media_type": "tv", "name": "Hermanos de sangre", "first_air_date": "2001-09-09", "popularity": 30.0 }
                ]}));
        });
        tmdb.mock(|when, then| {
            when.path("/person/32/combined_credits")
                .query_param("language", "en");
            then.status(200)
                .json_body(serde_json::json!({ "cast": [
                    { "id": 13, "media_type": "movie", "title": "Forrest Gump", "release_date": "1994-06-23", "popularity": 50.0 },
                    { "id": 4613, "media_type": "tv", "name": "Band of Brothers", "first_air_date": "2001-09-09", "popularity": 30.0 }
                ]}));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let person = db::Media {
            id: Uuid::new_v4(),
            title: "Tom Hanks".into(),
            kind: db::MediaKind::Person,
            external_ids: db::ExternalIds {
                tmdb: Some(32),
                ..Default::default()
            },
            ..Default::default()
        };
        let es: MetadataLanguage = "es"
            .parse()
            .unwrap();

        let (credits, titles) = ctx
            .addons
            .person_credits(&person, ctx, None, Some(&es))
            .await;
        let band = common::stable_media_uuid(&db::MediaKind::Series, "tmdb:4613");
        // The stub keeps the server-language title; the reader sees theirs.
        assert!(
            credits
                .iter()
                .any(|m| m.id == band && m.title == "Band of Brothers")
        );
        assert_eq!(
            titles,
            HashMap::from([(band, "Hermanos de sangre".to_string())])
        );
        translated.assert_hits(1);
    }

    async fn link_person(ctx: &AppContext, person: &db::Media, title_id: Uuid) {
        // A bare row: the relation only needs the person to exist.
        sqlx::query("INSERT OR IGNORE INTO media (id, title, kind, created_at, updated_at) VALUES (?, ?, ?, datetime(), datetime())")
            .bind(person.id)
            .bind(&person.title)
            .bind(&person.kind)
            .execute(&ctx.db)
            .await
            .unwrap();
        db::MediaRelation::upsert(
            &ctx.db,
            &[db::MediaRelation {
                left_media_id: title_id,
                right_media_id: person.id,
                ..Default::default()
            }],
        )
        .await
        .unwrap();
    }

    /// Only the stored titles linked to the person are listed from the
    /// library. A show they only guested on is linked through its episode,
    /// so the page lists the show itself here, as the stored row.
    #[tokio::test]
    async fn person_credits_keep_stored_titles_the_person_isnt_linked_to() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/person/36/combined_credits");
            then.status(200)
                .json_body(serde_json::json!({ "cast": [
                    { "id": 3601, "media_type": "movie", "title": "Starring Role", "release_date": "2000-01-01", "popularity": 50.0 },
                    { "id": 3602, "media_type": "tv", "name": "Guest Show", "first_air_date": "2010-01-01", "popularity": 40.0 },
                    { "id": 3603, "media_type": "movie", "title": "Not Stored", "release_date": "2005-01-01", "popularity": 30.0 }
                ]}));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let stored = |kind: db::MediaKind, tmdb: i64, title: &str| db::Media {
            id: common::stable_media_uuid(&kind, &format!("tmdb:{tmdb}")),
            title: title.into(),
            kind,
            external_ids: db::ExternalIds {
                tmdb: Some(tmdb),
                ..Default::default()
            },
            ..Default::default()
        };
        let movie = stored(db::MediaKind::Movie, 3601, "Starring Role");
        let show = stored(db::MediaKind::Series, 3602, "Guest Show (library)");
        let episode = db::Media {
            id: Uuid::new_v4(),
            title: "Pilot".into(),
            kind: db::MediaKind::Episode,
            parent_id: Some(show.id),
            grandparent_id: Some(show.id),
            idx: Some(1),
            parent_idx: Some(1),
            ..Default::default()
        };
        db::Media::upsert(&ctx.db, &[movie.clone(), show.clone(), episode.clone()])
            .await
            .unwrap();
        let person = db::Media {
            id: Uuid::new_v4(),
            title: "Guest Star".into(),
            kind: db::MediaKind::Person,
            external_ids: db::ExternalIds {
                tmdb: Some(36),
                ..Default::default()
            },
            ..Default::default()
        };
        link_person(ctx, &person, movie.id).await;
        link_person(ctx, &person, episode.id).await;

        let credits = ctx
            .addons
            .person_credits(&person, ctx, None, None)
            .await
            .0;
        let listed: Vec<(Uuid, &str)> = credits
            .iter()
            .map(|m| {
                (
                    m.id,
                    m.title
                        .as_str(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            vec![
                (show.id, "Guest Show (library)"),
                (
                    common::stable_media_uuid(&db::MediaKind::Movie, "tmdb:3603"),
                    "Not Stored"
                ),
            ],
            "the linked movie is left out, the guest show is the stored row"
        );
    }

    /// The actors a patch credits, as (TMDB id, character), in weight order.
    fn credited_actors(patch: &db::Media) -> Vec<(i64, Option<String>)> {
        let mut actors: Vec<_> = patch
            .relations
            .iter()
            .flatten()
            .filter(|(rel, _)| rel.role == Some(db::RelationRole::Actor))
            .collect();
        actors.sort_by_key(|(rel, _)| rel.weight);
        actors
            .into_iter()
            .map(|(rel, person)| {
                (
                    person
                        .external_ids
                        .tmdb
                        .unwrap(),
                    rel.character
                        .clone(),
                )
            })
            .collect()
    }

    /// A series is credited with everyone who was in it, not only the latest
    /// season's cast: the ones in the most episodes first, each with the
    /// character they played most, at most `series_cast_limit` (50 by default) of them. The crew
    /// still comes from `credits`.
    #[tokio::test]
    async fn series_cast_comes_from_every_season() {
        let tmdb = httpmock::MockServer::start();
        let mut aggregate_cast = vec![
            serde_json::json!({
                "id": 1, "name": "Left After Season One", "order": 7,
                "total_episode_count": 24,
                "roles": [
                    { "character": "Cameo", "episode_count": 1 },
                    { "character": "Lead", "episode_count": 23 }
                ]
            }),
            serde_json::json!({
                "id": 2, "name": "Still Here", "order": 0,
                "total_episode_count": 10,
                "roles": [{ "character": "Friend", "episode_count": 10 }]
            }),
        ];
        aggregate_cast.extend((100..160).map(|id| {
            serde_json::json!({
                "id": id, "name": format!("Guest {id}"), "order": id,
                "total_episode_count": 1,
                "roles": [{ "character": "", "episode_count": 1 }]
            })
        }));
        let detail = tmdb.mock(|when, then| {
            when.path("/tv/2002")
                .matches(|req| {
                    req.query_params
                        .as_ref()
                        .is_some_and(|q| {
                            q.iter()
                                .any(|(k, v)| {
                                    k == "append_to_response"
                                        && v.split(',')
                                            .any(|p| p == "aggregate_credits")
                                })
                        })
                });
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 2002,
                    "name": "Show",
                    "credits": {
                        "cast": [{ "id": 2, "name": "Still Here", "character": "Friend", "order": 0 }],
                        "crew": [{ "id": 9, "name": "Boss", "job": "Executive Producer", "department": "Production" }]
                    },
                    "aggregate_credits": { "cast": aggregate_cast, "crew": [] }
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let media = db::Media {
            kind: db::MediaKind::Series,
            title: "Show".to_string(),
            external_ids: db::ExternalIds {
                tmdb: Some(2002),
                ..Default::default()
            },
            ..Default::default()
        };

        let patch = TmdbAddon
            .meta_fetch(&media, &guard.0, &Default::default())
            .await
            .unwrap()
            .expect("series patch");

        detail.assert_hits(1);
        let actors = credited_actors(&patch);
        assert_eq!(actors.len(), 50);
        assert_eq!(
            actors[..3],
            [
                (1, Some("Lead".to_string())),
                (2, Some("Friend".to_string())),
                (100, None),
            ]
        );
        assert!(
            patch
                .relations
                .iter()
                .flatten()
                .any(|(rel, person)| {
                    rel.role == Some(db::RelationRole::Producer)
                        && person
                            .external_ids
                            .tmdb
                            == Some(9)
                })
        );
    }

    /// `series_cast_limit` sets how many actors a series keeps; 0 keeps all.
    #[test]
    fn series_cast_limit_is_configurable() {
        let aggregate = sdks::tmdb::AggregateCredits {
            cast: (1..=80)
                .map(|id| sdks::tmdb::AggregateCastMember {
                    id,
                    name: format!("Actor {id}"),
                    total_episode_count: 100 - id,
                    order: id as i32,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let count = |cfg: sdks::remux::ServerConfiguration| {
            series_credits(None, Some(&aggregate), cfg.series_cast_limit())
                .unwrap()
                .cast
                .len()
        };
        let with = |n| sdks::remux::ServerConfiguration {
            series_cast_limit: n,
            ..Default::default()
        };
        assert_eq!(count(Default::default()), 50);
        assert_eq!(count(with(Some(10))), 10);
        assert_eq!(count(with(Some(0))), 80);
        assert_eq!(count(with(Some(500))), 80);
    }

    /// The cap is per kind: a person with many popular series still gets up
    /// to 200 movies, the most popular ones.
    #[test]
    fn person_credits_are_capped_per_kind() {
        let credits: sdks::tmdb::PersonCombinedCredits =
            serde_json::from_value(serde_json::json!({
                "cast": (1..=300)
                    .map(|id| serde_json::json!({
                        "id": id, "media_type": "tv", "name": format!("Show {id}"),
                        "first_air_date": "2000-01-01", "popularity": 2000 - id,
                    }))
                    .chain((1..=250).map(|id| serde_json::json!({
                        "id": id, "media_type": "movie", "title": format!("Movie {id}"),
                        "release_date": "2000-01-01", "popularity": 1000 - id,
                    })))
                    .collect::<Vec<_>>()
            }))
            .unwrap();
        let stubs = person_credit_stubs(&credits);
        let movies: Vec<_> = stubs
            .iter()
            .filter(|m| m.kind == db::MediaKind::Movie)
            .collect();
        assert_eq!(movies.len(), 200);
        assert_eq!(stubs.len() - movies.len(), 200, "series");
        assert!(
            movies
                .iter()
                .all(|m| m
                    .external_ids
                    .tmdb
                    .is_some_and(|id| id <= 200)),
            "the most popular movies"
        );
    }

    /// Without an aggregate cast a series keeps the cast from `credits`.
    #[test]
    fn series_credits_fall_back_to_credits() {
        let credits = sdks::tmdb::Credits {
            cast: vec![sdks::tmdb::CastMember {
                id: 2,
                name: "Still Here".into(),
                ..Default::default()
            }],
            crew: vec![],
        };
        for aggregate in [None, Some(sdks::tmdb::AggregateCredits::default())] {
            let got =
                series_credits(Some(&credits), aggregate.as_ref(), Some(50)).unwrap();
            assert_eq!(
                got.cast
                    .iter()
                    .map(|c| c.id)
                    .collect::<Vec<_>>(),
                vec![2]
            );
        }
        assert!(series_credits(None, None, Some(50)).is_none());
    }

    /// An episode is credited with its guest stars from the season answer
    /// its refresh already reads.
    #[tokio::test]
    async fn episodes_get_their_guest_stars() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/tv/2003/season/1");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 1,
                    "name": "Season 1",
                    "season_number": 1,
                    "episodes": [
                        {
                            "id": 11, "name": "Pilot", "episode_number": 1, "season_number": 1,
                            "guest_stars": [
                                { "id": 7, "name": "Visitor", "character": "Paul", "order": 510 },
                                { "id": 8, "name": "Neighbour", "character": "Ann", "order": 500 }
                            ]
                        },
                        { "id": 12, "name": "Two", "episode_number": 2, "season_number": 1, "guest_stars": [] }
                    ]
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let series = db::Media {
            kind: db::MediaKind::Series,
            title: "Show".to_string(),
            external_ids: db::ExternalIds {
                tmdb: Some(2003),
                ..Default::default()
            },
            ..Default::default()
        };
        let episode = |idx| db::Media {
            kind: db::MediaKind::Episode,
            title: "Episode".to_string(),
            parent_idx: Some(1),
            idx: Some(idx),
            grandparent: Some(std::sync::Arc::new(series.clone())),
            ..Default::default()
        };

        let pilot = TmdbAddon
            .meta_fetch(&episode(1), &guard.0, &Default::default())
            .await
            .unwrap()
            .expect("episode patch");
        let two = TmdbAddon
            .meta_fetch(&episode(2), &guard.0, &Default::default())
            .await
            .unwrap()
            .expect("episode patch");

        assert_eq!(
            credited_actors(&pilot),
            vec![(8, Some("Ann".to_string())), (7, Some("Paul".to_string()))]
        );
        assert!(
            two.relations
                .is_none()
        );
    }

    /// An episode's directors and writers come from the season answer its
    /// refresh already reads; other crew jobs are left out.
    #[tokio::test]
    async fn episodes_get_their_directors_and_writers() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/tv/2004/season/1");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 1,
                    "name": "Season 1",
                    "season_number": 1,
                    "episodes": [
                        {
                            "id": 11, "name": "Pilot", "episode_number": 1, "season_number": 1,
                            "crew": [
                                { "id": 21, "name": "Dana", "job": "Director", "department": "Directing" },
                                { "id": 22, "name": "Wes", "job": "Writer", "department": "Writing" },
                                { "id": 22, "name": "Wes", "job": "Screenplay", "department": "Writing" },
                                { "id": 23, "name": "Tess", "job": "Teleplay", "department": "Writing" },
                                { "id": 24, "name": "Ed", "job": "Editor", "department": "Editing" },
                                { "id": 25, "name": "Pat", "job": "Producer", "department": "Production" }
                            ]
                        },
                        { "id": 12, "name": "Two", "episode_number": 2, "season_number": 1, "crew": [] }
                    ]
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let series = db::Media {
            kind: db::MediaKind::Series,
            title: "Show".to_string(),
            external_ids: db::ExternalIds {
                tmdb: Some(2004),
                ..Default::default()
            },
            ..Default::default()
        };
        let episode = |idx| db::Media {
            kind: db::MediaKind::Episode,
            title: "Episode".to_string(),
            parent_idx: Some(1),
            idx: Some(idx),
            grandparent: Some(std::sync::Arc::new(series.clone())),
            ..Default::default()
        };
        let pilot = TmdbAddon
            .meta_fetch(&episode(1), &guard.0, &Default::default())
            .await
            .unwrap()
            .expect("episode patch");
        let two = TmdbAddon
            .meta_fetch(&episode(2), &guard.0, &Default::default())
            .await
            .unwrap()
            .expect("episode patch");

        let mut crew: Vec<_> = pilot
            .relations
            .iter()
            .flatten()
            .map(|(rel, person)| {
                (
                    person
                        .external_ids
                        .tmdb
                        .unwrap(),
                    rel.role
                        .unwrap(),
                )
            })
            .collect();
        crew.sort_by_key(|(id, _)| *id);
        assert_eq!(
            crew,
            vec![
                (21, db::RelationRole::Director),
                (22, db::RelationRole::Writer),
                (23, db::RelationRole::Writer),
            ]
        );
        assert!(
            two.relations
                .is_none()
        );
    }

    /// Whether a request's query appends `part` to its answer.
    fn appends(query: &Option<Vec<(String, String)>>, part: &str) -> bool {
        query
            .as_ref()
            .is_some_and(|q| {
                q.iter()
                    .any(|(k, v)| {
                        k == "append_to_response"
                            && v.split(',')
                                .any(|p| p.contains(part))
                    })
            })
    }

    fn season_of_ten(language: &str) -> serde_json::Value {
        let episodes: Vec<_> = (1..=10)
            .map(|n| {
                serde_json::json!({
                    "id": 7_100 + n,
                    "name": format!("{language} episode {n}"),
                    "overview": format!("{language} overview {n}"),
                    "air_date": format!("2020-01-{n:02}"),
                    "episode_number": n,
                    "season_number": 1,
                    "runtime": 42,
                    "still_path": format!("/still{n}.jpg"),
                    "crew": [{ "id": 90, "name": "Director", "job": "Director", "department": "Directing" }],
                    "guest_stars": if n == 1 {
                        serde_json::json!([{ "id": 91, "name": "Visitor", "character": "Paul", "order": 500 }])
                    } else {
                        serde_json::json!([])
                    }
                })
            })
            .collect();
        serde_json::json!({
            "id": 7_001,
            "name": format!("{language} season 1"),
            "overview": format!("{language} season overview"),
            "season_number": 1,
            "air_date": "2020-01-01",
            "episodes": episodes,
        })
    }

    /// A full refresh of a series with one season of ten episodes, as Refresh
    /// All Metadata runs it, counted per TMDB endpoint. Every episode's text,
    /// still, date and guest stars are in the season answer, so the episodes
    /// cost no call of their own.
    #[tokio::test]
    async fn a_full_series_refresh_asks_tmdb_per_season_not_per_episode() {
        let tmdb = httpmock::MockServer::start();
        let series_json = serde_json::json!({
            "id": 7_000,
            "name": "Show",
            "overview": "A show.",
            "status": "Ended",
            "original_language": "en",
            "seasons": [{ "id": 7_001, "name": "Season 1", "season_number": 1, "air_date": "2020-01-01" }],
            // No IMDb id: Cinemeta, asked by it, is not mocked here.
            "external_ids": { "tvdb_id": 7000 },
        });
        let series_detail = tmdb.mock(|when, then| {
            when.path("/tv/7000")
                .matches(|req| !appends(&req.query_params, "episode/"));
            then.status(200)
                .json_body(series_json.clone());
        });
        let episode_ids = tmdb.mock(|when, then| {
            when.path("/tv/7000")
                .matches(|req| appends(&req.query_params, "/external_ids"));
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 7_000,
                    "name": "Show",
                    "season/1/episode/1/external_ids": { "imdb_id": "tt7000001", "tvdb_id": 7001 },
                }));
        });
        let episode_translations = tmdb.mock(|when, then| {
            when.path("/tv/7000")
                .matches(|req| appends(&req.query_params, "/translations"));
            let mut answer = serde_json::json!({ "id": 7_000, "name": "Show" });
            for n in 1..=10 {
                answer[format!("season/1/episode/{n}/translations")] = serde_json::json!({
                    "translations": [{ "iso_639_1": "es", "iso_3166_1": "ES", "data": {
                        "name": format!("es episode {n}"),
                        "overview": format!("es overview {n}")
                    } }]
                });
            }
            then.status(200)
                .json_body(answer);
        });
        let season_en = tmdb.mock(|when, then| {
            when.path("/tv/7000/season/1")
                .query_param("language", "en")
                .query_param("append_to_response", "external_ids");
            let mut season = season_of_ten("en");
            season["external_ids"] = serde_json::json!({ "tvdb_id": 70001 });
            then.status(200)
                .json_body(season);
        });
        let season_es = tmdb.mock(|when, then| {
            when.path("/tv/7000/season/1")
                .query_param("language", "es");
            then.status(200)
                .json_body(season_of_ten("es"));
        });
        let season_ids = tmdb.mock(|when, then| {
            when.path("/tv/7000/season/1/external_ids");
            then.status(200)
                .json_body(serde_json::json!({ "id": 7_001, "tvdb_id": 70001 }));
        });
        let providers = tmdb.mock(|when, then| {
            when.path("/tv/7000/watch/providers");
            then.status(200)
                .json_body(serde_json::json!({ "id": 7_000, "results": {} }));
        });
        let episode_calls = tmdb.mock(|when, then| {
            when.path_matches(
                regex::Regex::new(r"^/tv/7000/season/1/episode/").unwrap(),
            );
            then.status(404);
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        set_user_language(ctx, "es").await;
        let series = db::Media {
            id: common::stable_media_uuid(&db::MediaKind::Series, "tmdb:7000"),
            title: "Show".into(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                tmdb: Some(7_000),
                ..Default::default()
            },
            ..Default::default()
        };
        db::Media::upsert(&ctx.db, &[series.clone()])
            .await
            .unwrap();

        ctx.addons
            .process_meta_batch(vec![series.clone()], ctx, true, None)
            .await
            .unwrap();

        // Per season: the season with its ids, the season in each language
        // users read, and the episodes' ids and translations twenty at a time.
        // Nothing per episode.
        assert_eq!(
            [
                ("season", season_en.hits()),
                ("season in es", season_es.hits()),
                ("season ids", season_ids.hits()),
                ("episode ids", episode_ids.hits()),
                ("episode translations", episode_translations.hits()),
                ("episode", episode_calls.hits()),
            ],
            [
                ("season", 1),
                ("season in es", 1),
                ("season ids", 0),
                ("episode ids", 1),
                ("episode translations", 1),
                ("episode", 0),
            ]
        );
        assert!(series_detail.hits() > 0);
        assert!(providers.hits() > 0);
        let season_tvdb: Option<i64> = sqlx::query_scalar(
            "SELECT json_extract(external_ids, '$.tvdb') FROM media WHERE kind = 'season'",
        )
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(season_tvdb, Some(70001));
        let episodes: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(
            "SELECT id, title, description FROM media WHERE kind = 'episode' ORDER BY idx",
        )
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(episodes.len(), 10);
        assert_eq!(episodes[0].1, "en episode 1");
        assert_eq!(
            episodes[0]
                .2
                .as_deref(),
            Some("en overview 1")
        );
        assert_eq!(
            stored_translations(ctx, episodes[0].0).await,
            vec![(
                "es".to_string(),
                Some("es episode 1".to_string()),
                Some("es overview 1".to_string())
            )]
        );
        let guests: Vec<(Option<String>,)> = sqlx::query_as(
            "SELECT character FROM media_relations WHERE left_media_id = ? AND role = 'actor'",
        )
        .bind(episodes[0].0)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(guests, vec![(Some("Paul".to_string()),)]);
        let episode_tvdb: Option<i64> = sqlx::query_scalar(
            "SELECT json_extract(external_ids, '$.tvdb') FROM media WHERE id = ?",
        )
        .bind(episodes[0].0)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(episode_tvdb, Some(7001));
    }

    /// A full store still takes the season just fetched, however often the
    /// seasons in it were read: the least recently used one makes room. The
    /// shared response cache's TinyLFU admission turned it away instead.
    #[test]
    fn a_full_season_store_keeps_the_season_just_fetched() {
        let season = |id: i64| {
            Arc::new(sdks::tmdb::Season {
                id,
                episodes: Some(vec![sdks::tmdb::Episode::default()]),
                ..Default::default()
            })
        };
        let store = season_store(10);
        for id in 0..5 {
            store.insert(id.to_string(), Held::Season(season(id)));
            for _ in 0..20 {
                assert!(
                    store
                        .get(&id.to_string())
                        .is_some()
                );
            }
        }
        store.run_pending_tasks();

        store.insert("new".to_string(), Held::Season(season(99)));
        store.run_pending_tasks();

        assert_eq!(
            store
                .get("new")
                .and_then(|held| match held {
                    Held::Season(season) => Some(season.id),
                    Held::SeriesSeasons(_) | Held::EpisodeTranslations(_) => None,
                }),
            Some(99)
        );
        assert_eq!(store.entry_count(), 5);
    }

    /// A full series refresh asks TMDB for the series' details once. The
    /// series tree and the season refresh take the season list from that
    /// answer instead of asking for the plain details again, and the series,
    /// its season and its episodes are stored as before.
    #[tokio::test]
    async fn a_full_series_refresh_asks_tmdb_for_the_series_details_once() {
        fn appended(req: &httpmock::prelude::HttpMockRequest) -> String {
            req.query_params
                .iter()
                .flatten()
                .find(|(k, _)| k == "append_to_response")
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        }
        let tmdb = httpmock::MockServer::start();
        let series_json = serde_json::json!({
            "id": 7_100,
            "name": "Show",
            "overview": "A show.",
            "status": "Ended",
            "first_air_date": "2020-01-01",
            "original_language": "en",
            "seasons": [{
                "id": 7_101,
                "name": "Season 1",
                "season_number": 1,
                "air_date": "2020-01-01",
                "overview": "The first season."
            }],
            // No IMDb id: Cinemeta, asked by it, is not mocked here.
            "external_ids": { "tvdb_id": 7100 },
        });
        let full_details = tmdb.mock(|when, then| {
            when.path("/tv/7100")
                .matches(|req| appended(req).contains("aggregate_credits"));
            then.status(200)
                .json_body(series_json.clone());
        });
        let plain_details = tmdb.mock(|when, then| {
            when.path("/tv/7100")
                .matches(|req| {
                    let appended = appended(req);
                    appended.contains("content_ratings")
                        && !appended.contains("aggregate_credits")
                });
            then.status(200)
                .json_body(series_json.clone());
        });
        tmdb.mock(|when, then| {
            when.path("/tv/7100")
                .matches(|req| {
                    let appended = appended(req);
                    appended == "external_ids" || appended.contains("episode/")
                });
            then.status(200)
                .json_body(serde_json::json!({ "id": 7_100, "name": "Show" }));
        });
        tmdb.mock(|when, then| {
            when.path("/tv/7100/season/1");
            // The season's ids come with it.
            let mut season = season_json(&[
                (1, "Episode 1", "The first episode."),
                (2, "Episode 2", "The second episode."),
            ]);
            season["external_ids"] = serde_json::json!({ "tvdb_id": 71001 });
            then.status(200)
                .json_body(season);
        });
        tmdb.mock(|when, then| {
            when.path("/tv/7100/watch/providers");
            then.status(200)
                .json_body(serde_json::json!({ "id": 7_100, "results": {} }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let series = db::Media {
            id: common::stable_media_uuid(&db::MediaKind::Series, "tmdb:7100"),
            title: "Show".into(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                tmdb: Some(7_100),
                ..Default::default()
            },
            ..Default::default()
        };
        db::Media::upsert(&ctx.db, &[series.clone()])
            .await
            .unwrap();

        ctx.addons
            .process_meta_batch(vec![series.clone()], ctx, true, None)
            .await
            .unwrap();

        type Stored = (String, Option<String>, Option<String>, Option<i64>);
        let stored = |kind: &'static str| {
            sqlx::query_as::<_, Stored>(
                "SELECT title, description, date(released_at), \
                 json_extract(external_ids, '$.tvdb') FROM media WHERE kind = ? ORDER BY idx",
            )
            .bind(kind)
            .fetch_all(&ctx.db)
        };
        assert_eq!(
            stored("series")
                .await
                .unwrap(),
            vec![(
                "Show".to_string(),
                Some("A show.".to_string()),
                Some("2020-01-01".to_string()),
                Some(7100)
            )]
        );
        assert_eq!(
            stored("season")
                .await
                .unwrap(),
            vec![(
                "Season 1".to_string(),
                Some("The first season.".to_string()),
                Some("2020-01-01".to_string()),
                Some(71001)
            )]
        );
        let episodes = stored("episode")
            .await
            .unwrap();
        assert_eq!(
            episodes
                .iter()
                .map(|(title, description, ..)| (
                    title.as_str(),
                    description.as_deref()
                ))
                .collect::<Vec<_>>(),
            vec![
                ("Episode 1", Some("The first episode.")),
                ("Episode 2", Some("The second episode."))
            ]
        );
        assert_eq!(
            [
                ("full details", full_details.hits()),
                ("plain details", plain_details.hits()),
            ],
            [("full details", 1), ("plain details", 0)]
        );
    }

    /// Mocks a series' TMDB seasons, given as number and episode count, with
    /// a "Seasons" group "g" in its details. An episode's TMDB id is its
    /// season times 100 plus its number.
    fn mock_series_with_group(
        tmdb: &httpmock::MockServer,
        series_id: i64,
        seasons: &[(i64, i64)],
    ) {
        for &(number, count) in seasons {
            tmdb.mock(|when, then| {
                when.path(format!("/tv/{series_id}/season/{number}"));
                then.status(200)
                    .json_body(serde_json::json!({
                        "id": number, "season_number": number, "name": "Season",
                        "episodes": (1..=count).map(|e| serde_json::json!({
                            "id": number * 100 + e,
                            "name": format!("TMDB S{number}E{e}"),
                            "overview": "Text.",
                            "season_number": number,
                            "episode_number": e
                        })).collect::<Vec<_>>()
                    }));
            });
        }
        tmdb.mock(|when, then| {
            when.path(format!("/tv/{series_id}"));
            then.status(200)
                .json_body(serde_json::json!({
                    "id": series_id,
                    "name": "Show",
                    "status": "Ended",
                    "seasons": seasons.iter().map(|(number, count)| serde_json::json!({
                        "id": number, "name": format!("Season {number}"),
                        "season_number": number, "episode_count": count
                    })).collect::<Vec<_>>(),
                    "episode_groups": { "results": [{ "id": "g", "name": "Seasons" }] }
                }));
        });
    }

    /// A stored series with these episodes, each as its shown season and
    /// number and its TMDB id, and the ids of their rows.
    async fn seed_series(
        ctx: &AppContext,
        series_id: i64,
        episodes: &[(i64, i64, i64)],
    ) -> (db::Media, Vec<Uuid>) {
        let anchor = format!("tmdb:{series_id}");
        let series = db::Media {
            id: common::stable_media_uuid(&db::MediaKind::Series, &anchor),
            title: "Show".into(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                tmdb: Some(series_id),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut rows = vec![series.clone()];
        let seasons: std::collections::BTreeSet<i64> = episodes
            .iter()
            .map(|e| e.0)
            .collect();
        rows.extend(
            seasons
                .into_iter()
                .map(|season| db::Media {
                    id: db::Media::season_id(&anchor, season),
                    title: format!("Season {season}"),
                    kind: db::MediaKind::Season,
                    idx: Some(season),
                    parent_id: Some(series.id),
                    grandparent_id: Some(series.id),
                    ..Default::default()
                }),
        );
        let mut ids = Vec::new();
        for &(season, number, tmdb) in episodes {
            let id = db::Media::episode_id(&anchor, season, number);
            ids.push(id);
            rows.push(db::Media {
                id,
                title: format!("Stored {tmdb}"),
                kind: db::MediaKind::Episode,
                idx: Some(number),
                parent_idx: Some(season),
                parent_id: Some(db::Media::season_id(&anchor, season)),
                grandparent_id: Some(series.id),
                external_ids: db::ExternalIds {
                    tmdb: Some(tmdb),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        for row in &rows {
            db::Media::upsert(&ctx.db, std::slice::from_ref(row))
                .await
                .unwrap();
        }
        (series, ids)
    }

    /// The stored episodes as shown season, number and TMDB id.
    async fn stored_episodes(ctx: &AppContext) -> Vec<(i64, i64, i64)> {
        sqlx::query_as(
            "SELECT parent_idx, idx, json_extract(external_ids, '$.tmdb') FROM media \
             WHERE kind = 'episode' ORDER BY parent_idx, idx",
        )
        .fetch_all(&ctx.db)
        .await
        .unwrap()
    }

    /// While TMDB can't say how a split series is split, a refresh leaves its
    /// seasons alone instead of moving everything back to season 1.
    #[tokio::test]
    async fn a_failed_episode_group_call_leaves_the_split_seasons_alone() {
        let tmdb = httpmock::MockServer::start();
        mock_series_with_group(&tmdb, 7_200, &[(1, 4)]);
        // Not a 5xx, which the client would retry for seconds.
        let group = tmdb.mock(|when, then| {
            when.path("/tv/episode_group/g");
            then.status(403);
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let before = [(1, 1, 101), (1, 2, 102), (2, 1, 103), (2, 2, 104)];
        let (series, _) = seed_series(ctx, 7_200, &before).await;

        ctx.addons
            .process_meta_batch(vec![series], ctx, true, None)
            .await
            .unwrap();

        assert!(group.hits() > 0);
        assert_eq!(stored_episodes(ctx).await, before);
    }

    /// The same for a season refreshed while the series' details fail: its
    /// number alone could name another season at TMDB.
    #[tokio::test]
    async fn a_failed_series_call_fails_the_season_listing() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/tv/7201");
            then.status(403);
        });
        let season_call = tmdb.mock(|when, then| {
            when.path("/tv/7201/season/1");
            then.status(200)
                .json_body(season_json(&[(1, "Episode 1", "Text.")]));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let (series, _) = seed_series(ctx, 7_201, &[]).await;
        let season = db::Media {
            kind: db::MediaKind::Season,
            idx: Some(1),
            parent_id: Some(series.id),
            grandparent: Some(Arc::new(series)),
            ..Default::default()
        };

        assert!(
            tmdb_season_episodes(&season, ctx)
                .await
                .is_err()
        );
        assert_eq!(season_call.hits(), 0);
    }

    /// A group TMDB no longer has is no group: the series keeps TMDB's seasons.
    #[tokio::test]
    async fn a_missing_episode_group_keeps_tmdbs_seasons() {
        let tmdb = httpmock::MockServer::start();
        mock_series_with_group(&tmdb, 7_202, &[(1, 3)]);
        tmdb_not_found(&tmdb, "/tv/episode_group/g");
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let (series, _) = seed_series(ctx, 7_202, &[]).await;

        ctx.addons
            .process_meta_batch(vec![series], ctx, true, None)
            .await
            .unwrap();

        assert_eq!(
            stored_episodes(ctx).await,
            [(1, 1, 101), (1, 2, 102), (1, 3, 103)]
        );
    }

    /// Black Clover in small: cutting TMDB's season 1 in two makes its season
    /// 2 the third, and part two of season 1 takes over season 2's rows. Watch
    /// state and playlist entries follow the episodes, not the rows.
    #[tokio::test]
    async fn watch_state_follows_an_episode_whose_row_another_one_takes() {
        let tmdb = httpmock::MockServer::start();
        mock_series_with_group(&tmdb, 7_203, &[(1, 4), (2, 2)]);
        let part = |order: i64, episodes: &[(i64, i64)]| {
            serde_json::json!({
                "name": format!("Season {order}"), "order": order,
                "episodes": episodes.iter().enumerate().map(|(i, (s, e))| serde_json::json!({
                    "season_number": s, "episode_number": e, "order": i
                })).collect::<Vec<_>>()
            })
        };
        tmdb.mock(|when, then| {
            when.path("/tv/episode_group/g");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": "g", "name": "Seasons",
                    "groups": [
                        part(1, &[(1, 1), (1, 2)]),
                        part(2, &[(1, 3), (1, 4)]),
                        part(3, &[(2, 1), (2, 2)]),
                    ]
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let (series, ids) = seed_series(
            ctx,
            7_203,
            &[
                (1, 1, 101),
                (1, 2, 102),
                (1, 3, 103),
                (1, 4, 104),
                (2, 1, 201),
                (2, 2, 202),
            ],
        )
        .await;
        // Different counts, so a mixed-up or merged state shows. TMDB's S1E4
        // and S2E2 are unwatched.
        let (user, playlist) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, plays) in [(ids[0], 1), (ids[2], 3), (ids[4], 5)] {
            sqlx::query(
                "INSERT INTO user_media_state (user_id, media_id, play_count) VALUES (?, ?, ?)",
            )
            .bind(user)
            .bind(id)
            .bind(plays)
            .execute(&ctx.db)
            .await
            .unwrap();
            db::MediaRelation::upsert(
                &ctx.db,
                &[db::MediaRelation {
                    left_media_id: playlist,
                    right_media_id: id,
                    weight: Some(plays),
                    role: Some(db::RelationRole::Playlist),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        }

        // Twice: a refresh that finds nothing renumbered moves nothing.
        for _ in 0..2 {
            ctx.addons
                .process_meta_batch(vec![series.clone()], ctx, true, None)
                .await
                .unwrap();

            assert_eq!(
                stored_episodes(ctx).await,
                [
                    (1, 1, 101),
                    (1, 2, 102),
                    (2, 1, 103),
                    (2, 2, 104),
                    (3, 1, 201),
                    (3, 2, 202)
                ]
            );
            let states: Vec<(i64, i64)> = sqlx::query_as(
                "SELECT json_extract(m.external_ids, '$.tmdb'), s.play_count \
                 FROM user_media_state s JOIN media m ON m.id = s.media_id \
                 WHERE s.user_id = ? ORDER BY 1",
            )
            .bind(user)
            .fetch_all(&ctx.db)
            .await
            .unwrap();
            assert_eq!(states, [(101, 1), (103, 3), (201, 5)]);
            let entries: Vec<(i64, i64)> = sqlx::query_as(
                "SELECT json_extract(m.external_ids, '$.tmdb'), r.weight \
                 FROM media_relations r JOIN media m ON m.id = r.right_media_id \
                 WHERE r.left_media_id = ? ORDER BY r.weight",
            )
            .bind(playlist)
            .fetch_all(&ctx.db)
            .await
            .unwrap();
            assert_eq!(entries, [(101, 1), (103, 3), (201, 5)]);
        }
    }
}

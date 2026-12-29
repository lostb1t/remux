use anyhow::Result;
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use remux_sdks::stremio::MediaType as StremioMediaType;
use std::{
    collections::{HashMap, HashSet},
    pin::Pin,
    sync::Arc,
};
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonOption, AddonOptionType,
    AddonPreset, AddonPresetRegistration, AddonSelectOption, CatalogAddon, CatalogInfo,
    MediaKind, ProgressReporter, ResourceType, StreamAddon,
};
use crate::{AppContext, db, iptv, iptv::vod_versions::VodVersions};

const IPTV_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// How many `get_series_info` requests a refresh keeps in flight, and how
/// many provider reads one stream request starts at most.
const SERIES_INFO_CONCURRENCY: usize = 4;

/// How long a stream request waits for the provider reads it needs.
const READ_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long before a provider read on request is tried again, so a failing
/// provider isn't asked on every request.
const READ_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// What a stream request reads from the provider when its index can't
/// answer yet.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ProviderRead {
    /// A series' episodes (`get_series_info`).
    Episodes(String),
    /// A VOD movie's details (`get_vod_info`), for its TMDB id.
    VodDetails(String),
}

/// A provider read on request, shared by every request that needs it:
/// `true` when its answer was stored.
type SharedRead = futures::future::Shared<futures::future::BoxFuture<'static, bool>>;

/// (add-on, read) -> the read and when it started, kept
/// [`READ_RETRY_AFTER`]. Requests meanwhile wait on the same read, or get its
/// result at once when it finished, so each is made once and a failed read
/// is not repeated before then.
static PROVIDER_READS: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<
            (Uuid, ProviderRead),
            (std::time::Instant, SharedRead),
        >,
    >,
> = std::sync::LazyLock::new(Default::default);

/// Shared by every provider request, guide downloads included. Playlists, VOD
/// lists and guides can be large, so it sets no overall timeout.
pub(crate) static IPTV_CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent(IPTV_USER_AGENT)
            .build()
            .unwrap_or_default()
    });

// ---------------------------------------------------------------------------
// IptvM3uPreset
// ---------------------------------------------------------------------------

pub struct IptvM3uPreset;

impl AddonPreset for IptvM3uPreset {
    fn id(&self) -> &'static str {
        "iptv-m3u"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "iptv-m3u".to_string(),
            display_name: "IPTV (M3U)".to_string(),
            description: "Import live TV channels from an M3U playlist URL. For a \
                          link with a username and password in it, use IPTV \
                          (Xtream) instead."
                .to_string(),
            icon: None,
            supported_resources: vec![
                AddonMetadata::simple_resource(ResourceType::Stream),
                AddonMetadata::simple_resource(ResourceType::Catalog),
            ],
            supported_types: vec![MediaKind::TvChannel],
            supported_resources_user: vec![],
            supported_types_user: vec![],
            options: vec![
                AddonOption {
                    id: "url".to_string(),
                    name: "Playlist URL".to_string(),
                    description: Some(
                        "HTTP(S) URL of the M3U playlist file.".to_string(),
                    ),
                    required: true,
                    default: None,
                    kind: AddonOptionType::Url,
                },
                AddonOption {
                    id: "epg_url".to_string(),
                    name: "EPG URLs".to_string(),
                    description: Some(
                        "Optional XMLTV guides, tried in order. Each one fills the \
                         channels that still have no programmes."
                            .to_string(),
                    ),
                    required: false,
                    default: None,
                    kind: AddonOptionType::StringList,
                },
                enable_new_channels_option(),
                enable_new_channels_groups_option(),
                enable_new_channels_skip_groups_option(),
                channel_order_option(),
            ],
        }
    }

    fn from_cfg(
        &self,
        addon_id: Uuid,
        cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        let url = cfg["url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("iptv-m3u: url is required"))?
            .to_string();
        let new_channels = NewChannels::from_cfg(cfg);
        let provider_order = provider_order(cfg);

        let addon = Arc::new(IptvAddon {
            addon_id,
            m3u_url: url,
            xtream_username: None,
            xtream_password: None,
            is_xtream: false,
            sync_vod: false,
            sync_series: false,
            vod_as_streams: false,
            max_streams: 0,
            provider_max_streams: false,
            new_channels,
            provider_order,
            vod_versions: VodVersions::default(),
        });
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            catalog: Some(addon.clone()),
            stream: Some(addon),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(IptvM3uPreset))
}

// ---------------------------------------------------------------------------
// IptvXstreamPreset
// ---------------------------------------------------------------------------

pub struct IptvXstreamPreset;

impl AddonPreset for IptvXstreamPreset {
    fn id(&self) -> &'static str {
        "iptv-xtream"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "iptv-xtream".to_string(),
            display_name: "IPTV (Xtream)".to_string(),
            description: "Import live TV channels, movies and series from an IPTV \
                          provider that gives you a server, username and password, \
                          or a link with get.php?username=…&password=… in it."
                .to_string(),
            icon: None,
            supported_resources: vec![AddonMetadata::simple_resource(ResourceType::Stream), AddonMetadata::simple_resource(ResourceType::Catalog)],
            // Movie, Episode: VOD offered as versions of library items (`vod_as_streams`).
            supported_types: vec![MediaKind::TvChannel, MediaKind::Movie, MediaKind::Episode],
            supported_resources_user: vec![],
            supported_types_user: vec![],
            options: vec![
                AddonOption {
                    id: "server_url".to_string(),
                    name: "Server URL".to_string(),
                    description: Some(
                        "Base URL of the provider's server (e.g. http://provider.com:8080). \
                         For a get.php link, the part before /get.php."
                            .to_string(),
                    ),
                    required: true,
                    default: None,
                    kind: AddonOptionType::Url,
                },
                AddonOption {
                    id: "username".to_string(),
                    name: "Username".to_string(),
                    description: None,
                    required: true,
                    default: None,
                    kind: AddonOptionType::String,
                },
                AddonOption {
                    id: "password".to_string(),
                    name: "Password".to_string(),
                    description: None,
                    required: true,
                    default: None,
                    kind: AddonOptionType::Password,
                },
                AddonOption {
                    id: "epg_url".to_string(),
                    name: "EPG URLs".to_string(),
                    description: Some(
                        "Optional XMLTV guides, tried in order. Each one fills the \
                         channels that still have no programmes, and the provider's \
                         own guide (xmltv.php) comes last."
                            .to_string(),
                    ),
                    required: false,
                    default: None,
                    kind: AddonOptionType::StringList,
                },
                AddonOption {
                    id: "sync_vod".to_string(),
                    name: "Import VOD movies".to_string(),
                    description: Some("Fetch and import VOD movies from this provider.".to_string()),
                    required: false,
                    default: Some(serde_json::Value::Bool(false)),
                    kind: AddonOptionType::Boolean,
                },
                AddonOption {
                    id: "sync_series".to_string(),
                    name: "Import TV series".to_string(),
                    description: Some("Fetch and import TV series from this provider.".to_string()),
                    required: false,
                    default: Some(serde_json::Value::Bool(false)),
                    kind: AddonOptionType::Boolean,
                },
                AddonOption {
                    id: "vod_as_streams".to_string(),
                    name: "Offer VOD as media streams".to_string(),
                    description: Some(
                        "Offer this provider's VOD movies and series episodes as extra \
                         versions of the matching library movies and episodes, matched by \
                         TMDB id, else by exact title and year. Read by Refresh IPTV."
                            .to_string(),
                    ),
                    required: false,
                    default: Some(serde_json::Value::Bool(false)),
                    kind: AddonOptionType::Boolean,
                },
                AddonOption {
                    id: "max_streams".to_string(),
                    name: "Max concurrent streams".to_string(),
                    description: Some(
                        "How many streams the account may play at once. While that many \
                         play this provider's versions, its versions are not offered for \
                         other titles. 0 or empty: no limit."
                            .to_string(),
                    ),
                    required: false,
                    default: None,
                    kind: AddonOptionType::Number {
                        min: Some(0),
                        max: None,
                    },
                },
                AddonOption {
                    id: "provider_max_streams".to_string(),
                    name: "Use the provider's connection limit".to_string(),
                    description: Some(
                        "When Max concurrent streams is empty or 0, use the account's \
                         max_connections the provider reports. Read by Refresh IPTV."
                            .to_string(),
                    ),
                    required: false,
                    default: Some(serde_json::Value::Bool(false)),
                    kind: AddonOptionType::Boolean,
                },
                enable_new_channels_option(),
                enable_new_channels_groups_option(),
                enable_new_channels_skip_groups_option(),
                channel_order_option(),
            ]
            .into_iter()
            .chain(VodVersions::options())
            .collect(),
        }
    }

    fn from_cfg(
        &self,
        addon_id: Uuid,
        cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        let server_url = cfg["server_url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("iptv-xtream: server_url is required"))?
            .to_string();
        let username = cfg["username"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("iptv-xtream: username is required"))?
            .to_string();
        let password = cfg["password"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("iptv-xtream: password is required"))?
            .to_string();

        let sync_vod = cfg["sync_vod"]
            .as_bool()
            .unwrap_or(false);
        let sync_series = cfg["sync_series"]
            .as_bool()
            .unwrap_or(false);
        let vod_as_streams = cfg["vod_as_streams"]
            .as_bool()
            .unwrap_or(false);
        let max_streams = cfg["max_streams"]
            .as_u64()
            .unwrap_or(0) as usize;
        let provider_max_streams = cfg["provider_max_streams"]
            .as_bool()
            .unwrap_or(false);
        let new_channels = NewChannels::from_cfg(cfg);
        let provider_order = provider_order(cfg);

        let addon = Arc::new(IptvAddon {
            addon_id,
            m3u_url: server_url,
            xtream_username: Some(username),
            xtream_password: Some(password),
            is_xtream: true,
            sync_vod,
            sync_series,
            vod_as_streams,
            max_streams,
            provider_max_streams,
            new_channels,
            provider_order,
            vod_versions: VodVersions::from_cfg(cfg),
        });
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            catalog: Some(addon.clone()),
            stream: Some(addon),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(IptvXstreamPreset))
}

// ---------------------------------------------------------------------------
// Shared runtime
// ---------------------------------------------------------------------------

fn enable_new_channels_option() -> AddonOption {
    AddonOption {
        id: "enable_new_channels".to_string(),
        name: "Enable new channels".to_string(),
        description: Some(
            "Import new channels as enabled instead of disabled. Channels that \
             are already imported keep their current state."
                .to_string(),
        ),
        required: false,
        default: Some(serde_json::Value::Bool(false)),
        kind: AddonOptionType::Boolean,
    }
}

fn enable_new_channels_groups_option() -> AddonOption {
    AddonOption {
        id: "enable_new_channels_groups".to_string(),
        name: "Only enable new channels in these groups".to_string(),
        description: Some(
            "With Enable new channels on, only new channels whose group matches \
             one of these are enabled. `*` matches any text, e.g. `Sports*`. \
             Not case-sensitive. Leave empty for every group."
                .to_string(),
        ),
        required: false,
        default: None,
        kind: AddonOptionType::StringList,
    }
}

fn enable_new_channels_skip_groups_option() -> AddonOption {
    AddonOption {
        id: "enable_new_channels_skip_groups".to_string(),
        name: "Never enable new channels in these groups".to_string(),
        description: Some(
            "With Enable new channels on, new channels whose group matches one \
             of these stay disabled, e.g. `Adult*`. Not case-sensitive."
                .to_string(),
        ),
        required: false,
        default: None,
        kind: AddonOptionType::StringList,
    }
}

fn channel_order_option() -> AddonOption {
    let choice = |label: &str, value: &str| AddonSelectOption {
        label: label.to_string(),
        value: value.to_string(),
    };
    AddonOption {
        id: "channel_order".to_string(),
        name: "Channel order".to_string(),
        description: Some(
            "How channels without a manual order are listed. Number: by channel \
             number. Provider: in the provider's order (the playlist order for \
             M3U; category order, then channel number for Xtream)."
                .to_string(),
        ),
        required: false,
        default: Some(serde_json::Value::String("number".to_string())),
        kind: AddonOptionType::Select {
            options: vec![choice("Number", "number"), choice("Provider", "provider")],
        },
    }
}

fn provider_order(cfg: &serde_json::Value) -> bool {
    cfg["channel_order"].as_str() == Some("provider")
}

/// The XMLTV guides of an IPTV add-on, in the order they are tried: the
/// `epg_url` option, then for Xtream the provider's own guide. The option was a
/// single address before it was a list, and is still saved that way for add-ons
/// not edited since.
pub(crate) fn guide_urls(kind: &str, cfg: &serde_json::Value) -> Vec<String> {
    let option = &cfg["epg_url"];
    let mut urls: Vec<String> = Vec::new();
    let mut add = |url: &str| {
        let url = url.trim();
        if !url.is_empty()
            && !urls
                .iter()
                .any(|u| u == url)
        {
            urls.push(url.to_string());
        }
    };
    for url in option
        .as_array()
        .map_or(std::slice::from_ref(option), Vec::as_slice)
        .iter()
        .filter_map(|v| v.as_str())
    {
        add(url);
    }
    if kind == "iptv-xtream" {
        let field = |name: &str| {
            cfg[name]
                .as_str()
                .unwrap_or("")
        };
        let server_url = field("server_url").trim_end_matches('/');
        let user = field("username");
        let pass = field("password");
        if !server_url.is_empty() && !user.is_empty() {
            add(&format!(
                "{server_url}/xmltv.php?username={user}&password={pass}"
            ));
        }
    }
    urls
}

/// Which live channels are saved enabled the first time they are imported:
/// the `enable_new_channels` switch, narrowed by optional group patterns.
#[derive(Debug)]
pub(crate) struct NewChannels {
    enabled: bool,
    groups: Vec<GroupPattern>,
    skip_groups: Vec<GroupPattern>,
}

impl NewChannels {
    fn from_cfg(cfg: &serde_json::Value) -> Self {
        Self {
            enabled: cfg["enable_new_channels"]
                .as_bool()
                .unwrap_or(false),
            groups: GroupPattern::list(&cfg["enable_new_channels_groups"]),
            skip_groups: GroupPattern::list(&cfg["enable_new_channels_skip_groups"]),
        }
    }

    /// Without group patterns this is just the switch. A channel without a
    /// group matches no pattern, so it is only enabled when the include list
    /// is empty.
    fn enables(&self, group: Option<&str>) -> bool {
        let matches = |patterns: &[GroupPattern]| {
            group.is_some_and(|g| {
                patterns
                    .iter()
                    .any(|p| p.matches(g))
            })
        };
        self.enabled
            && (self
                .groups
                .is_empty()
                || matches(&self.groups))
            && !matches(&self.skip_groups)
    }
}

/// A group name matched case-insensitively as a whole, where `*` stands for
/// any text.
#[derive(Debug)]
struct GroupPattern(regex::Regex);

impl GroupPattern {
    fn parse(pattern: &str) -> Option<Self> {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return None;
        }
        let pattern = regex::escape(pattern).replace(r"\*", ".*");
        regex::Regex::new(&format!("(?i)^{pattern}$"))
            .ok()
            .map(Self)
    }

    fn list(value: &serde_json::Value) -> Vec<Self> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .filter_map(Self::parse)
            .collect()
    }

    fn matches(&self, group: &str) -> bool {
        self.0
            .is_match(group.trim())
    }
}

pub(crate) struct IptvAddon {
    pub(crate) addon_id: Uuid,
    /// M3U URL for M3U addons; Xtream server base URL for Xtream addons.
    pub(crate) m3u_url: String,
    pub(crate) xtream_username: Option<String>,
    pub(crate) xtream_password: Option<String>,
    pub(crate) is_xtream: bool,
    pub(crate) sync_vod: bool,
    pub(crate) sync_series: bool,
    /// Offer VOD movies as stream versions of the matching library movies.
    pub(crate) vod_as_streams: bool,
    /// Streams the account may play at once (0: no limit set).
    pub(crate) max_streams: usize,
    /// Without `max_streams`, take the limit the provider reports.
    pub(crate) provider_max_streams: bool,
    /// Which live channels are saved enabled the first time they are imported.
    pub(crate) new_channels: NewChannels,
    /// Channel order is Provider: channels are listed in the provider's
    /// order instead of by channel number.
    pub(crate) provider_order: bool,
    /// How the VOD copies are filtered, named, collapsed and ordered.
    pub(crate) vod_versions: VodVersions,
}

/// Each Xtream add-on's account `max_connections`, as its provider last
/// reported it to Refresh IPTV (`None`: not reported yet). Saved in the
/// settings table so it holds across restarts; this caches it.
static PROVIDER_MAX_STREAMS: std::sync::LazyLock<
    dashmap::DashMap<Uuid, Option<usize>>,
> = std::sync::LazyLock::new(dashmap::DashMap::new);

/// The settings key the provider's limit for `addon_id` is saved under.
fn provider_max_streams_key(addon_id: Uuid) -> String {
    format!("iptv_max_connections:{}", addon_id.simple())
}

impl IptvAddon {
    pub(crate) fn source_id(&self) -> String {
        self.addon_id
            .simple()
            .to_string()
    }

    fn credentials(&self) -> (&str, &str) {
        (
            self.xtream_username
                .as_deref()
                .unwrap_or(""),
            self.xtream_password
                .as_deref()
                .unwrap_or(""),
        )
    }

    async fn refresh_vod(&self, ctx: &AppContext) -> Result<usize> {
        let (user, pass) = self.credentials();
        // On a failed fetch the previous list stays in place.
        let entries =
            iptv::fetch_vod_entries(&IPTV_CLIENT, &self.m3u_url, user, pass).await?;
        // An unchanged list is not written again.
        let changed = db::IptvVod::replace(&ctx.db, self.addon_id, &entries).await?;
        Ok(if changed { entries.len() } else { 0 })
    }

    /// Store the provider's series list in the add-on's index, and read the
    /// episodes again of the series read before that the provider changed
    /// since. Other series have their episodes read the first time one is
    /// asked for ([`Self::episode_streams`]). Returns how many episodes were
    /// read.
    async fn refresh_series(&self, ctx: &AppContext) -> Result<usize> {
        let (user, pass) = self.credentials();
        let listed =
            iptv::fetch_series_entries(&IPTV_CLIENT, &self.m3u_url, user, pass).await?;
        db::IptvSeries::save_list(&ctx.db, self.addon_id, &listed).await?;
        let changed =
            db::IptvSeries::changed_since_read(&ctx.db, self.addon_id).await?;

        let mut results = futures::stream::iter(changed)
            .map(|series| async move {
                let episodes = iptv::fetch_series_episodes(
                    &IPTV_CLIENT,
                    &self.m3u_url,
                    user,
                    pass,
                    &series.series_id,
                )
                .await;
                (series, episodes)
            })
            .buffer_unordered(SERIES_INFO_CONCURRENCY);
        let (mut read, mut failed, mut episodes) = (0, 0, 0);
        while let Some((series, result)) = results
            .next()
            .await
        {
            match result {
                Ok(eps) => {
                    db::IptvSeries::save_episodes(
                        &ctx.db,
                        self.addon_id,
                        &series,
                        &eps,
                    )
                    .await?;
                    read += 1;
                    episodes += eps.len();
                }
                // Keeps what was read before; retried next refresh.
                Err(e) => {
                    failed += 1;
                    debug!(series = %series.series_id, error = %crate::playback::probe::redact_urls_in(&e.to_string()), "failed to read Xtream series episodes");
                }
            }
        }
        info!(addon = %self.addon_id, listed = listed.len(), read, failed, episodes, "refreshed Xtream series");
        Ok(episodes)
    }

    /// Make the given provider reads on request, for library item
    /// `media_id`. A read already made (or being made) in the last
    /// [`READ_RETRY_AFTER`] is not made again; the request waits on it
    /// instead. At most [`SERIES_INFO_CONCURRENCY`] new reads start per
    /// request, and the request waits at most [`READ_WAIT`]. A slower read
    /// still completes; if it stores anything, `media_id`'s recorded fetch
    /// from this add-on is forgotten, so the next request asks again instead
    /// of keeping the earlier answer for the stream TTL.
    async fn read_now<T>(
        &self,
        media_id: Uuid,
        wanted: Vec<T>,
        key: impl Fn(&T) -> ProviderRead,
        start: impl Fn(T) -> SharedRead,
    ) {
        use futures::FutureExt;
        let now = std::time::Instant::now();
        let reads: Vec<SharedRead> = {
            let mut reads = PROVIDER_READS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reads.retain(|_, (at, _)| now.duration_since(*at) < READ_RETRY_AFTER);
            let mut started = 0;
            wanted
                .into_iter()
                .filter_map(|item| {
                    let key = (self.addon_id, key(&item));
                    if let Some((_, read)) = reads.get(&key) {
                        return Some(read.clone());
                    }
                    if started == SERIES_INFO_CONCURRENCY {
                        return None;
                    }
                    started += 1;
                    let read = start(item);
                    reads.insert(key, (now, read.clone()));
                    Some(read)
                })
                .collect()
        };
        if reads.is_empty() {
            return;
        }
        let all = futures::future::join_all(reads.clone());
        if tokio::time::timeout(READ_WAIT, all)
            .await
            .is_err()
        {
            let addon_id = self.addon_id;
            tokio::spawn(futures::future::join_all(reads).map(move |done| {
                if done
                    .into_iter()
                    .any(|stored| stored)
                {
                    db::Media::forget_stream_fetch(media_id, addon_id);
                }
            }));
        }
    }

    /// Start reading one series' episodes in its own task, so it completes
    /// whoever waits on it.
    fn spawn_episode_read(
        &self,
        ctx: &AppContext,
        series: db::SeriesRead,
    ) -> SharedRead {
        use futures::FutureExt;
        let (db, addon_id) = (
            ctx.db
                .clone(),
            self.addon_id,
        );
        let (user, pass) = self.credentials();
        let (server, user, pass) = (
            self.m3u_url
                .clone(),
            user.to_owned(),
            pass.to_owned(),
        );
        let task = tokio::spawn(async move {
            let read = async {
                let episodes = iptv::fetch_series_episodes(
                    &IPTV_CLIENT,
                    &server,
                    &user,
                    &pass,
                    &series.series_id,
                )
                .await?;
                db::IptvSeries::save_episodes(&db, addon_id, &series, &episodes)
                    .await?;
                anyhow::Ok(episodes.len())
            };
            match read.await {
                Ok(episodes) => {
                    debug!(addon = %addon_id, series = %series.series_id, episodes, "read Xtream series episodes on request");
                    true
                }
                Err(e) => {
                    debug!(addon = %addon_id, series = %series.series_id, error = %crate::playback::probe::redact_urls_in(&e.to_string()), "failed to read Xtream series episodes");
                    false
                }
            }
        });
        task.map(|done| done.unwrap_or(false))
            .boxed()
            .shared()
    }

    /// The add-on's copies of a library episode, from its own index: one
    /// indexed query. Only when the episode is missing and its series'
    /// episodes were never read, or are out of date, are they read from the
    /// provider first. The series comes from the request (the stream path
    /// loads it as the episode's grandparent); the add-on never reads the
    /// library.
    async fn episode_streams(
        &self,
        media: &db::Media,
        ctx: &AppContext,
    ) -> Result<Vec<crate::stream::StreamInfo>> {
        let (Some(season), Some(episode)) = (media.parent_idx, media.idx) else {
            return Ok(vec![]);
        };
        let Some(series) = media
            .grandparent
            .as_deref()
            .filter(|gp| gp.kind == db::MediaKind::Series)
        else {
            debug!(episode = %media.id, "episode has no series loaded; no IPTV versions");
            return Ok(vec![]);
        };
        let tmdb = series
            .external_ids
            .tmdb;
        let year = series
            .released_at
            .map(|d| chrono::Datelike::year(&d));
        let find = || {
            db::IptvSeries::find_episode(
                &ctx.db,
                self.addon_id,
                tmdb,
                &series.title,
                year,
                season,
                episode,
            )
        };
        let mut found = find().await?;
        if found
            .versions
            .is_empty()
            && !found
                .stale
                .is_empty()
        {
            self.read_now(
                media.id,
                std::mem::take(&mut found.stale),
                |series| {
                    ProviderRead::Episodes(
                        series
                            .series_id
                            .clone(),
                    )
                },
                |series| self.spawn_episode_read(ctx, series),
            )
            .await;
            // Whatever was stored in time, also when another read is slower.
            found = find().await?;
        }
        Ok(self
            .vod_versions
            .apply(found.versions))
    }

    /// Start reading one VOD movie's details in its own task, so it
    /// completes whoever waits on it, and store the TMDB id they give (or
    /// that they give none).
    fn spawn_vod_details_read(&self, ctx: &AppContext, vod_id: String) -> SharedRead {
        use futures::FutureExt;
        let (db, addon_id) = (
            ctx.db
                .clone(),
            self.addon_id,
        );
        let (user, pass) = self.credentials();
        let (server, user, pass) = (
            self.m3u_url
                .clone(),
            user.to_owned(),
            pass.to_owned(),
        );
        let task = tokio::spawn(async move {
            let read = async {
                let tmdb =
                    iptv::fetch_vod_tmdb(&IPTV_CLIENT, &server, &user, &pass, &vod_id)
                        .await?;
                let stored =
                    db::IptvVod::save_details_tmdb(&db, addon_id, &vod_id, tmdb)
                        .await?;
                anyhow::Ok((tmdb, stored))
            };
            match read.await {
                Ok((tmdb, stored)) => {
                    debug!(addon = %addon_id, vod = %vod_id, ?tmdb, "read Xtream VOD details on request");
                    stored
                }
                Err(e) => {
                    debug!(addon = %addon_id, vod = %vod_id, error = %crate::playback::probe::redact_urls_in(&e.to_string()), "failed to read Xtream VOD details");
                    false
                }
            }
        });
        task.map(|done| done.unwrap_or(false))
            .boxed()
            .shared()
    }

    /// The add-on's VOD copies of a library movie, from the index Refresh
    /// IPTV fills: one indexed query. Only copies that match by title and
    /// year alone, the list giving no TMDB id, have their details read from
    /// the provider first (once per copy, ever), so a same-named film with
    /// another id is not offered as a version.
    async fn vod_streams(
        &self,
        media: &db::Media,
        ctx: &AppContext,
    ) -> Result<Vec<crate::stream::StreamInfo>> {
        let year = media
            .released_at
            .map(|d| chrono::Datelike::year(&d));
        let find = || {
            db::IptvVod::find(
                &ctx.db,
                self.addon_id,
                media
                    .external_ids
                    .tmdb,
                &media.title,
                year,
            )
        };
        let mut found = find().await?;
        if !found
            .unconfirmed
            .is_empty()
        {
            self.read_now(
                media.id,
                std::mem::take(&mut found.unconfirmed),
                |vod_id| ProviderRead::VodDetails(vod_id.clone()),
                |vod_id| self.spawn_vod_details_read(ctx, vod_id),
            )
            .await;
            // Whatever was stored in time, also when another read is slower.
            found = find().await?;
        }
        Ok(self
            .vod_versions
            .apply(found.versions))
    }
}

/// `enabled` only applies to a channel seen for the first time: on later
/// imports `db::Media::upsert` keeps the stored value, so an admin's choice
/// sticks.
fn channel_to_media(
    ch: &iptv::M3uChannel,
    addon_id: Uuid,
    source_id: &str,
    enabled: bool,
) -> db::Media {
    let id = Uuid::new_v5(
        &addon_id,
        ch.url
            .as_bytes(),
    );
    let mut media = db::Media {
        id,
        title: ch
            .name
            .clone(),
        kind: db::MediaKind::TvChannel,
        stream_info: Some(crate::stream::StreamInfo {
            descriptor: crate::stream::StreamDescriptor::http(
                ch.url
                    .clone(),
            ),
            catchup_source: ch
                .catchup_source
                .clone(),
            catchup_days: ch.catchup_days,
            ..Default::default()
        }),
        tvg_id: ch
            .tvg_id
            .clone(),
        channel_number: ch.channel_number,
        external_ids: db::ExternalIds {
            iptv_source_id: Some(source_id.to_owned()),
            iptv_group: ch
                .group
                .clone(),
            ..Default::default()
        },
        enabled,
        program_kind: ch
            .program_kind
            .clone(),
        ..Default::default()
    };
    if let Some(url) = ch
        .logo
        .clone()
    {
        media.set_image(db::ImageKind::Primary, url.into_inner());
    }
    media
}

/// A channel an earlier refresh of the playlist stored.
#[derive(sqlx::FromRow)]
struct StoredChannel {
    id: Uuid,
    title: String,
    tvg_id: Option<String>,
    url: String,
}

impl StoredChannel {
    async fn of_source(
        db: &sqlx::SqlitePool,
        source_id: &str,
    ) -> sqlx::Result<Vec<Self>> {
        sqlx::query_as(
            "SELECT id, title, tvg_id, \
                    json_extract(stream_info, '$.descriptor.Http.url') AS url \
             FROM media \
             WHERE kind = 'tv_channel' \
               AND json_extract(external_ids, '$.iptv_source_id') = ? \
               AND json_extract(stream_info, '$.descriptor.Http.url') IS NOT NULL",
        )
        .bind(source_id)
        .fetch_all(db)
        .await
    }
}

/// Gives each channel the id it is stored under when only the query of its URL
/// changed. Some providers put a new token there every time they make the
/// playlist, and the id comes from the whole URL, so every refresh would replace
/// all channels and lose their favourites.
///
/// A channel is recognised by its URL, then by the URL without the query, then
/// by that with its `tvg-id` and name, for playlists that tell channels apart in
/// the query. The last two only count when one channel has them, stored and in
/// the playlist.
fn keep_channel_ids(items: &mut [db::Media], stored: &[StoredChannel]) {
    type Key = (String, Option<(Option<String>, String)>);
    fn keys(url: &str, tvg_id: &Option<String>, title: &str) -> [Key; 2] {
        let path = url
            .split_once('?')
            .map_or(url, |(path, _)| path)
            .to_string();
        [
            (path.clone(), None),
            (path, Some((tvg_id.clone(), title.to_string()))),
        ]
    }
    /// `None` for a key that several channels have.
    fn unique<T: PartialEq>(
        entries: impl Iterator<Item = (Key, T)>,
    ) -> HashMap<Key, Option<T>> {
        let mut map: HashMap<Key, Option<T>> = HashMap::new();
        for (key, value) in entries {
            map.entry(key)
                .and_modify(|found| {
                    if found.as_ref() != Some(&value) {
                        *found = None;
                    }
                })
                .or_insert(Some(value));
        }
        map
    }

    let by_url: HashMap<&str, Uuid> = stored
        .iter()
        .map(|ch| {
            (
                ch.url
                    .as_str(),
                ch.id,
            )
        })
        .collect();
    let stored_ids: HashSet<Uuid> = stored
        .iter()
        .map(|ch| ch.id)
        .collect();
    let stored_keys = unique(
        stored
            .iter()
            .flat_map(|ch| {
                keys(&ch.url, &ch.tvg_id, &ch.title).map(|key| (key, ch.id))
            }),
    );
    let urls: Vec<String> = items
        .iter()
        .map(|item| {
            item.stream_info
                .as_ref()
                .and_then(|info| {
                    info.descriptor
                        .as_http_url()
                })
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    let playlist_keys = unique(
        items
            .iter()
            .zip(&urls)
            .flat_map(|(item, url)| {
                keys(url, &item.tvg_id, &item.title).map(|key| (key, url))
            }),
    );

    // Another channel can have the URL a stored one moved on from.
    let same_url: HashSet<Uuid> = urls
        .iter()
        .filter_map(|url| {
            by_url
                .get(url.as_str())
                .copied()
        })
        .collect();
    for (item, url) in items
        .iter_mut()
        .zip(&urls)
    {
        let known = by_url
            .get(url.as_str())
            .copied()
            .or_else(|| {
                keys(url, &item.tvg_id, &item.title)
                    .iter()
                    .filter(|key| {
                        playlist_keys
                            .get(*key)
                            .is_some_and(Option::is_some)
                    })
                    .find_map(|key| {
                        stored_keys
                            .get(key)
                            .copied()
                            .flatten()
                    })
                    .filter(|id| !same_url.contains(id))
            });
        if let Some(id) = known {
            item.id = id;
            continue;
        }
        // A channel that is new here, but whose URL once gave a stored one its id.
        while stored_ids.contains(&item.id) {
            item.id = Uuid::new_v5(&item.id, url.as_bytes());
        }
    }
}

#[async_trait]
impl AddonKind for IptvAddon {
    fn id(&self) -> &'static str {
        "iptv"
    }

    async fn available_info(
        &self,
    ) -> Result<Option<(Vec<remux_sdks::stremio::ResourceRef>, Vec<StremioMediaType>)>>
    {
        let make_ref = |name| remux_sdks::stremio::ResourceRef {
            name,
            types: vec![],
            id_prefixes: None,
        };
        let mut types = vec![StremioMediaType::Tv];
        if self.is_xtream && self.vod_as_streams {
            // Stream requests are routed by these types, so VOD versions of
            // movies and episodes ("series" covers episodes) need them too.
            types.extend([StremioMediaType::Movie, StremioMediaType::Series]);
        }
        Ok(Some((
            vec![
                make_ref(ResourceType::Stream),
                make_ref(ResourceType::Catalog),
            ],
            types,
        )))
    }
}

#[async_trait]
impl CatalogAddon for IptvAddon {
    async fn refresh_stream_index(&self, ctx: &AppContext) -> Result<usize> {
        if self.is_xtream && self.provider_max_streams {
            let (user, pass) = self.credentials();
            // A failed request keeps the last value.
            if let Some(max) =
                iptv::fetch_max_connections(&IPTV_CLIENT, &self.m3u_url, user, pass)
                    .await
            {
                let key = provider_max_streams_key(self.addon_id);
                if let Err(e) = db::Settings::set(&ctx.db, &key, &max.to_string()).await
                {
                    warn!("iptv: saving the provider's connection limit failed: {e}");
                }
                PROVIDER_MAX_STREAMS.insert(self.addon_id, Some(max));
            }
        }
        if !(self.is_xtream && self.vod_as_streams) {
            // Switched off: drop what an earlier refresh stored.
            db::IptvVod::clear(&ctx.db, self.addon_id).await?;
            return Ok(0);
        }
        let movies = self
            .refresh_vod(ctx)
            .await;
        let episodes = self
            .refresh_series(ctx)
            .await;
        Ok(movies? + episodes?)
    }

    async fn catalog_list(&self, _ctx: &AppContext) -> Result<Vec<CatalogInfo>> {
        Ok(vec![CatalogInfo {
            provider_catalog_id: "all".to_string(),
            name: "All Channels".to_string(),
            default_enabled: true,
            default_max_items: Some(999999999),
            collection_media_kind: None,
            media_kind: Some(db::MediaKind::TvChannel),
        }])
    }

    async fn catalog_stream(
        &self,
        ctx: &AppContext,
        local_id: &str,
    ) -> Result<Option<Pin<Box<dyn Stream<Item = db::Media> + Send>>>> {
        if local_id != "all" {
            return Ok(None);
        }

        let client = &*IPTV_CLIENT;
        let source_id = self.source_id();
        let addon_id = self.addon_id;
        let enabled = |ch: &iptv::M3uChannel| {
            self.new_channels
                .enables(
                    ch.group
                        .as_deref(),
                )
        };

        let mut items: Vec<db::Media> = if self.is_xtream {
            let user = self
                .xtream_username
                .as_deref()
                .unwrap_or("");
            let pass = self
                .xtream_password
                .as_deref()
                .unwrap_or("");

            let categories = iptv::fetch_xtream_categories(
                client,
                &self.m3u_url,
                user,
                pass,
                "get_live_categories",
            )
            .await;
            debug!(categories = categories.len(), "fetched Xtream categories");

            match iptv::fetch_xtream_channels(
                client,
                &self.m3u_url,
                user,
                pass,
                &categories,
                self.provider_order,
            )
            .await
            {
                Ok(channels) => channels
                    .iter()
                    .map(|ch| channel_to_media(ch, addon_id, &source_id, enabled(ch)))
                    .collect(),
                Err(e) => {
                    warn!(error = %e, "failed to fetch Xtream channels");
                    return Err(e);
                }
            }
        } else {
            debug!(url = %crate::playback::probe::redact_url(&self.m3u_url), "fetching M3U playlist");
            // A refused or failed download (a panel blocking the request, a
            // wrong link) is an error, not an empty playlist.
            let resp = client
                .get(&self.m3u_url)
                .send()
                .await?
                .error_for_status()?;
            let channels = iptv::parse_m3u_stream(resp).await?;
            let mut items: Vec<db::Media> = channels
                .iter()
                .map(|ch| channel_to_media(ch, addon_id, &source_id, enabled(ch)))
                .collect();
            keep_channel_ids(
                &mut items,
                &StoredChannel::of_source(&ctx.db, &source_id).await?,
            );
            items
        };
        // Number leaves it unset, which also clears a position stored while
        // the add-on was on Provider.
        if self.provider_order {
            for (position, media) in items
                .iter_mut()
                .enumerate()
            {
                media.channel_position = Some(position as i64);
            }
        }

        // For Xtream: optionally append VOD and series as TvChannel items.
        if self.is_xtream {
            let user = self
                .xtream_username
                .as_deref()
                .unwrap_or("");
            let pass = self
                .xtream_password
                .as_deref()
                .unwrap_or("");

            if self.sync_vod {
                debug!("fetching Xtream VOD streams");
                let categories = iptv::fetch_xtream_categories(
                    client,
                    &self.m3u_url,
                    user,
                    pass,
                    "get_vod_categories",
                )
                .await;
                match iptv::fetch_vod_streams(
                    client,
                    &self.m3u_url,
                    user,
                    pass,
                    addon_id,
                    &source_id,
                    &categories,
                )
                .await
                {
                    Ok(vod) => items.extend(vod),
                    Err(e) => warn!(error = %e, "failed to fetch Xtream VOD"),
                }
            }

            if self.sync_series {
                debug!("fetching Xtream series");
                let categories = iptv::fetch_xtream_categories(
                    client,
                    &self.m3u_url,
                    user,
                    pass,
                    "get_series_categories",
                )
                .await;
                match iptv::fetch_series_list(
                    client,
                    &self.m3u_url,
                    user,
                    pass,
                    addon_id,
                    &source_id,
                    &categories,
                )
                .await
                {
                    Ok(series) => items.extend(series),
                    Err(e) => warn!(error = %e, "failed to fetch Xtream series"),
                }
            }
        }

        Ok(Some(Box::pin(futures::stream::iter(items))))
    }
}

#[async_trait]
impl StreamAddon for IptvAddon {
    fn supports(&self, media: &db::Media) -> bool {
        match media.kind {
            db::MediaKind::TvChannel => true,
            db::MediaKind::Movie | db::MediaKind::Episode => self.vod_as_streams,
            _ => false,
        }
    }

    async fn max_concurrent_streams(&self, ctx: &AppContext) -> Option<usize> {
        if self.max_streams > 0 {
            return Some(self.max_streams);
        }
        if !self.provider_max_streams {
            return None;
        }
        if let Some(max) = PROVIDER_MAX_STREAMS.get(&self.addon_id) {
            return *max;
        }
        // First ask since start: the value the last refresh saved.
        let key = provider_max_streams_key(self.addon_id);
        let max = db::Settings::get(&ctx.db, &key)
            .await
            .ok()
            .flatten()
            .and_then(|v| {
                v.parse()
                    .ok()
            });
        PROVIDER_MAX_STREAMS.insert(self.addon_id, max);
        max
    }

    async fn get_streams(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        _id_prefixes: Option<&[String]>,
    ) -> Result<Vec<crate::stream::StreamInfo>> {
        match media.kind {
            db::MediaKind::Movie => {
                return self
                    .vod_streams(media, ctx)
                    .await;
            }
            db::MediaKind::Episode => {
                return self
                    .episode_streams(media, ctx)
                    .await;
            }
            _ => {}
        }
        let Some(ref si) = media.stream_info else {
            return Ok(vec![]);
        };
        Ok(vec![si.clone()])
    }
}

// ---------------------------------------------------------------------------
// Unused import suppression — ProgressReporter is used by the EPG task
// ---------------------------------------------------------------------------
const _: fn() = || {
    let _ = std::mem::size_of::<ProgressReporter>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use serde_json::json;

    #[test]
    fn guide_urls_come_in_order_with_the_providers_last() {
        let urls = |kind: &str, epg_url: serde_json::Value| {
            guide_urls(
                kind,
                &json!({
                    "server_url": "http://tv.example/",
                    "username": "u",
                    "password": "p",
                    "epg_url": epg_url,
                }),
            )
        };
        let own = "http://tv.example/xmltv.php?username=u&password=p";

        // One address, as saved before the option was a list. A comma can be
        // part of it.
        assert_eq!(
            urls("iptv-m3u", json!("http://g.example/a,b.xml")),
            ["http://g.example/a,b.xml"]
        );
        assert_eq!(
            urls("iptv-xtream", json!("http://g.example/a.xml")),
            ["http://g.example/a.xml", own]
        );
        assert_eq!(
            urls(
                "iptv-xtream",
                json!(["http://b.example", " ", "http://a.example "])
            ),
            ["http://b.example", "http://a.example", own]
        );
        // The provider's own guide is read once.
        assert_eq!(urls("iptv-xtream", json!([own])), [own]);
        for empty in [json!(null), json!(""), json!([])] {
            assert_eq!(urls("iptv-xtream", empty.clone()), [own]);
            assert!(urls("iptv-m3u", empty).is_empty());
        }
    }

    #[test]
    fn both_presets_offer_the_option_off_by_default() {
        for meta in [IptvM3uPreset.metadata(), IptvXstreamPreset.metadata()] {
            let option = meta
                .options
                .iter()
                .find(|o| o.id == "enable_new_channels")
                .unwrap_or_else(|| {
                    panic!("{} has no enable_new_channels option", meta.id)
                });
            assert!(matches!(option.kind, AddonOptionType::Boolean));
            assert_eq!(option.default, Some(serde_json::Value::Bool(false)));
            assert!(!option.required);
        }
    }

    #[tokio::test]
    async fn imported_vod_movies_play_from_the_movie_path() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let provider = httpmock::MockServer::start();
        for (action, body) in [
            ("get_live_categories", json!([])),
            ("get_live_streams", json!([])),
            (
                "get_vod_streams",
                json!([{ "name": "Heat", "stream_id": 7, "container_extension": "mkv" }]),
            ),
        ] {
            provider.mock(|when, then| {
                when.path("/player_api.php")
                    .query_param("action", action);
                then.status(200)
                    .json_body(body);
            });
        }
        let cfg = json!({
            "server_url": provider.base_url(),
            "username": "user",
            "password": "pass",
            "sync_vod": true,
        });
        let urls: Vec<String> = IptvXstreamPreset
            .from_cfg(Uuid::new_v4(), &cfg, &crate::Config::default())
            .unwrap()
            .catalog
            .unwrap()
            .catalog_stream(ctx, "all")
            .await
            .unwrap()
            .unwrap()
            .filter_map(|m| async move {
                match m
                    .stream_info?
                    .descriptor
                {
                    crate::stream::StreamDescriptor::Http { url, .. } => Some(url),
                    _ => None,
                }
            })
            .collect()
            .await;
        assert_eq!(
            urls,
            [format!("{}/movie/user/pass/7.mkv", provider.base_url())]
        );
    }

    /// A playlist the provider refuses is an error, not an empty playlist, so
    /// a blocked or wrong link shows up instead of reading as zero channels.
    #[tokio::test]
    async fn a_refused_playlist_is_an_error() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/list.m3u");
            then.status(403)
                .body("#EXTM3U\n");
        });
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_live_streams");
            then.status(403)
                .json_body(json!([]));
        });
        let config = crate::Config::default();
        let m3u = IptvM3uPreset
            .from_cfg(
                Uuid::new_v4(),
                &json!({ "url": format!("{}/list.m3u", provider.base_url()) }),
                &config,
            )
            .unwrap();
        let xtream = IptvXstreamPreset
            .from_cfg(
                Uuid::new_v4(),
                &json!({
                    "server_url": provider.base_url(),
                    "username": "user",
                    "password": "pass",
                }),
                &config,
            )
            .unwrap();
        for caps in [m3u, xtream] {
            assert!(
                caps.catalog
                    .unwrap()
                    .catalog_stream(ctx, "all")
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn fetched_channels_follow_the_option() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/list.m3u");
            then.status(200)
                .body(
                    "#EXTM3U\n#EXTINF:-1 tvg-id=\"ch1\",Channel 1\nhttp://stream/1\n",
                );
        });
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_live_categories");
            then.status(200)
                .json_body(json!([]));
        });
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_live_streams");
            then.status(200)
                .json_body(json!([{ "name": "Channel 1", "stream_id": 1 }]));
        });
        let config = crate::Config::default();
        let with_option = |mut cfg: serde_json::Value, option: Option<bool>| {
            if let Some(on) = option {
                cfg["enable_new_channels"] = json!(on);
            }
            cfg
        };
        let m3u = |option: Option<bool>| {
            let cfg = json!({ "url": format!("{}/list.m3u", provider.base_url()) });
            IptvM3uPreset
                .from_cfg(Uuid::new_v4(), &with_option(cfg, option), &config)
                .unwrap()
        };
        let xtream = |option: Option<bool>| {
            let cfg = json!({
                "server_url": provider.base_url(),
                "username": "user",
                "password": "pass",
            });
            IptvXstreamPreset
                .from_cfg(Uuid::new_v4(), &with_option(cfg, option), &config)
                .unwrap()
        };
        let enabled = |caps: AddonCapabilities| async move {
            caps.catalog
                .unwrap()
                .catalog_stream(ctx, "all")
                .await
                .unwrap()
                .unwrap()
                .map(|m| m.enabled)
                .collect::<Vec<_>>()
                .await
        };

        // Add-ons saved before the option existed have no key: still disabled.
        assert_eq!(enabled(m3u(None)).await, vec![false]);
        assert_eq!(enabled(xtream(None)).await, vec![false]);
        assert_eq!(enabled(m3u(Some(false))).await, vec![false]);
        assert_eq!(enabled(xtream(Some(false))).await, vec![false]);
        assert_eq!(enabled(m3u(Some(true))).await, vec![true]);
        assert_eq!(enabled(xtream(Some(true))).await, vec![true]);
    }

    #[tokio::test]
    async fn a_refresh_keeps_a_channel_the_admin_disabled() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon_id = Uuid::new_v4();
        let source_id = addon_id
            .simple()
            .to_string();
        let collection_id = Uuid::new_v5(&addon_id, b"all");
        let catalog = crate::addons::ResolvedCatalog {
            provider_catalog_id: "all".into(),
            catalog_id: format!("addon:{addon_id}:all"),
            collection_id,
            name: "All Channels".into(),
            media_kind: Some(db::MediaKind::TvChannel),
            collection_media_kind: None,
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: false,
            window: None,
        };
        db::Media {
            id: collection_id,
            kind: db::MediaKind::Collection,
            title: "All Channels".into(),
            ..Default::default()
        }
        .save(&ctx.db)
        .await
        .unwrap();
        let progress = ProgressReporter::new(Default::default());
        let url = |n: u32| format!("http://stream/{n}");
        let id = |n: u32| Uuid::new_v5(&addon_id, url(n).as_bytes());
        let import = |numbers: &[u32], enable_new_channels: bool| {
            let items: Vec<db::Media> = numbers
                .iter()
                .map(|&n| {
                    let ch = iptv::M3uChannel {
                        name: format!("Channel {n}"),
                        url: url(n),
                        ..Default::default()
                    };
                    channel_to_media(&ch, addon_id, &source_id, enable_new_channels)
                })
                .collect();
            let (catalog, progress) = (&catalog, &progress);
            async move {
                crate::tasks::catalog_import_shared::import_catalog_items(
                    ctx,
                    catalog,
                    &catalog.catalog_id,
                    100,
                    crate::addons::CatalogStream::complete(futures::stream::iter(
                        items,
                    )),
                    progress,
                )
                .await
                .unwrap();
            }
        };
        let enabled = |n: u32| async move {
            sqlx::query_scalar::<_, bool>("SELECT enabled FROM media WHERE id = ?")
                .bind(id(n))
                .fetch_one(&ctx.db)
                .await
                .unwrap()
        };

        import(&[1, 2], true).await;
        assert!(enabled(1).await);
        assert!(enabled(2).await);

        // Turn channel 1 off, as PATCH /remux/iptv/channels/{id} does with `enabled`.
        sqlx::query("UPDATE media SET enabled = 0 WHERE id = ?")
            .bind(id(1))
            .execute(&ctx.db)
            .await
            .unwrap();
        import(&[1, 2], true).await;
        assert!(
            !enabled(1).await,
            "a refresh turned a disabled channel back on"
        );
        assert!(enabled(2).await);

        // With the option off, a new channel arrives disabled as before, and the
        // stored channels keep their state.
        import(&[1, 2, 3], false).await;
        assert!(!enabled(3).await);
        assert!(!enabled(1).await);
        assert!(enabled(2).await);
    }

    #[tokio::test]
    async fn a_new_token_in_the_urls_keeps_the_channels() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let provider = httpmock::MockServer::start();
        let addon = IptvM3uPreset
            .from_cfg(
                Uuid::new_v4(),
                &json!({ "url": format!("{}/list.m3u", provider.base_url()) }),
                &crate::Config::default(),
            )
            .unwrap()
            .catalog
            .unwrap();
        // One provider with the channel in the path, one with it in the query.
        let refresh = |token: &'static str| {
            let mut list = provider.mock(|when, then| {
                when.path("/list.m3u");
                then.status(200)
                    .body(format!(
                        "#EXTM3U\n\
                         #EXTINF:-1 tvg-id=\"one\",One\nhttp://a/1/hd.m3u8?token={token}\n\
                         #EXTINF:-1 tvg-id=\"one\",One\nhttp://a/1/sd.m3u8?token={token}\n\
                         #EXTINF:-1,Two\nhttp://b/play?ch=2&token={token}\n\
                         #EXTINF:-1,Three\nhttp://b/play?ch=3&token={token}\n"
                    ));
            });
            let addon = &addon;
            async move {
                let channels = addon
                    .catalog_stream(ctx, "all")
                    .await
                    .unwrap()
                    .unwrap()
                    .collect::<Vec<_>>()
                    .await;
                list.delete();
                db::Media::upsert(&ctx.db, &channels)
                    .await
                    .unwrap();
                channels
                    .into_iter()
                    .map(|m| m.id)
                    .collect::<Vec<_>>()
            }
        };

        let first = refresh("a").await;
        assert_eq!(
            first
                .iter()
                .collect::<HashSet<_>>()
                .len(),
            4
        );
        for token in ["b", "c", "a"] {
            assert_eq!(refresh(token).await, first, "token {token}");
        }

        let urls: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(stream_info, '$.descriptor.Http.url') FROM media \
             WHERE kind = 'tv_channel'",
        )
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(urls.len(), 4);
        refresh("d").await;
        let current: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media WHERE kind = 'tv_channel' \
             AND json_extract(stream_info, '$.descriptor.Http.url') LIKE '%token=d'",
        )
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(current, 4, "a kept channel plays the new URL");
    }

    #[test]
    fn channels_that_cannot_be_told_apart_get_their_own_id() {
        let addon_id = Uuid::new_v4();
        let channel = |name: &str, url: &str| {
            let ch = iptv::M3uChannel {
                name: name.into(),
                url: url.into(),
                ..Default::default()
            };
            channel_to_media(&ch, addon_id, "source", true)
        };
        let stored = |id: Uuid, title: &str, url: &str| StoredChannel {
            id,
            title: title.into(),
            tvg_id: None,
            url: url.into(),
        };
        let run = |mut items: Vec<db::Media>, stored: &[StoredChannel]| {
            keep_channel_ids(&mut items, stored);
            items
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };
        let id = |url: &str| Uuid::new_v5(&addon_id, url.as_bytes());

        // Same name and path twice: the query is all that tells them apart.
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let twins = [
            stored(a, "News", "http://p/x?ch=1"),
            stored(b, "News", "http://p/x?ch=2"),
        ];
        assert_eq!(
            run(
                vec![
                    channel("News", "http://p/x?ch=2"),
                    channel("News", "http://p/x?ch=3"),
                ],
                &twins,
            ),
            [b, id("http://p/x?ch=3")]
        );

        // A new channel doesn't take over from one that left.
        assert_eq!(
            run(
                vec![
                    channel("News", "http://p/x?ch=1"),
                    channel("Film", "http://p/x?ch=4"),
                ],
                &[
                    stored(a, "News", "http://p/x?ch=1"),
                    stored(b, "Sport", "http://p/x?ch=2"),
                ],
            ),
            [a, id("http://p/x?ch=4")]
        );

        // The id a URL once gave is kept by the channel that moved on from it.
        let first = id("http://p/x?t=1");
        let ids = run(
            vec![
                channel("News", "http://p/x?t=2"),
                channel("Film", "http://p/x?t=1"),
            ],
            &[stored(first, "News", "http://p/x?t=2")],
        );
        assert_eq!(ids[0], first);
        assert_ne!(ids[1], first);

        // Also when that channel is no longer in the playlist.
        let ids = run(
            vec![
                channel("Film", "http://p/x?t=1"),
                channel("Sport", "http://p/x?t=3"),
            ],
            &[stored(first, "News", "http://p/x?t=2")],
        );
        assert!(!ids.contains(&first));
        assert_ne!(ids[0], ids[1]);

        // The channel that has the stored URL now gets the id, in any order.
        let film = channel("Film", "http://p/x?ch=1");
        let news = channel("News", "http://p/x?ch=2");
        let news_was = [stored(a, "News", "http://p/x?ch=1")];
        let moved = id("http://p/x?ch=2");
        assert_eq!(run(vec![film.clone(), news.clone()], &news_was), [a, moved]);
        assert_eq!(run(vec![news, film], &news_was), [moved, a]);
    }

    #[test]
    fn both_presets_offer_the_group_lists_empty_by_default() {
        for meta in [IptvM3uPreset.metadata(), IptvXstreamPreset.metadata()] {
            let ids: Vec<&str> = meta
                .options
                .iter()
                .map(|o| {
                    o.id.as_str()
                })
                .collect();
            let switch = ids
                .iter()
                .position(|id| *id == "enable_new_channels")
                .unwrap();
            assert_eq!(
                ids[switch + 1..switch + 3],
                [
                    "enable_new_channels_groups",
                    "enable_new_channels_skip_groups"
                ],
                "{} should list the group options right after the switch",
                meta.id
            );
            for option in &meta.options[switch + 1..switch + 3] {
                assert!(matches!(option.kind, AddonOptionType::StringList));
                assert_eq!(option.default, None);
                assert!(!option.required);
            }
        }
    }

    #[test]
    fn group_patterns_match_whole_names_with_wildcards() {
        let matches = |pattern: &str, group: &str| {
            GroupPattern::parse(pattern)
                .unwrap()
                .matches(group)
        };
        assert!(matches("News", "news"));
        assert!(matches(" News ", "NEWS"));
        assert!(!matches("News", "News HD"));
        assert!(!matches("News", "World News"));
        assert!(matches("Sports*", "Sports"));
        assert!(matches("Sports*", "sports | HD"));
        assert!(!matches("Sports*", "US Sports"));
        assert!(matches("*Sports", "US Sports"));
        assert!(matches("*sport*", "UK: Sports HD"));
        assert!(matches("UK*HD", "UK: Sports HD"));
        assert!(!matches("UK*HD", "UK: Sports"));
        assert!(!matches("a*a", "a"));
        assert!(matches("*", "anything"));
        assert!(matches("UK (HD)", "uk (hd)"));
        assert!(!matches("U.K", "UxK"));
        assert!(GroupPattern::parse("  ").is_none());
    }

    #[test]
    fn group_lists_narrow_the_switch() {
        let new_channels = |cfg: serde_json::Value| NewChannels::from_cfg(&cfg);
        let groups = [Some("Sports HD"), Some("News"), Some("Adult XXX"), None];
        let enabled = |n: NewChannels| {
            groups
                .iter()
                .map(|g| n.enables(*g))
                .collect::<Vec<_>>()
        };

        // No lists, or empty ones: just the switch, as before.
        assert_eq!(
            enabled(new_channels(json!({}))),
            [false, false, false, false]
        );
        assert_eq!(
            enabled(new_channels(json!({ "enable_new_channels": true }))),
            [true, true, true, true]
        );
        assert_eq!(
            enabled(new_channels(json!({
                "enable_new_channels": true,
                "enable_new_channels_groups": [""],
                "enable_new_channels_skip_groups": [],
            }))),
            [true, true, true, true]
        );
        // The lists never enable anything with the switch off.
        assert_eq!(
            enabled(new_channels(json!({
                "enable_new_channels": false,
                "enable_new_channels_groups": ["Sports*"],
            }))),
            [false, false, false, false]
        );
        assert_eq!(
            enabled(new_channels(json!({
                "enable_new_channels": true,
                "enable_new_channels_groups": ["Sports*", "news"],
            }))),
            [true, true, false, false]
        );
        assert_eq!(
            enabled(new_channels(json!({
                "enable_new_channels": true,
                "enable_new_channels_skip_groups": ["Adult*"],
            }))),
            [true, true, false, true]
        );
        assert_eq!(
            enabled(new_channels(json!({
                "enable_new_channels": true,
                "enable_new_channels_groups": ["*"],
                "enable_new_channels_skip_groups": ["News"],
            }))),
            [true, false, true, false]
        );
    }

    #[tokio::test]
    async fn fetched_channels_follow_the_group_lists() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/list.m3u");
            then.status(200)
                .body(concat!(
                    "#EXTM3U\n",
                    "#EXTINF:-1 group-title=\"Sports HD\",Sports 1\nhttp://stream/1\n",
                    "#EXTINF:-1 group-title=\"News\",News 1\nhttp://stream/2\n",
                    "#EXTINF:-1 group-title=\"Adult\",Adult 1\nhttp://stream/3\n",
                ));
        });
        let config = crate::Config::default();
        let enabled = |extra: serde_json::Value| {
            let mut cfg = json!({
                "url": format!("{}/list.m3u", provider.base_url()),
                "enable_new_channels": true,
            });
            cfg.as_object_mut()
                .unwrap()
                .extend(
                    extra
                        .as_object()
                        .unwrap()
                        .clone(),
                );
            let caps = IptvM3uPreset
                .from_cfg(Uuid::new_v4(), &cfg, &config)
                .unwrap();
            async move {
                caps.catalog
                    .unwrap()
                    .catalog_stream(ctx, "all")
                    .await
                    .unwrap()
                    .unwrap()
                    .map(|m| (m.title, m.enabled))
                    .collect::<Vec<_>>()
                    .await
            }
        };
        let row = |title: &str, on: bool| (title.to_string(), on);

        assert_eq!(
            enabled(json!({})).await,
            [
                row("Sports 1", true),
                row("News 1", true),
                row("Adult 1", true)
            ]
        );
        assert_eq!(
            enabled(json!({ "enable_new_channels_groups": ["sports*", "News"] })).await,
            [
                row("Sports 1", true),
                row("News 1", true),
                row("Adult 1", false)
            ]
        );
        assert_eq!(
            enabled(json!({ "enable_new_channels_skip_groups": ["Adult*"] })).await,
            [
                row("Sports 1", true),
                row("News 1", true),
                row("Adult 1", false)
            ]
        );
    }
}

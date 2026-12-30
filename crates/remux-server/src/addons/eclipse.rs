use anyhow::{Result, anyhow};
use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;
use std::sync::{Arc, LazyLock};
use tracing::debug;
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonOption, AddonOptionType,
    AddonPreset, AddonPresetRegistration, ApiAddon, MediaKind, ResourceType,
    StreamAddon, stremio::StremioManifestUrl,
};
use crate::{
    AppContext, db,
    db::title_search::{normalize, strip_leading_article},
    stream::{StreamDescriptor, StreamInfo},
};

/// Eclipse manifests are not Stremio manifests: `resources` also lists
/// Eclipse-only entries (`settings`, `isrc`, `resolve`, ...) that the Stremio
/// parser rejects, so read only what we need and ignore the rest.
#[derive(Deserialize)]
struct EclipseManifest {
    #[serde(default)]
    id: String,
    #[serde(
        default,
        deserialize_with = "remux_sdks::stremio::deserialize_remux_block"
    )]
    remux: Option<remux_sdks::stremio::ManifestRemux>,
    #[serde(default)]
    resources: Vec<String>,
    #[serde(default)]
    types: Vec<String>,
}

impl EclipseManifest {
    fn info(&self) -> super::ManifestInfo {
        let mut resources: Vec<_> = self
            .resources
            .iter()
            .filter_map(|r| {
                r.parse::<ResourceType>()
                    .ok()
            })
            .filter(|r| matches!(r, ResourceType::Stream | ResourceType::Search))
            .map(|name| remux_sdks::stremio::ResourceRef {
                name,
                types: self
                    .types
                    .clone(),
                id_prefixes: None,
            })
            .collect();
        if self
            .remux
            .as_ref()
            .is_some_and(|r| r.api)
        {
            resources.push(super::api_resource());
        }
        let types = self
            .types
            .iter()
            .map(|t| {
                serde_json::from_value(serde_json::Value::String(t.clone()))
                    .unwrap_or(remux_sdks::stremio::MediaType::Other(t.clone()))
            })
            .collect();
        (resources, types)
    }
}

#[derive(Deserialize)]
struct EclipseSearchResponse {
    #[serde(default, deserialize_with = "readable_tracks")]
    tracks: Vec<EclipseTrack>,
}

/// Leaves out a track that can't be read, so that it doesn't cost the others.
fn readable_tracks<'de, D>(de: D) -> std::result::Result<Vec<EclipseTrack>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let tracks = Option::<Vec<serde_json::Value>>::deserialize(de)?.unwrap_or_default();
    Ok(tracks
        .into_iter()
        .filter_map(|track| serde_json::from_value(track).ok())
        .collect())
}

#[derive(Debug, Deserialize)]
struct EclipseTrack {
    id: String,
    title: String,
    artist: String,
    album: Option<String>,
    /// In seconds.
    duration: Option<f64>,
}

#[derive(Deserialize)]
struct EclipseStreamResponse {
    url: String,
    quality: Option<String>,
}

/// The track that is the wanted song: the same title by the same artist. With
/// several, the one named exactly so, then the one closest in length.
fn find_track<'a>(
    tracks: &'a [EclipseTrack],
    title: &str,
    artist: Option<&str>,
    seconds: Option<i64>,
) -> Option<&'a EclipseTrack> {
    let exact = normalize(title);
    let wanted = song_title(title);
    tracks
        .iter()
        .filter(|t| song_title(&t.title) == wanted)
        .filter(|t| artist.is_none_or(|artist| same_artist(artist, &t.artist)))
        .min_by_key(|t| {
            let off = match (seconds, t.duration) {
                (Some(seconds), Some(duration)) => {
                    (duration - seconds as f64).abs() as u64
                }
                _ => u64::MAX,
            };
            (normalize(&t.title) != exact, off)
        })
}

/// A song's title for comparing, without what says nothing about the recording:
/// guests and remasters. "(Live)" or "(Demo)" stays, because that is another one.
fn song_title(title: &str) -> String {
    static NOISE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?xi)
            \s* [(\[] (?: feat\b | ft\b | featuring\b | with\b ) [^)\]]* [)\]]
            | \s* [(\[] (?: \d{4}\s+ )? remaster(?:ed)? (?: \s+\d{4} )? [)\]]
            | \s+ -\s+ (?: \d{4}\s+ )? remaster(?:ed)? (?: \s+\d{4} )? $
            | \s+ (?: feat\b | ft\. | featuring\b ) [^(\[]* $",
        )
        .expect("valid regex")
    });
    normalize(&NOISE.replace_all(title, ""))
}

/// Whether two artist names share an artist: "Adele" and "Adele, Sam Smith" do,
/// "Queen" and "Queen Latifah" don't.
fn same_artist(a: &str, b: &str) -> bool {
    static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\s*[,;/&]\s*|\s+(?:and|x|vs\.?|with|feat\.?|ft\.?|featuring)\s+",
        )
        .expect("valid regex")
    });
    let names = |artist: &str| -> Vec<String> {
        SEPARATOR
            .split(artist)
            .chain(std::iter::once(artist))
            .map(|name| {
                let name = strip_leading_article(name).unwrap_or(name);
                normalize(name)
            })
            .filter(|name| !name.is_empty())
            .collect()
    };
    let b = names(b);
    names(a)
        .iter()
        .any(|name| b.contains(name))
}

/// Per-request timeout, set on each call (the shared client has none): covers
/// connecting, the whole response and its body, so a provider that stalls cannot hang startup or an addon reload.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn eclipse_from_cfg(cfg: &serde_json::Value) -> Result<AddonCapabilities> {
    let raw_url = cfg
        .get("manifest_url")
        .and_then(|v| v.as_str())
        .filter(|s| {
            !s.trim()
                .is_empty()
        })
        .ok_or_else(|| anyhow!("manifest_url is required"))?
        .to_string();
    let manifest_url = StremioManifestUrl::try_new(raw_url)
        .map_err(|e| anyhow!("Invalid manifest_url: {e}"))?;
    let client = super::make_http_client();
    let addon = Arc::new(EclipseAddon {
        manifest_url,
        client,
        manifest: Default::default(),
        manifest_id: Default::default(),
    });
    Ok(AddonCapabilities {
        kind: Some(addon.clone()),
        stream: Some(addon.clone()),
        api: Some(addon),
        ..Default::default()
    })
}

/// `base` with `segments` appended to its path. The query (an addon token may
/// live there) is kept and `query` is added to it; a trailing slash on the
/// base does not produce an empty segment.
pub(super) fn endpoint(
    base: &str,
    segments: &[&str],
    query: &[(&str, &str)],
) -> Result<url::Url> {
    let mut url = url::Url::parse(base)?;
    url.path_segments_mut()
        .map_err(|_| anyhow!("manifest_url cannot be a base"))?
        .pop_if_empty()
        .extend(segments);
    if !query.is_empty() {
        url.query_pairs_mut()
            .extend_pairs(query);
    }
    Ok(url)
}

/// Generic Eclipse addon: the user pastes their own manifest URL.
pub struct EclipsePreset;

inventory::submit! {
    AddonPresetRegistration(|| Box::new(EclipsePreset))
}

impl AddonPreset for EclipsePreset {
    fn id(&self) -> &'static str {
        "eclipse"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "eclipse".to_string(),
            display_name: "Eclipse music".to_string(),
            description: "Search and stream music from an Eclipse addon manifest"
                .to_string(),
            icon: None,
            supported_resources: vec![
                AddonMetadata::simple_resource(ResourceType::Stream),
                AddonMetadata::simple_resource(ResourceType::Search),
            ],
            supported_types: vec![
                MediaKind::Track,
                MediaKind::Album,
                MediaKind::Artist,
            ],
            supported_resources_user: vec![ResourceType::Stream, ResourceType::Search],
            supported_types_user: vec![
                MediaKind::Track,
                MediaKind::Album,
                MediaKind::Artist,
            ],
            options: vec![AddonOption {
                id: "manifest_url".to_string(),
                name: "Manifest URL".to_string(),
                description: Some(
                    "The manifest.json URL of your Eclipse addon. \
                     Examples of sites where you can get a manifest: \
                     https://nullbeat.thevolecitor.qzz.io, \
                     https://tido.tido.tido.rickyaddons.dpdns.org"
                        .to_string(),
                ),
                required: true,
                default: None,
                kind: AddonOptionType::Url,
            }],
        }
    }

    fn from_cfg(
        &self,
        _id: Uuid,
        cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        eclipse_from_cfg(cfg)
    }
}

pub struct EclipseAddon {
    manifest_url: StremioManifestUrl,
    client: reqwest::Client,
    manifest: super::ManifestCache,
    /// The `id` in the manifest, set when that is loaded.
    manifest_id: std::sync::OnceLock<String>,
}

impl ApiAddon for EclipseAddon {
    fn manifest_id(&self) -> Option<String> {
        self.manifest_id
            .get()
            .cloned()
    }

    fn address(&self) -> Result<url::Url> {
        Ok(url::Url::parse(self.base_url())?)
    }
}

impl EclipseAddon {
    fn base_url(&self) -> &str {
        self.manifest_url
            .as_ref()
    }
}

#[async_trait]
impl AddonKind for EclipseAddon {
    fn id(&self) -> &'static str {
        "eclipse"
    }

    async fn available_info(
        &self,
    ) -> Result<
        Option<(
            Vec<remux_sdks::stremio::ResourceRef>,
            Vec<remux_sdks::stremio::MediaType>,
        )>,
    > {
        let info = self
            .manifest
            .get_or_fetch(|| async {
                let manifest = self
                    .client
                    .get(endpoint(self.base_url(), &["manifest.json"], &[])?)
                    .timeout(REQUEST_TIMEOUT)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<EclipseManifest>()
                    .await?;
                if !manifest
                    .id
                    .is_empty()
                {
                    let _ = self
                        .manifest_id
                        .set(
                            manifest
                                .id
                                .clone(),
                        );
                }
                Ok(manifest.info())
            })
            .await?;
        Ok(Some(info))
    }
}

#[async_trait]
impl StreamAddon for EclipseAddon {
    fn supports(&self, media: &db::Media) -> bool {
        matches!(
            media.kind,
            db::MediaKind::Track | db::MediaKind::Album | db::MediaKind::Artist
        )
    }

    async fn get_streams(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        _id_prefixes: Option<&[String]>,
    ) -> Result<Vec<StreamInfo>> {
        eclipse_streams(&self.client, self.base_url(), media, ctx).await
    }
}

async fn eclipse_streams(
    client: &reqwest::Client,
    base_url: &str,
    media: &db::Media,
    ctx: &AppContext,
) -> Result<Vec<StreamInfo>> {
    // Build query: include artist name when available. Prefer the artist row
    // (grandparent for tracks); playlist imports have no artist row, so fall
    // back to the flat artist name stored on the track itself.
    let gp_title = match media.grandparent_id {
        Some(gp_id) => db::Media::get_by_id(&ctx.db, &gp_id)
            .await
            .ok()
            .flatten()
            .map(|m| m.title),
        None => None,
    };
    let query = media.track_search_query_from(gp_title.as_deref());

    let search_url = endpoint(base_url, &["search"], &[("q", &query)])?;
    let resp = client
        .get(search_url)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .json::<EclipseSearchResponse>()
        .await?;

    // No other song in its place: nothing plays rather than the wrong one.
    let artist = media.artist_name_from(gp_title.as_deref());
    let Some(track) = find_track(&resp.tracks, &media.title, artist, media.runtime)
    else {
        debug!(
            title = %media.title,
            results = resp
                .tracks
                .len(),
            "eclipse: none of the results is this song"
        );
        return Ok(vec![]);
    };

    let stream_url = endpoint(base_url, &["stream", &track.id], &[])?;
    let stream_resp = client
        .get(stream_url)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .json::<EclipseStreamResponse>()
        .await?;

    Ok(vec![StreamInfo {
        descriptor: StreamDescriptor::http(stream_resp.url),
        name: Some(match stream_resp.quality {
            Some(quality) => format!("Eclipse · {quality}"),
            None => "Eclipse".to_string(),
        }),
        description: Some(match &track.album {
            Some(album) => format!("{} · {album}", track.artist),
            None => track
                .artist
                .clone(),
        }),
        duration: track
            .duration
            .map(|seconds| seconds as i64),
        ..Default::default()
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generic_preset_requires_a_manifest_url() {
        assert!(eclipse_from_cfg(&json!({})).is_err());
        assert!(eclipse_from_cfg(&json!({ "manifest_url": "  " })).is_err());
        assert!(
            eclipse_from_cfg(
                &json!({ "manifest_url": "https://example.com/abc/manifest.json" })
            )
            .is_ok()
        );
    }

    #[test]
    fn manifest_with_eclipse_only_resources_parses() {
        let manifest: EclipseManifest = serde_json::from_value(json!({
            "id": "x", "name": "x", "version": "1.0.0",
            "types": ["track", "album"],
            "resources": ["search", "stream", "settings", "catalog", "isrc"],
        }))
        .unwrap();
        let (resources, types) = manifest.info();
        let names: Vec<_> = resources
            .iter()
            .map(|r| {
                r.name
                    .clone()
            })
            .collect();
        assert_eq!(names, vec![ResourceType::Search, ResourceType::Stream]);
        assert_eq!(types.len(), 2);
    }

    #[test]
    fn endpoint_keeps_the_query_and_never_doubles_slashes() {
        let url = |base, seg: &[&str], q: &[(&str, &str)]| {
            endpoint(base, seg, q)
                .unwrap()
                .to_string()
        };
        assert_eq!(
            url("https://h/addon?token=abc", &["manifest.json"], &[]),
            "https://h/addon/manifest.json?token=abc"
        );
        assert_eq!(
            url("https://h/", &["search"], &[("q", "a b")]),
            "https://h/search?q=a+b"
        );
        assert_eq!(
            url("https://h/a/b/", &["stream", "x/y"], &[]),
            "https://h/a/b/stream/x%2Fy"
        );
    }

    #[test]
    fn the_manifest_url_option_is_required() {
        assert!(
            EclipsePreset
                .metadata()
                .options[0]
                .required
        );
    }

    fn tracks(value: serde_json::Value) -> Vec<EclipseTrack> {
        serde_json::from_value::<EclipseSearchResponse>(value)
            .unwrap()
            .tracks
    }

    #[test]
    fn an_incomplete_track_does_not_cost_the_others() {
        // Only id, title and artist are required.
        let found = tracks(json!({ "tracks": [
            { "id": "1", "title": "Hello", "artist": "Adele" },
            { "id": "2", "title": "No artist" },
            { "id": "3", "title": "Hello", "artist": "Adele", "album": null, "duration": 295.4 },
        ]}));
        let ids: Vec<_> = found
            .iter()
            .map(|t| {
                t.id.as_str()
            })
            .collect();
        assert_eq!(ids, ["1", "3"]);

        // An answer with only albums has no tracks at all.
        assert!(tracks(json!({ "albums": [] })).is_empty());
        assert!(tracks(json!({ "tracks": null })).is_empty());
        let stream: EclipseStreamResponse =
            serde_json::from_value(json!({ "url": "https://h/a.flac" })).unwrap();
        assert_eq!(stream.quality, None);
    }

    #[test]
    fn finds_the_song_and_nothing_else() {
        let found = tracks(json!({ "tracks": [
            { "id": "cover", "title": "Hello", "artist": "Some Cover Band", "duration": 295 },
            { "id": "live", "title": "Hello (Live)", "artist": "Adele", "duration": 295 },
            { "id": "short", "title": "Hello", "artist": "Adele", "duration": 200 },
            { "id": "right", "title": "HELLO", "artist": "Adele & Guest", "duration": 296 },
        ]}));
        let find = |title, artist, seconds| {
            find_track(&found, title, artist, seconds).map(|t| {
                t.id.as_str()
            })
        };
        assert_eq!(find("Hello", Some("Adele"), Some(295)), Some("right"));
        assert_eq!(find("Hello", Some("Adele"), None), Some("short"));
        assert_eq!(find("Hello (Live)", Some("Adele"), None), Some("live"));
        assert_eq!(find("Hello", Some("Lionel Richie"), Some(295)), None);
        assert_eq!(find("Someone Like You", Some("Adele"), None), None);
        // Without a known artist only the title can decide.
        assert_eq!(find("Hello", None, None), Some("cover"));
    }

    #[test]
    fn titles_differ_only_when_the_recording_does() {
        for same in [
            "21 grammes",
            "21 grammes (feat. pablopablo)",
            "21 grammes [ft. pablopablo]",
            "21 grammes feat. pablopablo",
            "21 Grammes - Remastered 2011",
            "21 grammes - 2011 Remaster",
            "21 grammes (Remastered)",
        ] {
            assert_eq!(song_title(same), "21 grammes", "{same}");
        }
        for other in [
            "21 grammes (Live)",
            "21 grammes (Demo)",
            "21 grammes - Live (feat. pablopablo)",
            "21 grammes with strings",
        ] {
            assert_ne!(song_title(other), "21 grammes", "{other}");
        }
        assert_eq!(song_title("Déjà Vu"), song_title("Deja vu"));
    }

    #[test]
    fn artists_match_on_a_shared_name() {
        for (a, b) in [
            ("Adele", "adele"),
            ("Adele", "Adele, Sam Smith"),
            ("Simon & Garfunkel", "Simon and Garfunkel"),
            ("The Beatles", "Beatles"),
            ("Beyoncé", "Beyonce feat. JAY-Z"),
            ("Earth, Wind & Fire", "Earth, Wind & Fire"),
        ] {
            assert!(same_artist(a, b), "{a} / {b}");
        }
        for (a, b) in [("Queen", "Queen Latifah"), ("Adele", "Adele Tribute Band")] {
            assert!(!same_artist(a, b), "{a} / {b}");
        }
    }

    #[tokio::test]
    async fn no_stream_is_asked_for_when_the_song_is_not_found() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/search");
            then.status(200)
                .json_body(json!({ "tracks": [
                    { "id": "cover", "title": "Hello", "artist": "Some Cover Band" },
                    { "id": "right", "title": "Hello", "artist": "Adele" },
                ]}));
        });
        let right = server.mock(|when, then| {
            when.path("/stream/right");
            then.status(200)
                .json_body(json!({ "url": "https://h/hello.flac" }));
        });
        let cover = server.mock(|when, then| {
            when.path("/stream/cover");
            then.status(200)
                .json_body(json!({ "url": "https://h/cover.flac" }));
        });
        let song = |artist: &str| db::Media {
            kind: db::MediaKind::Track,
            title: "Hello".to_string(),
            external_ids: db::ExternalIds {
                artist_name: Some(artist.to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let client = reqwest::Client::new();
        let ctx = &guard.0;

        let found = eclipse_streams(&client, &server.base_url(), &song("Adele"), ctx)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0]
                .name
                .as_deref(),
            Some("Eclipse")
        );
        assert_eq!(
            found[0]
                .description
                .as_deref(),
            Some("Adele")
        );

        let missing =
            eclipse_streams(&client, &server.base_url(), &song("Lionel Richie"), ctx)
                .await
                .unwrap();
        assert!(missing.is_empty());
        right.assert_hits(1);
        cover.assert_hits(0);
    }
}

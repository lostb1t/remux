//! A recording still in progress, served as an HLS EVENT playlist (one that
//! only grows and has no `#EXT-X-ENDLIST` yet), such as a Dispatcharr
//! recording.
//!
//! ffmpeg reads such a playlist as live and starts near its end, and with the
//! item's runtime as a fixed length our own VOD playlist lists segments that
//! don't exist yet. Instead the client gets the provider's playlist itself,
//! with its segments proxied through us and an `#EXT-X-START` that starts it
//! at the beginning (or the resume position). The player then seeks through
//! what's recorded so far, follows the playlist as it grows, and treats it as
//! an ordinary video once the recording ends.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use url::Url;
use uuid::Uuid;

use crate::stream::StreamDescriptor;

/// How long the probe in PlaybackInfo may wait for the playlist.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// A media playlist as fetched: its text, and the URL its relative URIs
/// resolve against (after redirects and a master playlist's first variant).
#[derive(Debug, Clone)]
pub struct MediaPlaylist {
    pub url: Url,
    pub body: String,
}

impl MediaPlaylist {
    /// Whether the playlist is a recording still going: an EVENT playlist
    /// without `#EXT-X-ENDLIST`.
    pub fn is_growing(&self) -> bool {
        is_growing(&self.body)
    }

    /// Whether we can play the recording through [`rewrite`]: still going, and
    /// not encrypted, since its key URIs aren't proxied.
    pub fn is_playable_recording(&self) -> bool {
        self.is_growing() && !is_encrypted(&self.body)
    }

    /// Seconds recorded so far: the sum of the segment durations.
    pub fn recorded_secs(&self) -> f64 {
        recorded_secs(&self.body)
    }

    /// The upstream URL of a segment the rewritten playlist names (see
    /// [`rewrite`]).
    pub fn segment_url(&self, segment: Segment) -> Option<Url> {
        let uri = match segment {
            Segment::Init(n) => self
                .body
                .lines()
                .filter_map(map_uri)
                .nth(n)?,
            Segment::Media(n) => segment_uris(&self.body).nth(n)?,
        };
        self.url
            .join(uri)
            .ok()
    }
}

/// A segment of the rewritten playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    /// The nth `#EXT-X-MAP` initialization section of an fMP4 playlist: a
    /// new one may follow a discontinuity.
    Init(usize),
    /// The nth media segment, counted from the start of the playlist. An
    /// EVENT playlist only ever appends, so the count stays stable.
    Media(usize),
}

impl Segment {
    /// Parses the file name the rewritten playlist gives a segment:
    /// `init0.mp4`, or its index with the upstream extension, as in `12.ts`.
    pub fn parse(file: &str) -> Option<Self> {
        let stem = file
            .split_once('.')
            .map_or(file, |(stem, _)| stem);
        if let Some(n) = stem.strip_prefix("init") {
            return n
                .parse()
                .ok()
                .map(Self::Init);
        }
        stem.parse()
            .ok()
            .map(Self::Media)
    }
}

fn is_growing(body: &str) -> bool {
    let mut event = false;
    for line in body
        .lines()
        .map(str::trim)
    {
        if line == "#EXT-X-ENDLIST" {
            return false;
        }
        if line
            .strip_prefix("#EXT-X-PLAYLIST-TYPE:")
            .is_some_and(|kind| kind.trim() == "EVENT")
        {
            event = true;
        }
    }
    event
}

fn recorded_secs(body: &str) -> f64 {
    body.lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("#EXTINF:")
        })
        .filter_map(|rest| {
            rest.split(',')
                .next()?
                .trim()
                .parse::<f64>()
                .ok()
        })
        .sum()
}

/// The URI lines of a playlist: segments in a media playlist, variants in a
/// master one.
fn segment_uris(body: &str) -> impl Iterator<Item = &str> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

/// The `URI` of an `#EXT-X-MAP` line.
fn map_uri(line: &str) -> Option<&str> {
    let attrs = line
        .trim()
        .strip_prefix("#EXT-X-MAP:")?;
    let start = attrs.find("URI=\"")? + "URI=\"".len();
    let len = attrs[start..].find('"')?;
    Some(&attrs[start..start + len])
}

/// Whether segments are encrypted: an `#EXT-X-KEY` with a method other than
/// `NONE`.
fn is_encrypted(body: &str) -> bool {
    body.lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("#EXT-X-KEY:")
        })
        .any(|attrs| !attrs.contains("METHOD=NONE"))
}

/// Whether a master playlist has renditions in playlists of their own, such as
/// a separate audio track: the variant alone would play without them.
fn has_separate_renditions(body: &str) -> bool {
    body.lines()
        .map(str::trim)
        .any(|line| line.starts_with("#EXT-X-MEDIA:") && line.contains("URI=\""))
}

fn is_master(body: &str) -> bool {
    body.lines()
        .any(|line| {
            line.trim()
                .starts_with("#EXT-X-STREAM-INF")
        })
}

/// The extension of a URI's path, with its dot, or nothing.
fn extension(uri: &str) -> &str {
    let path = uri
        .split(['?', '#'])
        .next()
        .unwrap_or_default();
    let file = path
        .rsplit('/')
        .next()
        .unwrap_or_default();
    file.rfind('.')
        .map_or("", |dot| &file[dot..])
}

/// The playlist for the client: every segment (and the `#EXT-X-MAP`) as a
/// relative URL to our segment route, carrying the token, and an
/// `#EXT-X-START` at `start_secs` in place of any the provider set.
pub fn rewrite(body: &str, start_secs: f64, token: &str) -> String {
    let token = urlencoding::encode(token);
    let mut out = String::with_capacity(body.len() + body.len() / 2);
    let mut n = 0usize;
    let mut maps = 0usize;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT-X-START:") {
            continue;
        }
        if let Some(uri) = map_uri(trimmed) {
            let ext = extension(uri);
            out.push_str(&trimmed.replace(
                &format!("URI=\"{uri}\""),
                &format!("URI=\"init{maps}{ext}?ApiKey={token}\""),
            ));
            maps += 1;
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            let ext = extension(trimmed);
            out.push_str(&format!("{n}{ext}?ApiKey={token}"));
            n += 1;
        } else {
            out.push_str(trimmed);
        }
        out.push('\n');
        if trimmed == "#EXTM3U" {
            out.push_str(&format!(
                "#EXT-X-START:TIME-OFFSET={:.3},PRECISE=YES\n",
                start_secs.max(0.0)
            ));
        }
    }
    out
}

/// Fetches the media playlist behind an HTTP stream: following redirects, and
/// a master playlist's first variant.
pub async fn fetch(descriptor: &StreamDescriptor) -> Result<MediaPlaylist> {
    let StreamDescriptor::Http {
        url,
        request_headers,
        ..
    } = descriptor
    else {
        bail!("not an HTTP stream");
    };
    let mut playlist = fetch_one(url, request_headers).await?;
    if is_master(&playlist.body) {
        if has_separate_renditions(&playlist.body) {
            bail!("master playlist with separate renditions");
        }
        let variant = segment_uris(&playlist.body)
            .next()
            .context("master playlist without variants")?;
        let variant = playlist
            .url
            .join(variant)?;
        playlist = fetch_one(variant.as_str(), request_headers).await?;
    }
    Ok(playlist)
}

async fn fetch_one(
    url: &str,
    request_headers: &std::collections::HashMap<String, String>,
) -> Result<MediaPlaylist> {
    let mut req = crate::stream::STREAM_PROXY_CLIENT
        .get(url)
        .timeout(FETCH_TIMEOUT);
    for (name, value) in request_headers {
        req = req.header(name.as_str(), value.as_str());
    }
    let resp = req
        .send()
        .await?
        .error_for_status()?;
    let url = resp
        .url()
        .clone();
    let body = resp
        .text()
        .await?;
    if !body
        .trim_start()
        .starts_with("#EXTM3U")
    {
        bail!("not an HLS playlist");
    }
    Ok(MediaPlaylist { url, body })
}

/// How long a fetched playlist answers segment requests. The player reloads
/// the playlist about every segment duration, so the segment it asks for is
/// almost always in the copy it was just served.
const RECENT_TTL: Duration = Duration::from_secs(30);

/// The last playlist fetched for each recording, by stream id.
static RECENT: LazyLock<Mutex<HashMap<Uuid, (Instant, Arc<MediaPlaylist>)>>> =
    LazyLock::new(Default::default);

/// Keeps a just-fetched playlist for the recording's segment requests.
pub fn remember(id: Uuid, playlist: MediaPlaylist) {
    let now = Instant::now();
    let mut recent = RECENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    recent.retain(|_, (at, _)| now.duration_since(*at) < RECENT_TTL);
    recent.insert(id, (now, Arc::new(playlist)));
}

fn recent(id: Uuid) -> Option<Arc<MediaPlaylist>> {
    let recent = RECENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    recent
        .get(&id)
        .filter(|(at, _)| at.elapsed() < RECENT_TTL)
        .map(|(_, playlist)| playlist.clone())
}

/// The upstream URL of a recording's segment: from the playlist last served
/// for it, or, for a segment that one doesn't name yet, a fresh fetch.
pub async fn segment_url(
    id: Uuid,
    descriptor: &StreamDescriptor,
    segment: Segment,
) -> Result<Option<Url>> {
    if let Some(url) = recent(id).and_then(|playlist| playlist.segment_url(segment)) {
        return Ok(Some(url));
    }
    let playlist = fetch(descriptor).await?;
    let url = playlist.segment_url(segment);
    remember(id, playlist);
    Ok(url)
}

/// Whether a stream may be a recording in progress, worth fetching its
/// playlist for: an HTTP stream that probed as HLS or names an `.m3u8`.
pub fn may_be_recording(descriptor: &StreamDescriptor, probed_as_hls: bool) -> bool {
    let StreamDescriptor::Http { url, .. } = descriptor else {
        return false;
    };
    probed_as_hls
        || Url::parse(url).is_ok_and(|url| {
            url.path()
                .to_ascii_lowercase()
                .ends_with(".m3u8")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROWING: &str = "#EXTM3U\n\
        #EXT-X-VERSION:3\n\
        #EXT-X-PLAYLIST-TYPE:EVENT\n\
        #EXT-X-TARGETDURATION:6\n\
        #EXT-X-MEDIA-SEQUENCE:0\n\
        #EXTINF:6.000,\n\
        seg/000.ts\n\
        #EXTINF:6.000,\n\
        seg/001.ts?t=1\n\
        #EXTINF:4.5,\n\
        https://cdn.example/seg/002.ts\n";

    fn playlist(body: &str) -> MediaPlaylist {
        MediaPlaylist {
            url: Url::parse("http://dispatcharr.lan/rec/42/index.m3u8").unwrap(),
            body: body.to_string(),
        }
    }

    #[test]
    fn an_event_playlist_without_an_end_is_growing() {
        assert!(playlist(GROWING).is_growing());
        let finished = format!("{GROWING}#EXT-X-ENDLIST\n");
        assert!(!playlist(&finished).is_growing());
        let live = GROWING.replace("#EXT-X-PLAYLIST-TYPE:EVENT\n", "");
        assert!(!playlist(&live).is_growing());
        let vod = GROWING.replace("EVENT", "VOD");
        assert!(!playlist(&vod).is_growing());
    }

    #[test]
    fn recorded_secs_sums_the_segments() {
        assert!((playlist(GROWING).recorded_secs() - 16.5).abs() < 1e-9);
    }

    #[test]
    fn rewrite_points_segments_at_our_route_and_starts_where_asked() {
        let out = rewrite(GROWING, 0.0, "a b");
        let lines: Vec<_> = out
            .lines()
            .collect();
        assert_eq!(lines[0], "#EXTM3U");
        assert_eq!(lines[1], "#EXT-X-START:TIME-OFFSET=0.000,PRECISE=YES");
        assert!(lines.contains(&"#EXT-X-PLAYLIST-TYPE:EVENT"));
        let uris: Vec<_> = lines
            .into_iter()
            .filter(|l| !l.starts_with('#'))
            .collect();
        assert_eq!(
            uris,
            [
                "0.ts?ApiKey=a%20b",
                "1.ts?ApiKey=a%20b",
                "2.ts?ApiKey=a%20b"
            ]
        );
        assert!(rewrite(GROWING, 754.25, "t").contains("TIME-OFFSET=754.250,"));
    }

    #[test]
    fn rewrite_replaces_the_providers_start() {
        let body = GROWING.replace(
            "#EXT-X-VERSION:3\n",
            "#EXT-X-VERSION:3\n#EXT-X-START:TIME-OFFSET=-18\n",
        );
        let out = rewrite(&body, 0.0, "t");
        assert_eq!(
            out.matches("#EXT-X-START")
                .count(),
            1
        );
        assert!(!out.contains("-18"));
    }

    #[test]
    fn segments_resolve_against_the_playlist_url() {
        let p = playlist(GROWING);
        assert_eq!(
            p.segment_url(Segment::Media(0))
                .unwrap()
                .as_str(),
            "http://dispatcharr.lan/rec/42/seg/000.ts"
        );
        assert_eq!(
            p.segment_url(Segment::Media(1))
                .unwrap()
                .as_str(),
            "http://dispatcharr.lan/rec/42/seg/001.ts?t=1"
        );
        assert_eq!(
            p.segment_url(Segment::Media(2))
                .unwrap()
                .as_str(),
            "https://cdn.example/seg/002.ts"
        );
        assert_eq!(p.segment_url(Segment::Media(3)), None);
    }

    #[test]
    fn each_fmp4_init_section_is_proxied_as_its_own() {
        let body = GROWING
            .replace(
                "#EXT-X-MEDIA-SEQUENCE:0\n",
                "#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n",
            )
            .replace(
                "#EXTINF:4.5,\n",
                "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-b.mp4\"\n#EXTINF:4.5,\n",
            );
        let out = rewrite(&body, 0.0, "t");
        assert!(out.contains("#EXT-X-MAP:URI=\"init0.mp4?ApiKey=t\""));
        assert!(out.contains("#EXT-X-MAP:URI=\"init1.mp4?ApiKey=t\""));
        let p = playlist(&body);
        assert_eq!(
            p.segment_url(Segment::Init(0))
                .unwrap()
                .as_str(),
            "http://dispatcharr.lan/rec/42/init.mp4"
        );
        assert_eq!(
            p.segment_url(Segment::Init(1))
                .unwrap()
                .as_str(),
            "http://dispatcharr.lan/rec/42/init-b.mp4"
        );
    }

    #[test]
    fn an_encrypted_recording_is_not_played_through_us() {
        let body = GROWING.replace(
            "#EXT-X-MEDIA-SEQUENCE:0\n",
            "#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n",
        );
        assert!(!playlist(&body).is_playable_recording());
        let clear = GROWING.replace(
            "#EXT-X-MEDIA-SEQUENCE:0\n",
            "#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-KEY:METHOD=NONE\n",
        );
        assert!(playlist(&clear).is_playable_recording());
    }

    #[test]
    fn only_a_rendition_with_its_own_playlist_counts_as_separate() {
        let separate = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",URI=\"audio.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nvideo.m3u8\n";
        assert!(has_separate_renditions(separate));
        let muxed = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"cc\",NAME=\"cc\",INSTREAM-ID=\"CC1\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1\nvideo.m3u8\n";
        assert!(!has_separate_renditions(muxed));
    }

    #[test]
    fn segment_file_names_parse() {
        assert_eq!(Segment::parse("12.ts"), Some(Segment::Media(12)));
        assert_eq!(Segment::parse("3"), Some(Segment::Media(3)));
        assert_eq!(Segment::parse("init1.mp4"), Some(Segment::Init(1)));
        assert_eq!(Segment::parse("playlist.m3u8"), None);
    }
}

//! Reading the subtitle renditions of an HLS master playlist.
//!
//! ffprobe reports only the streams of the variant a master's
//! `#EXT-X-STREAM-INF` points at, so `#EXT-X-MEDIA:TYPE=SUBTITLES` renditions
//! (a separate playlist each) never reach `MediaSourceInfo`. They are parsed
//! here, straight from the playlist text, and exposed as subtitle streams so
//! clients can offer them.
//!
//! Rendition URIs carry the source's credentials in their query string (an
//! IPTV token, for instance), so nothing in this module is logged: callers
//! that rewrite a URI must keep its query intact (see [`resolve_uri`]).

use crate::{api, device_profile::SubtitleCodec};

/// Whether two URLs share scheme, host and port: the only case in which a
/// credential meant for one may be sent to (or inherited by) the other.
pub(crate) fn same_origin(a: &url::Url, b: &url::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// A master cannot usefully offer more renditions than a player can list; the
/// cap also bounds what a hostile playlist can make us allocate.
const MAX_RENDITIONS: usize = 64;

/// One `#EXT-X-MEDIA:TYPE=SUBTITLES` entry of a master playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubtitleRendition {
    /// `GROUP-ID`, the group a variant joins with `SUBTITLES="…"`.
    pub group_id: Option<String>,
    /// `NAME`, the label the provider gives the rendition.
    pub name: Option<String>,
    /// `LANGUAGE`, as the provider writes it (`en`, `eng`, …).
    pub language: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    /// The rendition's media playlist URI (absolute or relative to the
    /// master), kept exactly as written, query string included.
    pub uri: String,
}

impl SubtitleRendition {
    /// A `MediaStream.Title`: the provider's label, or its language.
    fn title(&self) -> Option<String> {
        self.name
            .clone()
            .or_else(|| {
                self.language
                    .clone()
            })
    }
}

/// The subtitle renditions of an HLS master playlist, in playlist order.
///
/// A media playlist, or a master without subtitle renditions, yields an
/// empty list: callers then behave exactly as before. Malformed
/// `#EXT-X-MEDIA` lines are skipped, never an error, because a stream that
/// ffprobe could probe must keep playing.
pub(crate) fn subtitle_renditions(playlist: &str) -> Vec<SubtitleRendition> {
    playlist
        .lines()
        .filter_map(|line| clean_line(line).strip_prefix("#EXT-X-MEDIA:"))
        .filter_map(parse_media_tag)
        .take(MAX_RENDITIONS)
        .collect()
}

/// A playlist line without a leading BOM or surrounding whitespace. A BOM on
/// the first line must not turn `#EXTM3U` into a segment URI.
fn clean_line(line: &str) -> &str {
    line.trim_start_matches('\u{feff}')
        .trim()
}

fn parse_media_tag(tag: &str) -> Option<SubtitleRendition> {
    let attributes = parse_attributes(tag);
    let get = |key: &str| {
        attributes
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| *value)
    };
    // CLOSED-CAPTIONS have no URI (they ride in the video), and AUDIO/VIDEO
    // renditions are not subtitles: only SUBTITLES is read.
    if !get("TYPE").is_some_and(|value| value.eq_ignore_ascii_case("SUBTITLES")) {
        return None;
    }
    let uri = get("URI")?.trim();
    if uri.is_empty() {
        return None;
    }
    Some(SubtitleRendition {
        group_id: get("GROUP-ID").map(str::to_string),
        name: get("NAME").map(str::to_string),
        language: get("LANGUAGE")
            .map(str::trim)
            .filter(|language| !language.is_empty())
            .map(str::to_string),
        is_default: get("DEFAULT")
            .is_some_and(|value| value.eq_ignore_ascii_case("YES")),
        is_forced: get("FORCED").is_some_and(|value| value.eq_ignore_ascii_case("YES")),
        uri: uri.to_string(),
    })
}

/// An HLS attribute list: `KEY=value,KEY="quoted, value"`. This is the
/// attribute grammar of `#EXTINF`, `#EXT-X-MEDIA` and `#EXT-X-STREAM-INF`.
/// Values borrow `input`; a rendition is copied out of them only once.
fn parse_attributes(input: &str) -> Vec<(&str, &str)> {
    let mut attributes = Vec::new();
    let mut rest = input.trim();
    while !rest.is_empty() {
        let key_start = rest
            .find(|c: char| !matches!(c, ',' | ' ' | '\t'))
            .unwrap_or(rest.len());
        rest = &rest[key_start..];
        let Some(eq) = rest.find('=') else {
            break;
        };
        let key = rest[..eq].trim();
        let after = &rest[eq + 1..];
        if let Some(quoted) = after.strip_prefix('"') {
            let Some(end) = quoted.find('"') else {
                // An unclosed quote: take the rest as the value, as the M3U
                // channel parser does, rather than dropping the attribute.
                attributes.push((key, quoted.trim()));
                break;
            };
            attributes.push((key, &quoted[..end]));
            rest = &quoted[end + 1..];
        } else {
            let end = after
                .find(',')
                .unwrap_or(after.len());
            attributes.push((key, after[..end].trim()));
            rest = &after[end..];
        }
        rest = rest.trim_start_matches([',', ' ', '\t']);
    }
    attributes
}

/// Resolve a URI a playlist names against that playlist's URL.
///
/// A relative reference without a query has no query of its own, so plain
/// URL resolution would drop the base's query string — and with it the
/// source token (`subs.m3u8?token=…` + `seg1.vtt`). The base's query pairs
/// are inherited only when the resolved URL stays on the base's origin: an
/// absolute, protocol-relative or backslash-obfuscated reference to another
/// host must never receive them (that host did not get the credentials
/// either, see `HlsUpstream`). A reference that carries its own query keeps
/// it, and gains the base pairs it does not name (`seg.vtt?range=1` keeps
/// `token=`).
pub(crate) fn resolve_uri(base: &url::Url, uri: &str) -> Option<url::Url> {
    let mut resolved = base
        .join(uri)
        .ok()?;
    if !same_origin(base, &resolved) {
        return Some(resolved);
    }
    let Some(base_query) = base.query() else {
        return Some(resolved);
    };
    let resolved_query = resolved
        .query()
        .unwrap_or_default();
    let named = |pair: &str| {
        pair.split('=')
            .next()
            .unwrap_or_default()
            .to_string()
    };
    let existing: std::collections::HashSet<String> = resolved_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(named)
        .collect();
    let missing: Vec<&str> = base_query
        .split('&')
        .filter(|pair| !pair.is_empty() && !existing.contains(&named(pair)))
        .collect();
    if !missing.is_empty() {
        let mut merged = resolved_query.to_string();
        for pair in missing {
            if !merged.is_empty() {
                merged.push('&');
            }
            merged.push_str(pair);
        }
        resolved.set_query(Some(&merged));
    }
    Some(resolved)
}

/// A URI component with everything outside RFC 3986's unreserved set percent
/// encoded, for a value interpolated into a playlist URI (a session id).
pub(crate) fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The subtitle `MediaStream` for a rendition, numbered `index`.
pub(crate) fn rendition_media_stream(
    index: i64,
    rendition: &SubtitleRendition,
) -> api::MediaStream {
    let codec = SubtitleCodec::WebVtt.to_string();
    let language = rendition
        .language
        .as_deref()
        .map(super::probe::normalize_lang);
    let meta = super::probe::StreamMeta {
        language,
        codec: Some(&codec),
        profile: None,
        channels: None,
        channel_layout: None,
        width: None,
        height: None,
        video_range_type: None,
        is_default: rendition.is_default,
        is_forced: rendition.is_forced,
        // A rendition is a stream of its own, not part of the variant file.
        is_external: true,
        is_hearing_impaired: false,
        title: None,
    };
    let display_title = super::probe::display_title_subtitle(&meta);
    let mut stream = api::MediaStream {
        type_: api::MediaStreamType::Subtitle,
        index,
        codec: Some(codec),
        is_default: rendition.is_default,
        is_external: true,
        is_forced: rendition.is_forced,
        localized_undefined: Some("Undefined".to_string()),
        localized_default: Some("Default".to_string()),
        localized_forced: Some("Forced".to_string()),
        localized_external: Some("External".to_string()),
        localized_hearing_impaired: Some("Hearing Impaired".to_string()),
        display_title,
        language: language.map(str::to_string),
        title: rendition.title(),
        // Jellyfin's SubtitleDeliveryMethod.Hls: the client fetches the
        // rendition from the HLS manifest, not a sidecar URL.
        delivery_method: Some(api::SubtitleDeliveryMethod::Hls),
        ..Default::default()
    };
    stream.is_text_subtitle_stream = stream.is_text_subtitle_stream();
    stream
}

/// A rendition advertised by our own master, with the `MediaStream.Index`
/// the client uses to ask for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdvertisedRendition {
    pub index: i64,
    pub rendition: SubtitleRendition,
}

/// `master` plus one `#EXT-X-MEDIA:TYPE=SUBTITLES` line per rendition, all in
/// one group that every variant is joined to (as Jellyfin's
/// `DynamicHlsHelper` does). Rendition URIs are built by `rendition_uri` from
/// the stream index, so the caller decides where its own routes live.
///
/// `selected_index` is the subtitle the session actually plays (the client's
/// choice, or the one PlaybackInfo resolved): only it is `DEFAULT=YES`, and a
/// default is always `AUTOSELECT=YES` (RFC 8216 forbids the combination
/// `DEFAULT=YES,AUTOSELECT=NO`). Nothing else is autoselectable, so a track
/// the user turned off is never enabled behind their back.
///
/// Returns `master` unchanged when there is no variant to attach the group
/// to.
pub(crate) fn add_subtitle_renditions(
    master: &str,
    renditions: &[AdvertisedRendition],
    selected_index: Option<i64>,
    rendition_uri: impl Fn(i64) -> String,
) -> String {
    if renditions.is_empty()
        || !master
            .lines()
            .any(|line| line.starts_with("#EXT-X-STREAM-INF:"))
    {
        return master.to_string();
    }
    // A variant may already name a subtitle group; join it instead of
    // declaring a second one the variant would not reference.
    let group = master
        .lines()
        .filter_map(|line| line.strip_prefix("#EXT-X-STREAM-INF:"))
        .filter_map(|attributes| {
            parse_attributes(attributes)
                .into_iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("SUBTITLES"))
                .map(|(_, value)| sanitize_attribute_value(value))
        })
        .find(|group| !group.is_empty())
        .unwrap_or_else(|| "subs".to_string());
    let mut seen_names = std::collections::HashSet::new();
    let mut media_lines = String::new();
    for (ordinal, advertised) in renditions
        .iter()
        .enumerate()
    {
        let rendition = &advertised.rendition;
        let mut name = sanitize_attribute_value(
            rendition
                .name
                .as_deref()
                .or(rendition
                    .language
                    .as_deref())
                .unwrap_or(""),
        );
        if name.is_empty() {
            name = format!("Subtitle {}", ordinal + 1);
        }
        if !seen_names.insert(name.clone()) {
            let mut suffix = 2;
            while !seen_names.insert(format!("{name} ({suffix})")) {
                suffix += 1;
            }
            name = format!("{name} ({suffix})");
        }
        let language = rendition
            .language
            .as_deref()
            .map(sanitize_attribute_value)
            .filter(|language| !language.is_empty())
            .map(|language| format!(",LANGUAGE=\"{language}\""))
            .unwrap_or_default();
        let is_default = selected_index == Some(advertised.index);
        media_lines.push_str(&format!(
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"{group}\",NAME=\"{name}\",DEFAULT={},AUTOSELECT={},FORCED={}{language},URI=\"{}\"\n",
            yes_no(is_default),
            yes_no(is_default),
            yes_no(rendition.is_forced),
            sanitize_attribute_value(&rendition_uri(advertised.index)),
        ));
    }
    let join_group = format!(",SUBTITLES=\"{group}\"");
    let mut out = String::with_capacity(master.len() + media_lines.len());
    for line in master.lines() {
        if line.starts_with("#EXT-X-STREAM-INF:") && !line.contains("SUBTITLES=") {
            out.push_str(line);
            out.push_str(&join_group);
            out.push('\n');
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    // The renditions belong before the first variant, as in Jellyfin's
    // and captiond's masters.
    if let Some(position) = out.find("#EXT-X-STREAM-INF:") {
        out.insert_str(position, &media_lines);
    }
    out
}

fn yes_no(value: bool) -> &'static str {
    if value { "YES" } else { "NO" }
}

/// An HLS quoted-string value with its quote-breaking characters removed.
fn sanitize_attribute_value(value: &str) -> String {
    value
        .chars()
        .map(|c| if c == '"' || c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// A subtitle media playlist with every segment URI replaced by
/// `segment_uri(sequence)`, the rest of its tags kept as they are.
pub(crate) fn rewrite_subtitle_playlist(
    playlist: &str,
    segment_uri: impl Fn(u64) -> String,
) -> String {
    let mut media_sequence = 0u64;
    let mut position = 0u64;
    let mut out = String::with_capacity(playlist.len());
    for line in playlist.lines() {
        let trimmed = clean_line(line);
        if let Some(value) = trimmed.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = value
                .trim()
                .parse()
                .unwrap_or(0);
            out.push_str(line);
            out.push('\n');
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            out.push_str(&segment_uri(media_sequence + position));
            out.push('\n');
            position += 1;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Seconds of a live subtitle playlist kept when it is served: enough to
/// cover a player at the live edge and a short rewind, while dropping the
/// backlog that would otherwise have to be walked before captions appear.
pub(crate) const LIVE_SUBTITLE_WINDOW_SECS: f64 = 120.0;

/// [`rewrite_subtitle_playlist`], keeping only the last `keep_last_secs` of a
/// live playlist and moving `#EXT-X-MEDIA-SEQUENCE` to the first kept
/// segment. Segment sequence numbers (and so the VTT `X-TIMESTAMP-MAP`) are
/// unchanged: only old entries are dropped.
pub(crate) fn rewrite_subtitle_playlist_window(
    playlist: &str,
    keep_last_secs: f64,
    segment_uri: impl Fn(u64) -> String,
) -> String {
    let segments = subtitle_segments(playlist);
    if segments.is_empty() || keep_last_secs <= 0.0 {
        return rewrite_subtitle_playlist(playlist, segment_uri);
    }
    // Segment durations, in playlist order, from the EXTINF lines.
    let mut durations = Vec::with_capacity(segments.len());
    let mut pending: Option<f64> = None;
    for line in playlist.lines() {
        let line = clean_line(line);
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            pending = value
                .split(',')
                .next()
                .and_then(|duration| {
                    duration
                        .trim()
                        .parse()
                        .ok()
                });
        } else if !line.is_empty() && !line.starts_with('#') {
            durations.push(
                pending
                    .take()
                    .unwrap_or(0.0),
            );
        }
    }
    let mut remaining: f64 = durations
        .iter()
        .sum();
    let mut dropped = 0usize;
    while dropped < segments.len() && remaining > keep_last_secs {
        remaining -= durations
            .get(dropped)
            .copied()
            .unwrap_or(0.0);
        dropped += 1;
    }
    let first_kept = segments
        .get(dropped)
        .map(|segment| segment.sequence)
        .unwrap_or(0);
    let mut out = String::with_capacity(playlist.len());
    let mut position = 0usize;
    let mut skipping = false;
    let mut media_sequence_written = false;
    for line in playlist.lines() {
        let trimmed = clean_line(line);
        if trimmed.starts_with("#EXT-X-MEDIA-SEQUENCE:") {
            out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{first_kept}\n"));
            media_sequence_written = true;
        } else if trimmed.starts_with("#EXTINF:") {
            if position < dropped {
                skipping = true;
            } else {
                out.push_str(line);
                out.push('\n');
            }
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            if skipping || position < dropped {
                skipping = false;
            } else {
                let sequence = segments
                    .get(position)
                    .map(|segment| segment.sequence)
                    .unwrap_or(position as u64);
                out.push_str(&segment_uri(sequence));
                out.push('\n');
            }
            position += 1;
        } else if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !media_sequence_written {
        // A media sequence is mandatory once the window drops segments; an
        // upstream playlist that omitted it starts at 0.
        let at = out
            .find("#EXTINF:")
            .unwrap_or(out.len());
        out.insert_str(at, &format!("#EXT-X-MEDIA-SEQUENCE:{first_kept}\n"));
    }
    out
}

/// One segment of the video playlist as served, for aligning a subtitle
/// rendition to it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VideoTimelineEntry {
    pub sequence: u64,
    pub duration: f64,
    /// First PTS of the segment, 90 kHz, on the same clock as the subtitle
    /// `X-TIMESTAMP-MAP`.
    pub pts: i64,
}

/// Align a subtitle media playlist to the video timeline.
///
/// `first_subtitle_map` is the MPEGTS anchor of the playlist's first segment;
/// later segments advance by their EXTINF duration (a subtitle playlist is
/// contiguous in the caption timeline). Each subtitle segment is placed on
/// the video segment whose PTS range contains its anchor — several can
/// land on one video segment when subtitle segments are shorter than
/// video ones, and the segment route merges those — then the served
/// playlist is renumbered into the video's sequence space with the video's
/// durations, so hls.js matches subtitle fragments to the video fragments it
/// plays. Video segments without a caption segment stay in the playlist as
/// empty entries, keeping positions contiguous. `segment_uri` gets the video
/// sequence and, when there are any, the upstream subtitle sequences
/// falling in it, in playlist order.
///
/// `None` when there is nothing to align (no map, no segments): the caller
/// then serves the rendition as before.
pub(crate) fn align_subtitle_playlist(
    subtitle_playlist: &str,
    first_subtitle_map: Option<u64>,
    video: &[VideoTimelineEntry],
    segment_uri: impl Fn(u64, Option<&[u64]>) -> String,
) -> Option<String> {
    let segments = subtitle_segments(subtitle_playlist);
    let first_map = first_subtitle_map?;
    if segments.is_empty() || video.is_empty() {
        return None;
    }
    // A discontinuity (or a wall-clock tag) breaks the caption timeline:
    // chaining EXTINF across it would anchor every later segment on the
    // wrong time, and this rewrite has nowhere to put the tags it drops.
    // Falling back to the unaligned rewrite keeps both honest.
    if segments
        .iter()
        .any(|segment| segment.discontinuity > 0)
        || subtitle_playlist.contains("#EXT-X-PROGRAM-DATE-TIME")
    {
        return None;
    }
    let mut maps = Vec::with_capacity(segments.len());
    let mut map = i64::try_from(first_map).ok()?;
    for segment in &segments {
        maps.push(map);
        map = map.saturating_add((segment.duration * 90_000.0) as i64);
    }
    // Each subtitle segment goes to exactly one video segment: the first
    // whose end is past its anchor. A one-per-video cursor assignment
    // drops every second subtitle segment (and shifts the following
    // ones a whole segment early) whenever subtitle segments are
    // shorter than video segments.
    let ends: Vec<i64> = video
        .iter()
        .enumerate()
        .map(|(position, entry)| {
            video
                .get(position + 1)
                .map_or_else(
                    || {
                        entry
                            .pts
                            .saturating_add((entry.duration * 90_000.0) as i64)
                    },
                    |next| next.pts,
                )
        })
        .collect();
    let mut assigned: Vec<Vec<u64>> = vec![Vec::new(); video.len()];
    let first_video_start = video
        .first()
        .map(|entry| entry.pts)
        .unwrap_or(i64::MIN);
    for (segment, map) in segments
        .iter()
        .zip(maps)
    {
        // Anchored before the first served video segment: there is no slot
        // it belongs to, and putting it on video[0] would present it late.
        if map < first_video_start {
            continue;
        }
        let position = ends.partition_point(|&end| map >= end);
        if let Some(slot) = assigned.get_mut(position) {
            slot.push(segment.sequence);
        }
    }
    let first = assigned
        .iter()
        .position(|entry| !entry.is_empty())?;
    let last = assigned
        .iter()
        .rposition(|entry| !entry.is_empty())?;
    let target_duration = video[first..=last]
        .iter()
        .map(|entry| {
            entry
                .duration
                .ceil() as u64
        })
        .max()
        .unwrap_or(6);
    let mut out = String::new();
    out.push_str("#EXTM3U\n#EXT-X-VERSION:3\n");
    out.push_str(&format!("#EXT-X-TARGETDURATION:{target_duration}\n"));
    out.push_str(&format!(
        "#EXT-X-MEDIA-SEQUENCE:{}\n",
        video[first].sequence
    ));
    for (position, assigned) in assigned
        .iter()
        .enumerate()
        .take(last + 1)
        .skip(first)
    {
        let entry = &video[position];
        out.push_str(&format!("#EXTINF:{:.3},\n", entry.duration));
        out.push_str(&segment_uri(
            entry.sequence,
            if assigned.is_empty() {
                None
            } else {
                Some(assigned.as_slice())
            },
        ));
        out.push('\n');
    }
    Some(out)
}

/// Whether a subtitle media playlist can be forwarded segment by segment.
///
/// Refused rather than proxied wrongly:
/// - fMP4 (`EXT-X-MAP`), which needs an init segment the client never gets;
/// - encryption (`EXT-X-KEY` with a method other than `NONE`), or a key URI
///   (which would leak the upstream token even with `METHOD=NONE`);
/// - byte ranges, LL-HLS parts and preload hints, rendition reports: the
///   first makes one URI stand for many segments, the others name upstream
///   URIs we do not rewrite.
///
/// A silently broken subtitle is worse than none.
pub(crate) fn subtitle_playlist_is_proxyable(playlist: &str) -> bool {
    playlist
        .lines()
        .all(|line| {
            let line = clean_line(line);
            if line.starts_with("#EXT-X-MAP:")
                || line.starts_with("#EXT-X-STREAM-INF:")
                || line.starts_with("#EXT-X-BYTERANGE:")
                || line.starts_with("#EXT-X-PART:")
                || line.starts_with("#EXT-X-PRELOAD-HINT:")
                || line.starts_with("#EXT-X-RENDITION-REPORT:")
            {
                return false;
            }
            match line.strip_prefix("#EXT-X-KEY:") {
                Some(attributes) => {
                    let attributes = parse_attributes(attributes);
                    let method = attributes
                        .iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case("METHOD"))
                        .map(|(_, method)| *method);
                    let has_uri = attributes
                        .iter()
                        .any(|(key, _)| key.eq_ignore_ascii_case("URI"));
                    !has_uri
                        && method
                            .is_none_or(|method| method.eq_ignore_ascii_case("NONE"))
                }
                None => true,
            }
        })
}

/// A WebVTT segment with its `X-TIMESTAMP-MAP` corrected for the HLS
/// container Remux serves.
///
/// The map anchors the segment's local `00:00:00.000` in the video's PTS
/// timeline, which is what a player uses to align cues with the video.
///
/// - MPEG-TS output copies source timestamps (`-copyts`,
///   `-avoid_negative_ts disabled`), so the upstream map already describes
///   the timeline the player receives: it is kept as is (and a missing one is
///   left missing rather than given a made-up anchor).
/// - fMP4 output is rebased to zero (`-start_at_zero`), so the upstream
///   anchor no longer matches what the player sees: the map is rewritten to
///   `MPEGTS:0` (Jellyfin's fMP4 constant, see its SubtitleController and PR
///   #17299), keeping `LOCAL`, and injected when the segment has none.
pub(crate) fn rewrite_timestamp_map(
    vtt: &str,
    container: super::session::SegmentContainer,
) -> String {
    let is_fmp4 = container == super::session::SegmentContainer::Fmp4;
    let has_map = vtt
        .lines()
        .any(|line| clean_line(line).starts_with("X-TIMESTAMP-MAP="));
    // A map only makes sense for cue times that are local to the segment.
    // Absolute cue times (a track sliced with the whole timeline) would be
    // moved to the wrong place by a rewritten MPEGTS, so they are left alone.
    let cues_are_local = first_cue_start_secs(vtt).is_none_or(|secs| secs < 5.0);
    let mut out = String::with_capacity(vtt.len() + 64);
    for (position, line) in vtt
        .lines()
        .enumerate()
    {
        let trimmed = clean_line(line);
        if let Some(map) = trimmed.strip_prefix("X-TIMESTAMP-MAP=") {
            let (_, local) = parse_timestamp_map(map);
            if is_fmp4 && cues_are_local {
                let local = local.unwrap_or_else(|| "00:00:00.000".to_string());
                out.push_str(&format!("X-TIMESTAMP-MAP=MPEGTS:0,LOCAL:{local}\n"));
            } else {
                out.push_str(line);
                out.push('\n');
            }
        } else {
            out.push_str(line);
            out.push('\n');
            if position == 0
                && trimmed.eq_ignore_ascii_case("WEBVTT")
                && is_fmp4
                && !has_map
                && cues_are_local
            {
                out.push_str("X-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n");
            }
        }
    }
    out
}

/// A WebVTT segment whose `X-TIMESTAMP-MAP` is anchored at `mpegts`, keeping
/// the upstream `LOCAL`.
///
/// hls.js computes a cue's video time as
/// `(cue.start - LOCAL) + (MPEGTS - initPTS)/90000`, so the map must name the
/// video PTS at the segment's local zero. When the upstream rendition and the
/// video playlist disagree on that PTS, anchoring it to the matching video
/// segment is what puts cues back on the video timeline. A missing map is
/// added after `WEBVTT`.
pub(crate) fn anchor_timestamp_map(vtt: &str, mpegts: u64) -> String {
    let has_map = vtt
        .lines()
        .any(|line| clean_line(line).starts_with("X-TIMESTAMP-MAP="));
    let mut out = String::with_capacity(vtt.len() + 64);
    for (position, line) in vtt
        .lines()
        .enumerate()
    {
        let trimmed = clean_line(line);
        if let Some(map) = trimmed.strip_prefix("X-TIMESTAMP-MAP=") {
            let (_, local) = parse_timestamp_map(map);
            let local = local.unwrap_or_else(|| "00:00:00.000".to_string());
            out.push_str(&format!("X-TIMESTAMP-MAP=MPEGTS:{mpegts},LOCAL:{local}\n"));
        } else {
            out.push_str(line);
            out.push('\n');
            if position == 0 && trimmed.eq_ignore_ascii_case("WEBVTT") && !has_map {
                out.push_str(&format!(
                    "X-TIMESTAMP-MAP=MPEGTS:{mpegts},LOCAL:00:00:00.000\n"
                ));
            }
        }
    }
    out
}

/// The MPEG-TS mux delay ffmpeg adds to the video PTS of TS segments:
/// measured ~1.48 s, i.e. 133200 ticks at 90 kHz. fMP4 segments are
/// rebased to zero (`-start_at_zero`) and carry no delay.
pub(crate) const MPEGTS_MUX_DELAY_TICKS: i64 = 133_200;

/// Merges several upstream WebVTT segment bodies into the one segment a
/// video slot serves, anchored at `anchor_mpegts` (the slot's first video
/// PTS).
///
/// An aligned playlist slot can contain more than one upstream segment
/// when they are shorter than the video segments; serving only one per
/// slot would drop the others' cues entirely. Each cue's presentation
/// time is preserved by converting from its own body's map frame
/// (`(cue - LOCAL) + (MPEGTS - anchor)`) into the merged frame. Cue
/// settings and text lines pass through verbatim.
///
/// The served `LOCAL` is the caption time corresponding to the video
/// anchor, not the first body's `LOCAL` verbatim: the two only describe the
/// same instant when that body starts exactly on the slot boundary, and
/// caption bodies (4 s) rarely do against video segments (4-8 s). A header
/// whose `LOCAL` and `MPEGTS` disagree by that much makes a player place the
/// cues of the slot off by it. It is clamped to zero when the body starts
/// after the anchor (a VTT timestamp cannot be negative), with the cues kept
/// in the emitted frame so their placement is unchanged.
pub(crate) fn merge_anchored_segments(bodies: &[String], anchor_mpegts: u64) -> String {
    // LOCAL of the emitted header, in seconds. Set from the first body's map.
    let mut header_local_sec = 0.0;
    // Header blocks (STYLE, REGION) must precede the cues; NOTE blocks are
    // free-standing comments. Neither is a cue identifier, so keep them out
    // of `pending` (which becomes the next cue's id lines).
    let mut header_blocks = String::new();
    let mut note_blocks = String::new();
    let mut cues: Vec<(f64, f64, Vec<String>, String, Vec<String>)> = Vec::new();
    for (index, body) in bodies
        .iter()
        .enumerate()
    {
        let (mpegts_i, local_i_str) = body
            .lines()
            .find_map(|line| {
                clean_line(line)
                    .strip_prefix("X-TIMESTAMP-MAP=")
                    .map(parse_timestamp_map)
            })
            .unwrap_or_default();
        let local_i = local_i_str
            .as_deref()
            .and_then(parse_vtt_time)
            .unwrap_or(0.0);
        if index == 0 {
            // The body's map says `local_i` is at `mpegts_i`, so at the slot
            // anchor the caption time is `local_i - (mpegts_i - anchor)`.
            // No map (or no LOCAL) keeps the previous frame.
            header_local_sec = match (mpegts_i, &local_i_str) {
                (Some(mpegts), Some(_)) => (local_i
                    - (mpegts as f64 - anchor_mpegts as f64) / 90_000.0)
                    .max(0.0),
                _ => local_i,
            };
        }
        let shift = (mpegts_i.unwrap_or(anchor_mpegts) as f64 - anchor_mpegts as f64)
            / 90_000.0;
        let mut pending: Vec<String> = Vec::new();
        let mut lines = body
            .lines()
            .peekable();
        while let Some(line) = lines.next() {
            let trimmed = clean_line(line);
            if trimmed.is_empty() {
                pending.clear();
                continue;
            }
            if trimmed.starts_with("WEBVTT") || trimmed.starts_with("X-TIMESTAMP-MAP=")
            {
                continue;
            }
            // STYLE/REGION/NOTE open a block that runs to the next blank
            // line. Keep it as a block of its own instead of letting its
            // lines attach to the next cue as identifiers.
            if ["STYLE", "REGION", "NOTE"]
                .iter()
                .any(|kind| trimmed.starts_with(kind))
            {
                let is_note = trimmed.starts_with("NOTE");
                let mut block = String::new();
                block.push_str(line);
                block.push('\n');
                while let Some(next) = lines.peek() {
                    if clean_line(next).is_empty() {
                        lines.next();
                        break;
                    }
                    block.push_str(
                        lines
                            .next()
                            .unwrap(),
                    );
                    block.push('\n');
                }
                block.push('\n');
                if is_note {
                    note_blocks.push_str(&block);
                } else {
                    header_blocks.push_str(&block);
                }
                pending.clear();
                continue;
            }
            let Some((start_s, rest)) = trimmed.split_once("-->") else {
                pending.push(line.to_string());
                continue;
            };
            let mut rest_parts = rest
                .trim()
                .splitn(2, char::is_whitespace);
            let end_token = rest_parts
                .next()
                .unwrap_or_default();
            let settings = rest_parts
                .next()
                .unwrap_or_default()
                .trim();
            let (Some(start), Some(end)) =
                (parse_vtt_time(start_s.trim()), parse_vtt_time(end_token))
            else {
                pending.clear();
                continue;
            };
            let mut text = Vec::new();
            while let Some(next) = lines.peek() {
                if clean_line(next).is_empty() {
                    break;
                }
                text.push(
                    lines
                        .next()
                        .unwrap()
                        .to_string(),
                );
            }
            let out_start = header_local_sec + (start - local_i) + shift;
            let out_end = header_local_sec + (end - local_i) + shift;
            cues.push((
                out_start,
                out_end,
                std::mem::take(&mut pending),
                settings.to_string(),
                text,
            ));
        }
    }
    cues.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
    });
    let mut out = format!(
        "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{anchor_mpegts},LOCAL:{}\n\n",
        format_vtt_timestamp(header_local_sec)
    );
    out.push_str(&header_blocks);
    out.push_str(&note_blocks);
    for (start, end, id_lines, settings, text) in cues {
        for id in id_lines {
            out.push_str(&id);
            out.push('\n');
        }
        out.push_str(&format_vtt_timestamp(start));
        out.push_str(" --> ");
        out.push_str(&format_vtt_timestamp(end));
        if !settings.is_empty() {
            out.push(' ');
            out.push_str(&settings);
        }
        out.push('\n');
        for line in text {
            out.push_str(&line);
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

fn format_vtt_timestamp(secs: f64) -> String {
    let total_ms = (secs.max(0.0) * 1000.0).round() as i64;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        total_ms / 3_600_000,
        (total_ms / 60_000) % 60,
        (total_ms / 1000) % 60,
        total_ms % 1000
    )
}

/// The `MPEGTS` and `LOCAL` of an `X-TIMESTAMP-MAP` value, which is a
/// `KEY:value` list (`MPEGTS:900000,LOCAL:00:00:00.000`) rather than the
/// `KEY=value` attribute grammar.
pub(crate) fn parse_timestamp_map(value: &str) -> (Option<u64>, Option<String>) {
    let mut mpegts = None;
    let mut local = None;
    for part in value.split(',') {
        let part = part.trim();
        if let Some(pts) = part.strip_prefix("MPEGTS:") {
            mpegts = pts
                .trim()
                .parse()
                .ok();
        } else if let Some(time) = part.strip_prefix("LOCAL:") {
            local = Some(
                time.trim()
                    .to_string(),
            );
        }
    }
    (mpegts, local)
}

/// The `MPEGTS` anchor of a WebVTT segment's `X-TIMESTAMP-MAP`, if any.
pub(crate) fn timestamp_map_mpegts(vtt: &str) -> Option<u64> {
    vtt.lines()
        .find_map(|line| {
            let map = clean_line(line).strip_prefix("X-TIMESTAMP-MAP=")?;
            parse_timestamp_map(map).0
        })
}

/// The start of the first cue, in seconds, if the segment has one.
fn first_cue_start_secs(vtt: &str) -> Option<f64> {
    vtt.lines()
        .find_map(|line| {
            let (start, _) = clean_line(line).split_once("-->")?;
            parse_vtt_time(start.trim())
        })
}

pub(crate) fn parse_vtt_time(value: &str) -> Option<f64> {
    let parts: Vec<&str> = value
        .split(':')
        .collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [h, m, s] => (
            h.parse::<f64>()
                .ok()?,
            m.parse::<f64>()
                .ok()?,
            s.parse::<f64>()
                .ok()?,
        ),
        [m, s] => (
            0.0,
            m.parse::<f64>()
                .ok()?,
            s.parse::<f64>()
                .ok()?,
        ),
        _ => return None,
    };
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

/// One segment of a subtitle media playlist.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SubtitleSegment {
    /// `#EXT-X-MEDIA-SEQUENCE` plus the segment's position: stable while the
    /// playlist slides, unlike the position alone.
    pub sequence: u64,
    /// The URI as the playlist writes it (not resolved).
    pub uri: String,
    /// `#EXTINF` duration in seconds (0 when the playlist omits it).
    pub duration: f64,
    /// How many `#EXT-X-DISCONTINUITY` tags precede it. The same URI can
    /// appear in two timelines, so a cache entry is scoped by this too.
    pub discontinuity: u64,
}

/// The segments of a subtitle media playlist, with their media sequence.
pub(crate) fn subtitle_segments(playlist: &str) -> Vec<SubtitleSegment> {
    let mut media_sequence = 0u64;
    let mut position = 0u64;
    let mut discontinuity = 0u64;
    let mut duration = 0.0;
    let mut segments = Vec::new();
    for line in playlist.lines() {
        let line = clean_line(line);
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = value
                .trim()
                .parse()
                .unwrap_or(0);
        } else if line.starts_with("#EXT-X-DISCONTINUITY") {
            discontinuity = discontinuity.saturating_add(1);
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            duration = value
                .split(',')
                .next()
                .and_then(|duration| {
                    duration
                        .trim()
                        .parse()
                        .ok()
                })
                .unwrap_or(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            segments.push(SubtitleSegment {
                sequence: media_sequence.saturating_add(position),
                uri: line.to_string(),
                duration,
                discontinuity,
            });
            position = position.saturating_add(1);
        }
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &str = "#EXTM3U\n\
        #EXT-X-VERSION:3\n\
        #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,LANGUAGE=\"en\",URI=\"http://captiond:9192/hls/12147/subs.m3u8?token=s3cret\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=5000000,SUBTITLES=\"subs\"\n\
        http://captiond:9192/hls/12147/video.m3u8?token=s3cret\n";

    #[test]
    fn reads_subtitle_renditions_from_a_master() {
        let renditions = subtitle_renditions(MASTER);
        assert_eq!(renditions.len(), 1);
        let rendition = &renditions[0];
        assert_eq!(
            rendition
                .group_id
                .as_deref(),
            Some("subs")
        );
        assert_eq!(
            rendition
                .name
                .as_deref(),
            Some("English")
        );
        assert_eq!(
            rendition
                .language
                .as_deref(),
            Some("en")
        );
        assert!(rendition.is_default);
        assert!(!rendition.is_forced);
        assert_eq!(
            rendition.uri,
            "http://captiond:9192/hls/12147/subs.m3u8?token=s3cret"
        );
    }

    #[test]
    fn reads_every_language_and_keeps_forced_and_default() {
        let master = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,LANGUAGE=\"en\",URI=\"en.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Français, Canada\",DEFAULT=NO,AUTOSELECT=NO,FORCED=YES,LANGUAGE=\"fr\",URI=\"fr.m3u8\"\n";
        let renditions = subtitle_renditions(master);
        assert_eq!(renditions.len(), 2);
        assert_eq!(
            renditions[1]
                .name
                .as_deref(),
            Some("Français, Canada")
        );
        assert!(!renditions[1].is_default);
        assert!(renditions[1].is_forced);
    }

    #[test]
    fn ignores_other_rendition_types_and_lines_without_a_uri() {
        let master = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"vid\",NAME=\"Main\",URI=\"video.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID=\"cc\",NAME=\"CC1\",INSTREAM-ID=\"CC1\"\n\
            #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"No URI\",LANGUAGE=\"en\"\n";
        assert!(subtitle_renditions(master).is_empty());
    }

    #[test]
    fn skips_a_malformed_media_line() {
        let master = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",URI=\"en.m3u8\"\n\
            #EXT-X-MEDIA:not an attribute list\n\
            #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Deutsch\",LANGUAGE=\"de\",URI=\"de.m3u8\"\n";
        let renditions = subtitle_renditions(master);
        assert_eq!(renditions.len(), 2);
        assert_eq!(renditions[1].uri, "de.m3u8");
    }

    #[test]
    fn a_media_playlist_has_no_renditions() {
        let media = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n\
            #EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:4.000,\nseg0.vtt\n#EXT-X-ENDLIST\n";
        assert!(subtitle_renditions(media).is_empty());
    }

    #[test]
    fn attribute_values_may_hold_commas() {
        let attributes = parse_attributes(
            r#"TYPE=SUBTITLES,NAME="English, SDH",DEFAULT=YES,URI="a,b.m3u8""#,
        );
        assert_eq!(
            attributes,
            vec![
                ("TYPE", "SUBTITLES"),
                ("NAME", "English, SDH"),
                ("DEFAULT", "YES"),
                ("URI", "a,b.m3u8"),
            ]
        );
    }

    #[test]
    fn an_unclosed_quote_takes_the_rest_as_the_value() {
        assert_eq!(
            parse_attributes("TYPE=SUBTITLES,NAME=\"English"),
            vec![("TYPE", "SUBTITLES"), ("NAME", "English")]
        );
    }

    #[test]
    fn a_session_id_is_percent_encoded_for_a_uri() {
        assert_eq!(encode_uri_component("abc-123"), "abc-123");
        assert_eq!(encode_uri_component("a&b=c d"), "a%26b%3Dc%20d");
    }

    #[test]
    fn quotes_and_controls_are_removed_from_manifest_values() {
        assert_eq!(sanitize_attribute_value(" Eng\"lish\n "), "Eng lish");
    }

    #[test]
    fn a_relative_uri_keeps_the_base_query_token() {
        let base =
            url::Url::parse("http://captiond:9192/hls/12147/subs.m3u8?token=s3cret")
                .unwrap();
        let resolved = resolve_uri(&base, "seg1.vtt").unwrap();
        assert_eq!(
            resolved.as_str(),
            "http://captiond:9192/hls/12147/seg1.vtt?token=s3cret"
        );
        // A URI with its own query keeps it, and gains the base pairs it
        // does not name (the token must not be lost).
        let resolved = resolve_uri(&base, "seg2.vtt?cc=cc2").unwrap();
        assert_eq!(
            resolved.as_str(),
            "http://captiond:9192/hls/12147/seg2.vtt?cc=cc2&token=s3cret"
        );
        // A pair the reference already names is not duplicated.
        let resolved = resolve_uri(&base, "seg3.vtt?token=mine").unwrap();
        assert_eq!(
            resolved.as_str(),
            "http://captiond:9192/hls/12147/seg3.vtt?token=mine"
        );
        // An absolute URI is untouched, token included.
        let resolved =
            resolve_uri(&base, "https://cdn.example/x.vtt?token=other").unwrap();
        assert_eq!(resolved.as_str(), "https://cdn.example/x.vtt?token=other");
    }

    #[test]
    fn a_cross_origin_uri_never_inherits_the_base_query_token() {
        let base =
            url::Url::parse("http://captiond:9192/hls/12147/subs.m3u8?token=s3cret")
                .unwrap();
        // Absolute, no query of its own: the token must not follow it.
        let resolved = resolve_uri(&base, "https://cdn.example/x.vtt").unwrap();
        assert_eq!(resolved.as_str(), "https://cdn.example/x.vtt");
        // Protocol-relative: same.
        let resolved = resolve_uri(&base, "//cdn.example/x.vtt").unwrap();
        assert_eq!(resolved.as_str(), "http://cdn.example/x.vtt");
        // A protocol-relative reference to the same origin may inherit it.
        let resolved = resolve_uri(&base, "//captiond:9192/other.vtt").unwrap();
        assert_eq!(
            resolved.as_str(),
            "http://captiond:9192/other.vtt?token=s3cret"
        );
        // An absolute same-origin URI without a query may inherit it too.
        let resolved = resolve_uri(&base, "http://captiond:9192/other.vtt").unwrap();
        assert_eq!(
            resolved.as_str(),
            "http://captiond:9192/other.vtt?token=s3cret"
        );
        // The url crate treats backslashes (and leading whitespace) as
        // authority separators for http, so these resolve to another host
        // even though they look relative: no token.
        for obfuscated in [
            r"\\cdn.example\x.vtt",
            " //cdn.example/x.vtt",
            "/\\cdn.example/x.vtt",
        ] {
            let resolved = resolve_uri(&base, obfuscated).unwrap();
            assert_eq!(resolved.host_str(), Some("cdn.example"), "{obfuscated}");
            assert_eq!(resolved.query(), None, "{obfuscated}: {resolved}");
        }
    }

    #[test]
    fn maps_a_rendition_to_a_jellyfin_subtitle_stream() {
        let rendition = &subtitle_renditions(MASTER)[0];
        let stream = rendition_media_stream(3, rendition);
        assert_eq!(stream.type_, api::MediaStreamType::Subtitle);
        assert_eq!(stream.index, 3);
        assert_eq!(
            stream
                .codec
                .as_deref(),
            Some("vtt")
        );
        assert_eq!(
            stream
                .language
                .as_deref(),
            Some("en")
        );
        assert_eq!(
            stream
                .title
                .as_deref(),
            Some("English")
        );
        assert!(stream.is_default);
        assert!(!stream.is_forced);
        assert!(stream.is_external);
        assert!(stream.is_text_subtitle_stream);
        assert_eq!(
            stream.delivery_method,
            Some(api::SubtitleDeliveryMethod::Hls)
        );
        assert_eq!(
            stream
                .display_title
                .as_deref(),
            Some("English - VTT - External")
        );
    }

    #[test]
    fn a_forced_rendition_without_a_language_still_maps() {
        let rendition = SubtitleRendition {
            group_id: None,
            name: None,
            language: None,
            is_default: false,
            is_forced: true,
            uri: "x.m3u8".to_string(),
        };
        let stream = rendition_media_stream(7, &rendition);
        assert!(stream.is_forced);
        assert_eq!(stream.language, None);
        assert_eq!(stream.title, None);
        assert!(
            stream
                .display_title
                .is_some()
        );
    }

    #[test]
    fn advertises_renditions_before_the_variant_and_joins_the_group() {
        let master = "#EXTM3U\n\
            #EXT-X-VERSION:6\n\
            #EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"avc1.640028,mp4a.40.2\"\n\
            main.m3u8?PlaySessionId=s1\n";
        let rendition = subtitle_renditions(MASTER)
            .pop()
            .unwrap();
        let out = add_subtitle_renditions(
            master,
            &[AdvertisedRendition {
                index: 3,
                rendition,
            }],
            Some(3),
            |index| format!("subs/{index}/subtitles.m3u8?PlaySessionId=s1"),
        );
        assert!(
            out.contains(
                "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,LANGUAGE=\"en\",URI=\"subs/3/subtitles.m3u8?PlaySessionId=s1\""
            ),
            "{out}"
        );
        assert!(
            out.contains(
                "#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"avc1.640028,mp4a.40.2\",SUBTITLES=\"subs\""
            ),
            "{out}"
        );
        assert!(out.contains("main.m3u8?PlaySessionId=s1"), "{out}");
        // Before the variant, as in Jellyfin's and captiond's masters.
        assert!(
            out.find("#EXT-X-MEDIA:")
                .unwrap()
                < out
                    .find("#EXT-X-STREAM-INF:")
                    .unwrap()
        );
    }

    #[test]
    fn a_master_without_a_variant_gets_no_renditions() {
        let master = "#EXTM3U\n#EXT-X-VERSION:6\n";
        let rendition = subtitle_renditions(MASTER)
            .pop()
            .unwrap();
        let out = add_subtitle_renditions(
            master,
            &[AdvertisedRendition {
                index: 0,
                rendition,
            }],
            None,
            |_| "subs/0/subtitles.m3u8".to_string(),
        );
        assert_eq!(out, master);
    }

    #[test]
    fn duplicates_names_are_made_unique() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n";
        let rendition = SubtitleRendition {
            group_id: None,
            name: Some("English".to_string()),
            language: Some("en".to_string()),
            is_default: false,
            is_forced: false,
            uri: "a.m3u8".to_string(),
        };
        let out = add_subtitle_renditions(
            master,
            &[
                AdvertisedRendition {
                    index: 1,
                    rendition: rendition.clone(),
                },
                AdvertisedRendition {
                    index: 2,
                    rendition,
                },
            ],
            None,
            |index| format!("subs/{index}.m3u8"),
        );
        assert!(out.contains("NAME=\"English\""), "{out}");
        assert!(out.contains("NAME=\"English (2)\""), "{out}");
    }

    #[test]
    fn only_the_selected_rendition_is_default_and_autoselectable() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n";
        // The upstream marks both default and autoselectable; the session
        // plays only the second.
        let rendition = |name: &str| SubtitleRendition {
            group_id: None,
            name: Some(name.to_string()),
            language: Some("en".to_string()),
            is_default: true,
            is_forced: false,
            uri: "a.m3u8".to_string(),
        };
        let out = add_subtitle_renditions(
            master,
            &[
                AdvertisedRendition {
                    index: 1,
                    rendition: rendition("One"),
                },
                AdvertisedRendition {
                    index: 2,
                    rendition: rendition("Two"),
                },
            ],
            Some(2),
            |index| format!("subs/{index}.m3u8"),
        );
        assert_eq!(
            out.matches("DEFAULT=YES")
                .count(),
            1,
            "{out}"
        );
        assert!(
            out.contains("NAME=\"One\",DEFAULT=NO,AUTOSELECT=NO"),
            "{out}"
        );
        assert!(
            out.contains("NAME=\"Two\",DEFAULT=YES,AUTOSELECT=YES"),
            "{out}"
        );
    }

    /// With subtitles off, the upstream's DEFAULT/AUTOSELECT must not turn one
    /// back on.
    #[test]
    fn nothing_is_default_when_no_subtitle_is_selected() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n";
        let rendition = subtitle_renditions(MASTER)
            .pop()
            .unwrap();
        let out = add_subtitle_renditions(
            master,
            &[AdvertisedRendition {
                index: 3,
                rendition,
            }],
            None,
            |index| format!("subs/{index}.m3u8"),
        );
        assert!(out.contains("DEFAULT=NO,AUTOSELECT=NO"), "{out}");
    }

    /// A variant that already names a subtitle group is joined, not given a
    /// second group it does not reference.
    #[test]
    fn an_existing_subtitle_group_is_reused() {
        let master =
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,SUBTITLES=\"provider\"\nv.m3u8\n";
        let rendition = subtitle_renditions(MASTER)
            .pop()
            .unwrap();
        let out = add_subtitle_renditions(
            master,
            &[AdvertisedRendition {
                index: 3,
                rendition,
            }],
            None,
            |index| format!("subs/{index}.m3u8"),
        );
        assert!(out.contains("GROUP-ID=\"provider\""), "{out}");
        assert_eq!(
            out.matches("SUBTITLES=")
                .count(),
            1,
            "the variant keeps its one join: {out}"
        );
    }

    #[test]
    fn rewrites_segment_uris_and_keeps_every_other_tag() {
        let playlist = "#EXTM3U\n\
            #EXT-X-VERSION:3\n\
            #EXT-X-TARGETDURATION:4\n\
            #EXT-X-MEDIA-SEQUENCE:12\n\
            #EXTINF:4.000,\n\
            seg12.vtt?token=x\n\
            #EXTINF:4.000,\n\
            seg13.vtt\n\
            #EXT-X-ENDLIST\n";
        let out = rewrite_subtitle_playlist(playlist, |sequence| {
            format!("segment/{sequence}.vtt?PlaySessionId=s1")
        });
        assert_eq!(
            out,
            "#EXTM3U\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-TARGETDURATION:4\n\
             #EXT-X-MEDIA-SEQUENCE:12\n\
             #EXTINF:4.000,\n\
             segment/12.vtt?PlaySessionId=s1\n\
             #EXTINF:4.000,\n\
             segment/13.vtt?PlaySessionId=s1\n\
             #EXT-X-ENDLIST\n"
        );
    }

    #[test]
    fn a_live_window_drops_old_segments_and_advances_the_sequence() {
        let playlist = "#EXTM3U\n\
            #EXT-X-VERSION:3\n\
            #EXT-X-TARGETDURATION:4\n\
            #EXT-X-MEDIA-SEQUENCE:0\n\
            #EXTINF:4.000,\n\
            seg0.vtt\n\
            #EXTINF:4.000,\n\
            seg1.vtt\n\
            #EXTINF:4.000,\n\
            seg2.vtt\n\
            #EXTINF:4.000,\n\
            seg3.vtt\n\
            #EXTINF:4.000,\n\
            seg4.vtt\n\
            #EXTINF:4.000,\n\
            seg5.vtt\n";
        let out = rewrite_subtitle_playlist_window(playlist, 10.0, |sequence| {
            format!("segment/{sequence}.vtt")
        });
        assert!(out.contains("#EXT-X-MEDIA-SEQUENCE:4"), "{out}");
        assert!(!out.contains("seg0.vtt"), "{out}");
        assert!(!out.contains("seg3.vtt"), "{out}");
        assert!(out.contains("segment/4.vtt"), "{out}");
        assert!(out.contains("segment/5.vtt"), "{out}");
        // The tags before the kept window survive.
        assert!(out.contains("#EXT-X-TARGETDURATION:4"), "{out}");
    }

    #[test]
    fn a_window_emits_a_media_sequence_the_upstream_omitted() {
        let playlist = "#EXTM3U\n\
            #EXT-X-VERSION:3\n\
            #EXT-X-TARGETDURATION:4\n\
            #EXTINF:4.000,\n\
            seg0.vtt\n\
            #EXTINF:4.000,\n\
            seg1.vtt\n\
            #EXTINF:4.000,\n\
            seg2.vtt\n";
        let out = rewrite_subtitle_playlist_window(playlist, 4.0, |sequence| {
            format!("segment/{sequence}.vtt")
        });
        assert!(out.contains("#EXT-X-MEDIA-SEQUENCE:2"), "{out}");
        assert!(out.contains("segment/2.vtt"), "{out}");
        // It precedes the first segment entry.
        assert!(
            out.find("#EXT-X-MEDIA-SEQUENCE:")
                .unwrap()
                < out
                    .find("#EXTINF:")
                    .unwrap(),
            "{out}"
        );
    }

    #[test]
    fn a_rendition_is_renumbered_into_the_video_timeline() {
        let video = vec![
            VideoTimelineEntry {
                sequence: 10,
                duration: 6.0,
                pts: 9_000_000,
            },
            VideoTimelineEntry {
                sequence: 11,
                duration: 6.0,
                pts: 9_540_000,
            },
            VideoTimelineEntry {
                sequence: 12,
                duration: 6.0,
                pts: 10_080_000,
            },
        ];
        // Two caption segments, 4 s each: their anchors land in video 10 and
        // 12, leaving 11 without captions but in the playlist.
        let subs = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n\
            #EXTINF:7.000,\na.vtt\n#EXTINF:4.000,\nb.vtt\n";
        let out = align_subtitle_playlist(
            subs,
            Some(9_500_000),
            &video,
            |video, subtitles| {
                format!(
                    "segment/{video}.vtt?sub={}",
                    subtitles.map_or_else(
                        || "none".to_string(),
                        |subs| subs
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                )
            },
        )
        .unwrap();
        assert!(out.contains("#EXT-X-MEDIA-SEQUENCE:10"), "{out}");
        assert!(
            out.contains("#EXTINF:6.000,\nsegment/10.vtt?sub=0"),
            "{out}"
        );
        assert!(
            out.contains("#EXTINF:6.000,\nsegment/11.vtt?sub=none"),
            "{out}"
        );
        assert!(
            out.contains("#EXTINF:6.000,\nsegment/12.vtt?sub=1"),
            "{out}"
        );
    }

    /// A caption session that started later than the video is a few seconds
    /// ahead; it is placed on the video sequence its map really belongs to,
    /// and that sequence's PTS is what the segment's map is anchored on.
    #[test]
    fn a_subtitle_ahead_of_the_video_is_placed_on_the_video_sequence() {
        let video = vec![
            VideoTimelineEntry {
                sequence: 100,
                duration: 6.0,
                pts: 40_000_000,
            },
            VideoTimelineEntry {
                sequence: 101,
                duration: 6.0,
                pts: 40_540_000,
            },
            VideoTimelineEntry {
                sequence: 102,
                duration: 6.0,
                pts: 41_080_000,
            },
        ];
        let subs = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n\
            #EXTINF:4.000,\na.vtt\n#EXTINF:4.000,\nb.vtt\n";
        // ~10 s ahead of video 100's PTS.
        let out = align_subtitle_playlist(
            subs,
            Some(40_900_000),
            &video,
            |video, subtitles| {
                format!(
                    "{video}:{}",
                    subtitles
                        .unwrap()
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                )
            },
        )
        .unwrap();
        assert!(out.contains("#EXT-X-MEDIA-SEQUENCE:101"), "{out}");
        assert!(out.contains("101:0"), "{out}");
        assert!(
            anchor_timestamp_map("WEBVTT\n", 40_540_000).contains("MPEGTS:40540000")
        );
    }

    /// Subtitle segments shorter than video segments: two anchors fall in
    /// the first video segment. Both must be assigned there (merged by
    /// the segment route) — a one-per-slot assignment would drop the
    /// second entirely and serve the third a segment early.
    #[test]
    fn several_subtitle_segments_can_land_on_one_video_segment() {
        let video = vec![
            VideoTimelineEntry {
                sequence: 0,
                duration: 6.0,
                pts: 0,
            },
            VideoTimelineEntry {
                sequence: 1,
                duration: 6.0,
                pts: 540_000,
            },
        ];
        let subs = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n\
            #EXTINF:4.000,\na.vtt\n#EXTINF:4.000,\nb.vtt\n#EXTINF:4.000,\nc.vtt\n";
        let out = align_subtitle_playlist(subs, Some(0), &video, |video, subtitles| {
            format!(
                "segment/{video}.vtt?sub={}",
                subtitles.map_or_else(
                    || "none".to_string(),
                    |subs| subs
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                )
            )
        })
        .unwrap();
        assert!(out.contains("#EXT-X-MEDIA-SEQUENCE:0"), "{out}");
        assert!(out.contains("segment/0.vtt?sub=0,1"), "{out}");
        assert!(out.contains("segment/1.vtt?sub=2"), "{out}");
    }

    /// Cues from two upstream segments merged into one slot keep their
    /// presentation times: each is converted from its own map frame
    /// onto the slot anchor, in the first segment's LOCAL frame.
    #[test]
    fn merged_segments_convert_cues_to_the_anchor_frame() {
        let first = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n\
            00:00:00.500 --> 00:00:01.500 line:73%\nHI\n";
        let second = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:1260000,LOCAL:00:00:04.000\n\n\
            00:00:04.500 --> 00:00:05.500 line:79%\nBYE\n";
        let out =
            merge_anchored_segments(&[first.to_string(), second.to_string()], 900_000);
        assert!(
            out.contains("X-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000"),
            "{out}"
        );
        assert!(
            out.contains("00:00:00.500 --> 00:00:01.500 line:73%\nHI"),
            "{out}"
        );
        assert!(
            out.contains("00:00:04.500 --> 00:00:05.500 line:79%\nBYE"),
            "{out}"
        );
        assert!(
            out.find("HI")
                .unwrap()
                < out
                    .find("BYE")
                    .unwrap(),
            "{out}"
        );
    }

    /// The `MPEGTS` (seconds) and `LOCAL` (seconds) of a segment's header.
    fn header_map(vtt: &str) -> (f64, f64) {
        let (mpegts, local) = vtt
            .lines()
            .find_map(|line| {
                clean_line(line)
                    .strip_prefix("X-TIMESTAMP-MAP=")
                    .map(parse_timestamp_map)
            })
            .expect("header map");
        (
            mpegts.expect("mpegts") as f64 / 90_000.0,
            parse_vtt_time(
                local
                    .as_deref()
                    .expect("local"),
            )
            .expect("local"),
        )
    }

    /// Cue start times as a client places them: `anchor + (cue - LOCAL)`.
    fn placed_cues(vtt: &str) -> Vec<f64> {
        let (anchor, local) = header_map(vtt);
        vtt.lines()
            .filter_map(|line| {
                let (start, _) = line.split_once(" --> ")?;
                parse_vtt_time(start)
            })
            .map(|cue| anchor + cue - local)
            .collect()
    }

    fn caption_body(
        mpegts: u64,
        local: &str,
        start: &str,
        end: &str,
        text: &str,
    ) -> String {
        format!(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{mpegts},LOCAL:{local}\n\n{start} --> {end}\n{text}\n"
        )
    }

    /// Caption bodies are 4 s while video slots are 4-8 s, so the first body
    /// of a slot rarely starts on the slot boundary. The served header must
    /// name the caption time at the video anchor: with the first body's
    /// LOCAL verbatim, the two describe different instants and a player
    /// places the slot's cues off by the difference, leaving a hole at the
    /// boundary (measured 1.0/3.5/2.2 s).
    #[test]
    fn consecutive_slots_with_different_durations_place_cues_continuously() {
        // Contiguous 4 s bodies on the caption timeline: 0, 4, 8, 12 s.
        let slot0 = merge_anchored_segments(
            &[
                caption_body(0, "00:00:00.000", "00:00:00.500", "00:00:01.500", "A"),
                caption_body(
                    360_000,
                    "00:00:04.000",
                    "00:00:04.500",
                    "00:00:05.500",
                    "B",
                ),
            ],
            0,
        );
        // A 5.005 s slot, then a 7.507 s one: the second slot's first body
        // starts 2.995 s after its anchor.
        let slot1_anchor = (5.005 * 90_000.0) as u64;
        let slot1 = merge_anchored_segments(
            &[
                caption_body(
                    720_000,
                    "00:00:08.000",
                    "00:00:08.500",
                    "00:00:09.500",
                    "C",
                ),
                caption_body(
                    1_080_000,
                    "00:00:12.000",
                    "00:00:12.500",
                    "00:00:13.500",
                    "D",
                ),
            ],
            slot1_anchor,
        );
        let placed0 = placed_cues(&slot0);
        let placed1 = placed_cues(&slot1);
        // Every cue lands on its own absolute caption time.
        for (got, want) in placed0
            .iter()
            .zip([0.5, 4.5])
        {
            assert!((got - want).abs() < 0.001, "{got} != {want}\n{slot0}");
        }
        for (got, want) in placed1
            .iter()
            .zip([8.5, 12.5])
        {
            assert!((got - want).abs() < 0.001, "{got} != {want}\n{slot1}");
        }
        // The two served slots join with the same 4 s caption step: no hole.
        assert!(
            (placed1[0] - placed0[1] - 4.0).abs() < 0.001,
            "{placed0:?} {placed1:?}"
        );
    }

    /// A slot whose first caption body starts after the video anchor has a
    /// negative caption time at that anchor. LOCAL is clamped to zero (a VTT
    /// timestamp cannot be negative) and the cues stay in the emitted frame.
    #[test]
    fn a_body_starting_after_the_anchor_clamps_local_to_zero() {
        let body = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:360000,LOCAL:00:00:00.000\n\n\
            00:00:04.500 --> 00:00:05.500\nX\n";
        // The video slot starts at 0 while the caption body starts at 4 s.
        let out = merge_anchored_segments(&[body.to_string()], 0);
        assert!(out.contains("MPEGTS:0,LOCAL:00:00:00.000"), "{out}");
        // Cue absolute time is unchanged: 4 s map + 4.5 s local = 8.5 s.
        assert_eq!(placed_cues(&out), vec![8.5]);
    }

    /// The container offset is unchanged: TS keeps the upstream map, fMP4 is
    /// rebased to zero keeping LOCAL, and the TS mux delay is the measured
    /// 1.48 s.
    #[test]
    fn the_container_offset_is_unchanged() {
        use crate::playback::session::SegmentContainer::{Fmp4, Ts};
        let body = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:04.000\n\n\
            00:00:04.500 --> 00:00:05.500\nhi\n";
        assert_eq!(rewrite_timestamp_map(body, Ts), body);
        assert!(
            rewrite_timestamp_map(body, Fmp4).contains("MPEGTS:0,LOCAL:00:00:04.000")
        );
        assert_eq!(MPEGTS_MUX_DELAY_TICKS, 133_200);
        assert!((MPEGTS_MUX_DELAY_TICKS as f64 / 90_000.0 - 1.48).abs() < 1e-9);
    }

    #[test]
    fn a_map_is_anchored_on_the_video_pts_and_keeps_local() {
        let vtt = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:1000,LOCAL:00:00:04.000\n\n\
            00:00:04.000 --> 00:00:05.000\nhi\n";
        let out = anchor_timestamp_map(vtt, 9_000_000);
        assert!(
            out.contains("X-TIMESTAMP-MAP=MPEGTS:9000000,LOCAL:00:00:04.000"),
            "{out}"
        );
        let out =
            anchor_timestamp_map("WEBVTT\n\n00:00:00.500 --> 00:00:01.000\nhi\n", 900);
        assert!(
            out.contains("X-TIMESTAMP-MAP=MPEGTS:900,LOCAL:00:00:00.000"),
            "{out}"
        );
    }

    #[test]
    fn a_bom_does_not_turn_a_tag_into_a_segment() {
        let playlist =
            "\u{feff}#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:4.000,\nseg1.vtt\n";
        let segments = subtitle_segments(playlist);
        assert_eq!(
            segments,
            vec![SubtitleSegment {
                sequence: 1,
                uri: "seg1.vtt".to_string(),
                duration: 4.0,
                discontinuity: 0,
            }]
        );
    }

    #[test]
    fn a_timestamp_map_follows_the_served_container() {
        use crate::playback::session::SegmentContainer::{Fmp4, Ts};
        let with_map = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:2652658020,LOCAL:00:00:00.000\n\n\
            00:00:00.934 --> 00:00:02.636\nhello\n";
        // TS keeps source timestamps, so the upstream anchor is the one the
        // player needs.
        assert_eq!(rewrite_timestamp_map(with_map, Ts), with_map);
        // fMP4 is rebased to zero.
        assert_eq!(
            rewrite_timestamp_map(with_map, Fmp4),
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n\
             00:00:00.934 --> 00:00:02.636\nhello\n"
        );
        // No map at all: fMP4 gets an anchor, TS is left alone.
        let without_map = "WEBVTT\n\n00:00:00.934 --> 00:00:02.636\nhello\n";
        assert_eq!(rewrite_timestamp_map(without_map, Ts), without_map);
        assert_eq!(
            rewrite_timestamp_map(without_map, Fmp4),
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n\
             00:00:00.934 --> 00:00:02.636\nhello\n"
        );
        // The upstream LOCAL is kept, not reset to zero.
        let with_local = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:2652658020,LOCAL:00:00:04.000\n\n\
             00:00:04.000 --> 00:00:05.000\nhello\n";
        assert_eq!(
            rewrite_timestamp_map(with_local, Fmp4),
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:04.000\n\n\
             00:00:04.000 --> 00:00:05.000\nhello\n"
        );
        // Absolute cue times are not moved by an injected map.
        let absolute = "WEBVTT\n\n01:23:45.000 --> 01:23:46.000\nhello\n";
        assert_eq!(rewrite_timestamp_map(absolute, Fmp4), absolute);
    }

    #[test]
    fn encrypted_and_fmp4_renditions_are_not_proxyable() {
        assert!(subtitle_playlist_is_proxyable(
            "#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4.0,\na.vtt\n"
        ));
        assert!(subtitle_playlist_is_proxyable(
            "#EXTM3U\n#EXTINF:4.0,\na.vtt\n#EXT-X-ENDLIST\n"
        ));
        assert!(!subtitle_playlist_is_proxyable(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\na.vtt\n"
        ));
        assert!(!subtitle_playlist_is_proxyable(
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\na.vtt\n"
        ));
        // A key URI leaks the upstream token even without encryption.
        assert!(!subtitle_playlist_is_proxyable(
            "#EXTM3U\n#EXT-X-KEY:METHOD=NONE,URI=\"key.bin?token=x\"\n#EXTINF:4.0,\na.vtt\n"
        ));
        assert!(!subtitle_playlist_is_proxyable(
            "#EXTM3U\n#EXT-X-BYTERANGE:1000@0\n#EXTINF:4.0,\na.vtt\n"
        ));
        assert!(!subtitle_playlist_is_proxyable(
            "#EXTM3U\n#EXT-X-PART:DURATION=1.0,URI=\"p.mp4\"\n"
        ));
        // A master playlist's URI lines are variants, not segments.
        assert!(!subtitle_playlist_is_proxyable(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nvariant.m3u8\n"
        ));
    }

    #[test]
    fn a_discontinuity_scopes_the_segment() {
        let playlist = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:3\n\
            #EXTINF:4.0,\na.vtt\n#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\na.vtt\n";
        let segments = subtitle_segments(playlist);
        assert_eq!(segments[0].discontinuity, 0);
        assert_eq!(segments[1].discontinuity, 1);
        assert_eq!(segments[1].sequence, 4);
    }

    #[test]
    fn reads_segments_with_the_media_sequence() {
        let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n\
            #EXT-X-MEDIA-SEQUENCE:12\n#EXTINF:4.000,\nseg12.vtt\n#EXTINF:4.000,\nseg13.vtt?token=x\n";
        let segments = subtitle_segments(playlist);
        assert_eq!(
            segments,
            vec![
                SubtitleSegment {
                    sequence: 12,
                    uri: "seg12.vtt".to_string(),
                    duration: 4.0,
                    discontinuity: 0,
                },
                SubtitleSegment {
                    sequence: 13,
                    uri: "seg13.vtt?token=x".to_string(),
                    duration: 4.0,
                    discontinuity: 0,
                },
            ]
        );
    }
}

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
    pub autoselect: bool,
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
        .filter_map(|line| {
            line.trim()
                .strip_prefix("#EXT-X-MEDIA:")
        })
        .filter_map(parse_media_tag)
        .collect()
}

fn parse_media_tag(tag: &str) -> Option<SubtitleRendition> {
    let attributes = parse_attributes(tag);
    let get = |key: &str| {
        attributes
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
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
        autoselect: get("AUTOSELECT")
            .is_some_and(|value| value.eq_ignore_ascii_case("YES")),
        is_forced: get("FORCED").is_some_and(|value| value.eq_ignore_ascii_case("YES")),
        uri: uri.to_string(),
    })
}

/// An HLS attribute list: `KEY=value,KEY="quoted, value"`. This is the
/// attribute grammar of `#EXTINF`, `#EXT-X-MEDIA` and `#EXT-X-STREAM-INF`.
pub(crate) fn parse_attributes(input: &str) -> Vec<(String, String)> {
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
        let key = rest[..eq]
            .trim()
            .to_string();
        let after = &rest[eq + 1..];
        if let Some(quoted) = after.strip_prefix('"') {
            let Some(end) = quoted.find('"') else {
                // An unclosed quote: take the rest as the value, as the M3U
                // channel parser does, rather than dropping the attribute.
                attributes.push((
                    key,
                    quoted
                        .trim()
                        .to_string(),
                ));
                break;
            };
            attributes.push((key, quoted[..end].to_string()));
            rest = &quoted[end + 1..];
        } else {
            let end = after
                .find(',')
                .unwrap_or(after.len());
            attributes.push((
                key,
                after[..end]
                    .trim()
                    .to_string(),
            ));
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
/// source token (`subs.m3u8?token=…` + `seg1.vtt`). The token is kept in that
/// case; a reference that carries its own query keeps it.
pub(crate) fn resolve_uri(base: &url::Url, uri: &str) -> Option<url::Url> {
    let mut resolved = base
        .join(uri)
        .ok()?;
    if resolved
        .query()
        .is_none()
        && base
            .query()
            .is_some()
    {
        resolved.set_query(base.query());
    }
    Some(resolved)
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
        is_avc: Some(false),
        time_base: Some("1/1000".to_string()),
        video_range: Some(api::VideoRange::Other),
        video_range_type: Some(api::VideoRangeType::Other),
        audio_spatial_format: Some("None".to_string()),
        localized_undefined: Some("Undefined".to_string()),
        localized_default: Some("Default".to_string()),
        localized_forced: Some("Forced".to_string()),
        localized_external: Some("External".to_string()),
        localized_hearing_impaired: Some("Hearing Impaired".to_string()),
        display_title,
        language: language.map(str::to_string),
        title: rendition.title(),
        supports_external_stream: true,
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
/// one group `subs` that every variant is joined to (as Jellyfin's
/// `DynamicHlsHelper` does). Rendition URIs are built by `rendition_uri` from
/// the stream index, so the caller decides where its own routes live.
///
/// Returns `master` unchanged when there is no variant to attach the group
/// to.
pub(crate) fn add_subtitle_renditions(
    master: &str,
    renditions: &[AdvertisedRendition],
    rendition_uri: impl Fn(i64) -> String,
) -> String {
    if renditions.is_empty()
        || !master
            .lines()
            .any(|line| line.starts_with("#EXT-X-STREAM-INF:"))
    {
        return master.to_string();
    }
    let mut seen_names = std::collections::HashSet::new();
    let mut media_lines = String::new();
    // HLS allows one DEFAULT=YES per group. The upstream renditions may come
    // from several groups, each with its own default; merged into our single
    // group, only the first stays the default.
    let mut default_written = false;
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
        let is_default = rendition.is_default && !default_written;
        default_written |= is_default;
        media_lines.push_str(&format!(
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"{name}\",DEFAULT={},AUTOSELECT={},FORCED={}{language},URI=\"{}\"\n",
            yes_no(is_default),
            yes_no(rendition.autoselect),
            yes_no(rendition.is_forced),
            sanitize_attribute_value(&rendition_uri(advertised.index)),
        ));
    }
    let mut out = String::with_capacity(master.len() + media_lines.len());
    for line in master.lines() {
        if line.starts_with("#EXT-X-STREAM-INF:") && !line.contains("SUBTITLES=") {
            out.push_str(line);
            out.push_str(",SUBTITLES=\"subs\"");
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
        let trimmed = line.trim();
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

/// One segment of a subtitle media playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubtitleSegment {
    /// `#EXT-X-MEDIA-SEQUENCE` plus the segment's position: stable while the
    /// playlist slides, unlike the position alone.
    pub sequence: u64,
    /// The URI as the playlist writes it (not resolved).
    pub uri: String,
}

/// The segments of a subtitle media playlist, with their media sequence.
pub(crate) fn subtitle_segments(playlist: &str) -> Vec<SubtitleSegment> {
    let mut media_sequence = 0u64;
    let mut position = 0u64;
    let mut segments = Vec::new();
    for line in playlist.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = value
                .trim()
                .parse()
                .unwrap_or(0);
        } else if !line.is_empty() && !line.starts_with('#') {
            segments.push(SubtitleSegment {
                sequence: media_sequence + position,
                uri: line.to_string(),
            });
            position += 1;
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
        assert!(rendition.autoselect);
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
        assert!(!renditions[1].autoselect);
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
                ("TYPE".to_string(), "SUBTITLES".to_string()),
                ("NAME".to_string(), "English, SDH".to_string()),
                ("DEFAULT".to_string(), "YES".to_string()),
                ("URI".to_string(), "a,b.m3u8".to_string()),
            ]
        );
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
        // A URI with its own query keeps it.
        let resolved = resolve_uri(&base, "seg2.vtt?cc=cc2").unwrap();
        assert_eq!(
            resolved.as_str(),
            "http://captiond:9192/hls/12147/seg2.vtt?cc=cc2"
        );
        // An absolute URI is untouched, token included.
        let resolved =
            resolve_uri(&base, "https://cdn.example/x.vtt?token=other").unwrap();
        assert_eq!(resolved.as_str(), "https://cdn.example/x.vtt?token=other");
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
            autoselect: false,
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
            autoselect: true,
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
            |index| format!("subs/{index}.m3u8"),
        );
        assert!(out.contains("NAME=\"English\""), "{out}");
        assert!(out.contains("NAME=\"English (2)\""), "{out}");
    }

    #[test]
    fn only_one_rendition_stays_default_in_the_merged_group() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n";
        let rendition = |name: &str| SubtitleRendition {
            group_id: None,
            name: Some(name.to_string()),
            language: Some("en".to_string()),
            is_default: true,
            autoselect: true,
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
            |index| format!("subs/{index}.m3u8"),
        );
        assert_eq!(
            out.matches("DEFAULT=YES")
                .count(),
            1,
            "{out}"
        );
        assert!(out.contains("NAME=\"One\",DEFAULT=YES"), "{out}");
        assert!(out.contains("NAME=\"Two\",DEFAULT=NO"), "{out}");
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
    fn reads_segments_with_the_media_sequence() {
        let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n\
            #EXT-X-MEDIA-SEQUENCE:12\n#EXTINF:4.000,\nseg12.vtt\n#EXTINF:4.000,\nseg13.vtt?token=x\n";
        let segments = subtitle_segments(playlist);
        assert_eq!(
            segments,
            vec![
                SubtitleSegment {
                    sequence: 12,
                    uri: "seg12.vtt".to_string()
                },
                SubtitleSegment {
                    sequence: 13,
                    uri: "seg13.vtt?token=x".to_string()
                },
            ]
        );
    }
}

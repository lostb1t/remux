//! Rewriting of upstream HLS master playlists served through remux.
//!
//! In DirectPlay a client plays the provider's HLS stream itself, so remux is
//! not in the media path. That also means an AirPlay receiver never sees the
//! subtitle overlay the phone renders: it only gets the playlist URL. When a
//! rendition plan exists, remux answers the master request itself, absolutizes
//! every URI against the final upstream URL (so variants and segments keep
//! resolving on the upstream host) and injects subtitle renditions the
//! receiver can select natively.
//!
//! The rewrite is deliberately line-preserving: comments, unknown tags and
//! attribute order survive, so an upstream playlist keeps working even when it
//! uses tags this module does not know.

use url::Url;

/// One HLS attribute, keeping whether the source wrote it as a quoted-string:
/// the spec requires quotes for `URI`, `GROUP-ID`, `NAME`, `SUBTITLES`, … and
/// forbids them for enumerations (`TYPE=AUDIO`, `DEFAULT=YES`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attribute {
    name: String,
    value: String,
    quoted: bool,
}

/// Attribute value that may contain commas inside quotes.
fn split_attributes(input: &str) -> Vec<Attribute> {
    let mut attributes = Vec::new();
    let mut name = String::new();
    let mut value = String::new();
    let mut in_value = false;
    let mut quoted = false;
    let mut was_quoted = false;
    for c in input.chars() {
        match c {
            '"' if in_value => {
                quoted = !quoted;
                was_quoted = true;
            }
            ',' if !quoted => {
                if !name.is_empty() || !value.is_empty() {
                    attributes.push(Attribute {
                        name: name
                            .trim()
                            .to_string(),
                        value: value
                            .trim()
                            .to_string(),
                        quoted: was_quoted,
                    });
                }
                name.clear();
                value.clear();
                in_value = false;
                was_quoted = false;
            }
            '=' if !in_value && !quoted => {
                in_value = true;
            }
            _ => {
                if in_value {
                    value.push(c);
                } else {
                    name.push(c);
                }
            }
        }
    }
    if !name.is_empty() || !value.is_empty() {
        attributes.push(Attribute {
            name: name
                .trim()
                .to_string(),
            value: value
                .trim()
                .to_string(),
            quoted: was_quoted,
        });
    }
    attributes
}

fn join_attributes(attributes: &[Attribute]) -> String {
    attributes
        .iter()
        .map(|attribute| {
            let value = attribute
                .value
                .replace('"', "");
            if attribute.quoted {
                format!("{}=\"{}\"", attribute.name, value)
            } else {
                format!("{}={}", attribute.name, value)
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The value of `name` in an HLS attribute list, unquoted.
fn attribute<'a>(attributes: &'a [Attribute], name: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|attribute| {
            attribute
                .name
                .eq_ignore_ascii_case(name)
        })
        .map(|attribute| {
            attribute
                .value
                .as_str()
        })
}

/// Set (or add) one attribute on a tag line, e.g. `SUBTITLES` on a variant.
fn with_attribute(line: &str, prefix: &str, name: &str, value: &str) -> String {
    let rest = match line.strip_prefix(prefix) {
        Some(rest) => rest,
        None => return line.to_string(),
    };
    let mut attributes = split_attributes(rest);
    match attributes
        .iter_mut()
        .find(|attribute| {
            attribute
                .name
                .eq_ignore_ascii_case(name)
        }) {
        Some(existing) => existing.value = value.to_string(),
        None => attributes.push(Attribute {
            name: name.to_string(),
            value: value.to_string(),
            quoted: true,
        }),
    }
    format!("{prefix}{}", join_attributes(&attributes))
}

/// Add `group` to a variant's `SUBTITLES` attribute without dropping groups
/// upstream already declared.
fn add_subtitle_group(line: &str, group: &str) -> String {
    let prefix = "#EXT-X-STREAM-INF:";
    let Some(rest) = line.strip_prefix(prefix) else {
        return line.to_string();
    };
    let attributes = split_attributes(rest);
    let merged = match attribute(&attributes, "SUBTITLES") {
        Some(existing)
            if existing
                .split(',')
                .any(|g| g.trim() == group) =>
        {
            existing.to_string()
        }
        Some(existing)
            if !existing
                .trim()
                .is_empty() =>
        {
            format!("{existing},{group}")
        }
        _ => group.to_string(),
    };
    with_attribute(line, prefix, "SUBTITLES", &merged)
}

/// Absolutize a URI against the playlist's final URL. Relative and absolute
/// http(s) URIs become absolute; other schemes (`skd://` FairPlay keys,
/// `data:`) are left untouched.
pub fn absolutize(base: &Url, uri: &str) -> String {
    let trimmed = uri.trim();
    match Url::parse(trimmed) {
        Ok(url) if url.scheme() == "http" || url.scheme() == "https" => {
            trimmed.to_string()
        }
        Ok(_) => trimmed.to_string(),
        Err(_) => base
            .join(trimmed)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| trimmed.to_string()),
    }
}

/// Rewrite one URI attribute inside a tag line, if present.
fn rewrite_uri_attribute(line: &str, base: &Url) -> String {
    let Some((prefix, rest)) = line.split_once(':') else {
        return line.to_string();
    };
    let mut attributes = split_attributes(rest);
    let mut changed = false;
    for attribute in attributes.iter_mut() {
        let is_uri = attribute
            .name
            .eq_ignore_ascii_case("URI")
            || attribute
                .name
                .eq_ignore_ascii_case("SERVER-URI");
        if is_uri
            && !attribute
                .value
                .is_empty()
        {
            attribute.value = absolutize(base, &attribute.value);
            changed = true;
        }
    }
    if changed {
        format!("{prefix}:{}", join_attributes(&attributes))
    } else {
        line.to_string()
    }
}

/// The tags whose `URI`/`SERVER-URI` attribute must resolve upstream.
fn carries_uri(line: &str) -> bool {
    [
        "#EXT-X-MEDIA:",
        "#EXT-X-I-FRAME-STREAM-INF:",
        "#EXT-X-KEY:",
        "#EXT-X-SESSION-KEY:",
        "#EXT-X-MAP:",
        "#EXT-X-SESSION-DATA:",
        "#EXT-X-CONTENT-STEERING:",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

/// Rewrite an upstream HLS master playlist: absolutize every URI against
/// `base` (the final URL after redirects), append `media_lines` as subtitle
/// renditions and reference their group from every variant.
///
/// Returns `None` when `body` is not a master playlist (no
/// `#EXT-X-STREAM-INF`), in which case the caller must fall back to the
/// existing behaviour: a media playlist has no place to put renditions.
pub fn rewrite_master(
    body: &str,
    base: &Url,
    media_lines: &[String],
) -> Option<String> {
    let lines: Vec<&str> = body
        .lines()
        .collect();
    if !lines
        .iter()
        .any(|line| line.starts_with("#EXT-X-STREAM-INF:"))
    {
        return None;
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len() + media_lines.len());
    let mut inserted = false;
    let mut expect_variant_uri = false;
    for line in lines {
        if line.starts_with("#EXT-X-STREAM-INF:") {
            if !inserted && !media_lines.is_empty() {
                out.extend(
                    media_lines
                        .iter()
                        .cloned(),
                );
                inserted = true;
            }
            out.push(add_subtitle_group(line, "subs"));
            expect_variant_uri = true;
        } else if expect_variant_uri
            && !line.starts_with('#')
            && !line
                .trim()
                .is_empty()
        {
            out.push(absolutize(base, line));
            expect_variant_uri = false;
        } else if carries_uri(line) {
            out.push(rewrite_uri_attribute(line, base));
        } else {
            out.push(line.to_string());
        }
    }
    let mut rewritten = out.join("\n");
    if body.ends_with('\n') {
        rewritten.push('\n');
    }
    Some(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://origin.example/a/b/master.m3u8?token=secret").unwrap()
    }

    const MASTER: &str = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",URI=\"audio/en.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=4692000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\"\n\
1080p/variant.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\n\
https://cdn.example/360p.m3u8?key=1\n";

    #[test]
    fn absolutizes_variant_and_media_uris() {
        let out = rewrite_master(MASTER, &base(), &[]).unwrap();
        assert!(
            out.contains("URI=\"https://origin.example/a/b/audio/en.m3u8\""),
            "{out}"
        );
        assert!(
            out.contains("https://origin.example/a/b/1080p/variant.m3u8"),
            "{out}"
        );
        assert!(out.contains("https://cdn.example/360p.m3u8?key=1"), "{out}");
        // Comments and attribute order survive.
        assert!(out.contains("#EXT-X-VERSION:7"));
    }

    #[test]
    fn injects_renditions_before_variants_and_links_the_group() {
        let media = vec![
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",DEFAULT=YES,FORCED=NO,AUTOSELECT=YES,URI=\"subs/0/subtitles.m3u8?PlaySessionId=p\"".to_string(),
        ];
        let out = rewrite_master(MASTER, &base(), &media).unwrap();
        let media_pos = out
            .find("TYPE=SUBTITLES")
            .unwrap();
        let first_variant = out
            .find("#EXT-X-STREAM-INF:")
            .unwrap();
        assert!(media_pos < first_variant);
        let stream_lines: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("#EXT-X-STREAM-INF:"))
            .collect();
        assert_eq!(stream_lines.len(), 2);
        for line in stream_lines {
            assert!(
                line.ends_with(",SUBTITLES=\"subs\"")
                    || line.contains("SUBTITLES=\"subs\","),
                "{line}"
            );
        }
    }

    #[test]
    fn merges_an_existing_subtitles_group() {
        let master =
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,SUBTITLES=\"upstream\"\nv.m3u8\n";
        let out = rewrite_master(master, &base(), &[]).unwrap();
        assert!(out.contains("SUBTITLES=\"upstream,subs\""), "{out}");
    }

    #[test]
    fn keeps_non_http_schemes_untouched() {
        let master = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key-id\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n";
        let out = rewrite_master(master, &base(), &[]).unwrap();
        assert!(out.contains("URI=\"skd://key-id\""), "{out}");
    }

    #[test]
    fn refuses_a_media_playlist() {
        let media = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\nseg_000.ts\n#EXT-X-ENDLIST\n";
        assert!(rewrite_master(media, &base(), &[]).is_none());
    }

    #[test]
    fn quoted_attribute_values_with_commas_parse() {
        let attributes = split_attributes(
            "BANDWIDTH=1,CODECS=\"avc1.640028,mp4a.40.2\",NAME=\"a,b\"",
        );
        assert_eq!(
            attribute(&attributes, "CODECS"),
            Some("avc1.640028,mp4a.40.2")
        );
        assert_eq!(attribute(&attributes, "NAME"), Some("a,b"));
        assert_eq!(attribute(&attributes, "BANDWIDTH"), Some("1"));
    }

    #[test]
    fn preserves_a_trailing_newline_and_crlf_content() {
        let out = rewrite_master(MASTER, &base(), &[]).unwrap();
        assert!(out.ends_with('\n'));
        let crlf = MASTER.replace('\n', "\r\n");
        let out = rewrite_master(&crlf, &base(), &[]).unwrap();
        // Lines keep their content; the rewrite normalizes the terminator.
        assert!(
            out.contains("1080p/variant.m3u8")
                || out.contains("https://origin.example/a/b/1080p/variant.m3u8")
        );
    }
}

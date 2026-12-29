use anyhow::Result;
use chrono::{NaiveDateTime, TimeDelta};
use quick_xml::{events::Event, reader::Reader};
use tracing::debug;

use super::parse_program_kind;
use crate::db::ProgramKind; // used by EpgProgram

/// A single programme entry from XMLTV.
#[derive(Debug, Clone, Default)]
pub struct EpgProgram {
    /// Matches `M3uChannel::tvg_id` / XMLTV channel id
    pub channel_id: String,
    pub title: String,
    /// `<sub-title>`: the episode, or for sport often the teams.
    pub sub_title: Option<String>,
    pub description: Option<String>,
    pub start: Option<NaiveDateTime>,
    pub end: Option<NaiveDateTime>,
    pub program_kind: Option<ProgramKind>,
    /// Thumbnail URL from `<icon src="..."/>` inside `<programme>`
    pub poster: Option<String>,
    /// `<live/>`: broadcast as it happens.
    pub live: bool,
    /// `<previously-shown/>`: aired before (a repeat, unless `new` says otherwise).
    pub previously_shown: bool,
    /// `<new/>`: a first showing, whatever `previously_shown` says.
    pub new: bool,
    /// `<premiere>`: a premiere, empty or with words about it.
    pub premiere: bool,
    /// Season from `<episode-num system="xmltv_ns">`, counted from 1.
    pub season: Option<i64>,
    /// Episode from `<episode-num system="xmltv_ns">`, counted from 1.
    pub episode: Option<i64>,
    /// Every `<category>`, in order, each once (case aside): the programme's
    /// genres, as Jellyfin's XMLTV reader keeps them.
    pub categories: Vec<String>,
}

impl EpgProgram {
    /// Records a programme's flag element (`<live/>`, `<previously-shown/>`,
    /// `<new/>`, `<premiere>`), empty or not; any other name is ignored.
    fn mark(&mut self, name: &[u8]) {
        match name {
            b"live" => self.live = true,
            b"previously-shown" => self.previously_shown = true,
            b"new" => self.new = true,
            b"premiere" => self.premiere = true,
            _ => {}
        }
    }

    /// The flags as Jellyfin names a guide programme's (its `GuideManager`
    /// tags): "Live", "Repeat" for previously shown and not new, "Premiere".
    pub fn marks(&self) -> Vec<String> {
        let mut marks = Vec::new();
        if self.live {
            marks.push("Live".to_string());
        }
        if self.previously_shown && !self.new {
            marks.push("Repeat".to_string());
        }
        if self.premiere {
            marks.push("Premiere".to_string());
        }
        marks
    }
}

/// A `<channel>` entry from XMLTV: its id and every `<display-name>`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EpgChannel {
    pub id: String,
    pub display_names: Vec<String>,
}

/// One complete element streamed out of an XMLTV document.
#[derive(Debug, Clone)]
pub enum XmltvItem {
    Channel(EpgChannel),
    Programme(EpgProgram),
}

/// Parse XMLTV from any buffered reader, calling `on_item` for each complete
/// channel and programme element. The full XML is never held in memory.
pub fn parse_xmltv<R: std::io::BufRead, F: FnMut(XmltvItem)>(
    input: R,
    mut on_item: F,
) -> Result<()> {
    let mut reader = Reader::from_reader(input);
    reader
        .config_mut()
        .trim_text(true);

    let mut current: Option<EpgProgram> = None;
    let mut channel: Option<EpgChannel> = None;
    let mut in_display_name = false;
    let mut in_title = false;
    let mut in_sub_title = false;
    let mut in_desc = false;
    let mut in_category = false;
    let mut in_xmltv_ns = false;
    let mut buf = Vec::new();
    let mut total = 0usize;
    let mut with_kind = 0usize;

    loop {
        buf.clear();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => match e
                .name()
                .as_ref()
            {
                b"programme" => {
                    let mut prog = EpgProgram::default();
                    for attr in e
                        .attributes()
                        .flatten()
                    {
                        let key = attr
                            .key
                            .as_ref();
                        let val = String::from_utf8_lossy(&attr.value).into_owned();
                        match key {
                            b"channel" => prog.channel_id = val,
                            b"start" => prog.start = parse_xmltv_datetime(&val),
                            b"stop" => prog.end = parse_xmltv_datetime(&val),
                            _ => {}
                        }
                    }
                    current = Some(prog);
                }
                b"channel" if current.is_none() => {
                    channel = Some(EpgChannel {
                        id: e
                            .attributes()
                            .flatten()
                            .find(|a| {
                                a.key
                                    .as_ref()
                                    == b"id"
                            })
                            .map(|a| String::from_utf8_lossy(&a.value).into_owned())
                            .unwrap_or_default(),
                        display_names: Vec::new(),
                    });
                }
                b"display-name" => {
                    if channel.is_some() {
                        in_display_name = true;
                    }
                }
                b"title" => {
                    if current.is_some() {
                        in_title = true;
                    }
                }
                b"sub-title" => in_sub_title = current.is_some(),
                b"desc" => {
                    if current.is_some() {
                        in_desc = true;
                    }
                }
                b"category" => {
                    if current.is_some() {
                        in_category = true;
                    }
                }
                b"episode-num" => {
                    in_xmltv_ns = current.is_some()
                        && e.attributes()
                            .flatten()
                            .any(|a| {
                                a.key
                                    .as_ref()
                                    == b"system"
                                    && a.value
                                        .as_ref()
                                        == b"xmltv_ns"
                            });
                }
                name => {
                    if let Some(ref mut prog) = current {
                        prog.mark(name);
                    }
                }
            },
            Ok(Event::Text(ref e)) => {
                if in_display_name && let Some(ref mut ch) = channel {
                    let name = e
                        .unescape()
                        .unwrap_or_default();
                    if !name.is_empty() {
                        ch.display_names
                            .push(name.into_owned());
                    }
                } else if let Some(ref mut prog) = current {
                    let text = e
                        .unescape()
                        .unwrap_or_default()
                        .into_owned();
                    if in_xmltv_ns {
                        let (season, episode) = parse_xmltv_ns(&text);
                        prog.season = season;
                        prog.episode = episode;
                    } else if in_title {
                        prog.title = text;
                    } else if in_sub_title {
                        // Others are translations, or an episode number.
                        prog.sub_title
                            .get_or_insert(text);
                    } else if in_desc {
                        prog.description = Some(text);
                    } else if in_category {
                        let category = text.trim();
                        if !category.is_empty()
                            && !prog
                                .categories
                                .iter()
                                .any(|c| c.eq_ignore_ascii_case(category))
                        {
                            prog.categories
                                .push(category.to_string());
                        }
                        if prog
                            .program_kind
                            .is_none()
                        {
                            let kind = parse_program_kind(&text);
                            debug!(category = %text, matched = ?kind, "xmltv category");
                            prog.program_kind = kind;
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => match e
                .name()
                .as_ref()
            {
                b"display-name" => in_display_name = false,
                b"channel" => {
                    if let Some(ch) = channel.take()
                        && !ch
                            .id
                            .is_empty()
                    {
                        on_item(XmltvItem::Channel(ch));
                    }
                }
                b"title" => in_title = false,
                b"sub-title" => in_sub_title = false,
                b"desc" => in_desc = false,
                b"category" => in_category = false,
                b"episode-num" => in_xmltv_ns = false,
                b"programme" => {
                    if let Some(prog) = current.take() {
                        if !prog
                            .channel_id
                            .is_empty()
                            && !prog
                                .title
                                .is_empty()
                        {
                            if prog
                                .program_kind
                                .is_some()
                            {
                                with_kind += 1;
                            }
                            total += 1;
                            on_item(XmltvItem::Programme(prog));
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Empty(ref e)) => {
                if let Some(ref mut prog) = current {
                    prog.mark(
                        e.name()
                            .as_ref(),
                    );
                }
                if e.name()
                    .as_ref()
                    == b"icon"
                {
                    if let Some(ref mut prog) = current {
                        if prog
                            .poster
                            .is_none()
                        {
                            prog.poster = e
                                .attributes()
                                .flatten()
                                .find_map(|a| {
                                    if a.key
                                        .as_ref()
                                        == b"src"
                                    {
                                        let url = String::from_utf8_lossy(&a.value)
                                            .into_owned();
                                        if !url.is_empty() { Some(url) } else { None }
                                    } else {
                                        None
                                    }
                                });
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(anyhow::anyhow!("XMLTV parse error: {}", e)),
            _ => {}
        }
    }

    debug!(total, with_program_kind = with_kind, "xmltv parse complete");
    Ok(())
}

/// Season and episode from an `xmltv_ns` episode number, `season.episode.part`
/// counted from 0, each part optionally `n/total`: "1.4.0/1" is season 2,
/// episode 5. Read as Jellyfin's XMLTV reader does; an empty or unreadable
/// part is left out.
fn parse_xmltv_ns(value: &str) -> (Option<i64>, Option<i64>) {
    let value: String = value
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let mut parts = value.split('.');
    let mut number = || {
        parts
            .next()
            .and_then(|part| {
                part.split('/')
                    .next()?
                    .parse::<i64>()
                    .ok()
            })
            .filter(|n| *n >= 0)
            .map(|n| n + 1)
    };
    let season = number();
    let episode = number();
    (season, episode)
}

/// Parse XMLTV datetime format: `20240101120000 +0000` or `20240101120000`,
/// returned in UTC. A missing or malformed offset is taken as UTC.
fn parse_xmltv_datetime(s: &str) -> Option<NaiveDateTime> {
    let mut parts = s.split_whitespace();
    let dt_part = parts.next()?;
    // Try common formats
    let dt = NaiveDateTime::parse_from_str(dt_part, "%Y%m%d%H%M%S")
        .or_else(|_| NaiveDateTime::parse_from_str(dt_part, "%Y%m%d%H%M"))
        .ok()?;
    let offset = parts
        .next()
        .and_then(parse_utc_offset)
        .unwrap_or_default();
    Some(dt - offset)
}

/// Parse an XMLTV `+HHMM` / `-HHMM` offset.
fn parse_utc_offset(s: &str) -> Option<TimeDelta> {
    let (sign, hhmm) = match s.split_at_checked(1)? {
        ("+", rest) => (1, rest),
        ("-", rest) => (-1, rest),
        _ => return None,
    };
    if hhmm.len() != 4
        || !hhmm
            .bytes()
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hours: i64 = hhmm[..2]
        .parse()
        .ok()?;
    let minutes: i64 = hhmm[2..]
        .parse()
        .ok()?;
    if hours > 14 || minutes > 59 {
        return None;
    }
    Some(TimeDelta::minutes(sign * (hours * 60 + minutes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_channels_with_every_display_name() {
        let xml = r#"<?xml version="1.0"?><tv>
<channel id="cnn.us"><display-name lang="en">CNN</display-name><display-name>CNN &amp; Friends</display-name><icon src="x.png"/></channel>
<channel id=""><display-name>No id</display-name></channel>
<programme start="20990101120000 +0000" channel="cnn.us"><title>News</title></programme>
</tv>"#;
        let mut channels = Vec::new();
        let mut programmes = Vec::new();
        parse_xmltv(xml.as_bytes(), |item| match item {
            XmltvItem::Channel(c) => channels.push(c),
            XmltvItem::Programme(p) => programmes.push(p.title),
        })
        .unwrap();

        assert_eq!(
            channels,
            vec![EpgChannel {
                id: "cnn.us".into(),
                display_names: vec!["CNN".into(), "CNN & Friends".into()],
            }]
        );
        assert_eq!(programmes, vec!["News"]);
    }

    #[test]
    fn keeps_every_category_once_and_the_first_kind_it_can_read() {
        let xml = r#"<?xml version="1.0"?><tv>
<programme start="20261217171000 +0000" channel="tv2sport2.no"><title>Elkjoep-ligaen: Runar - Kolstad</title><category>Sports</category><category>Handball</category><category> handball </category><category></category><category>Sports event</category></programme>
<programme start="20261217180000 +0000" channel="nrk1.no"><title>Dagsrevyen</title></programme>
</tv>"#;
        let mut programmes = Vec::new();
        parse_xmltv(xml.as_bytes(), |item| {
            if let XmltvItem::Programme(p) = item {
                programmes.push(p);
            }
        })
        .unwrap();
        assert_eq!(
            programmes[0].categories,
            vec!["Sports", "Handball", "Sports event"]
        );
        assert_eq!(programmes[0].program_kind, Some(ProgramKind::Sports));
        assert!(
            programmes[1]
                .categories
                .is_empty()
        );
    }

    #[test]
    fn reads_live_repeat_and_premiere_marks_as_jellyfin_names_them() {
        let xml = r#"<?xml version="1.0"?><tv>
<programme start="20261209200000 +0000" channel="sport1.example"><title>Home - Away</title><live/><category>Sports</category></programme>
<programme start="20261210140000 +0000" channel="sport1.example"><title>Home - Away</title><previously-shown start="20261209200000"/></programme>
<programme start="20261210150000 +0000" channel="news.example"><title>Pilot</title><previously-shown></previously-shown><new/><premiere>Season premiere</premiere></programme>
<programme start="20261210160000 +0000" channel="news.example"><title>Evening News</title><desc>Live from the studio</desc></programme>
</tv>"#;
        let mut programmes = Vec::new();
        parse_xmltv(xml.as_bytes(), |item| {
            if let XmltvItem::Programme(p) = item {
                programmes.push(p);
            }
        })
        .unwrap();

        let marks: Vec<Vec<String>> = programmes
            .iter()
            .map(EpgProgram::marks)
            .collect();
        assert_eq!(
            marks,
            vec![
                vec!["Live".to_string()],
                vec!["Repeat".to_string()],
                vec!["Premiere".to_string()],
                vec![],
            ]
        );
        assert_eq!(programmes[0].program_kind, Some(ProgramKind::Sports));
        assert_eq!(programmes[2].title, "Pilot");
    }

    #[test]
    fn reads_season_and_episode_from_xmltv_ns() {
        let xml = r#"<?xml version="1.0"?><tv>
<programme start="20261210180000 +0000" channel="drama.example"><title>A Drama</title><episode-num system="onscreen">S02E05</episode-num><episode-num system="xmltv_ns">1 . 4 . 0/1</episode-num></programme>
<programme start="20261210190000 +0000" channel="drama.example"><title>A Daily Show</title><episode-num system="xmltv_ns">.26/100.</episode-num></programme>
<programme start="20261210200000 +0000" channel="drama.example"><title>A Film</title><episode-num system="dd_progid">MV0001.0000</episode-num></programme>
</tv>"#;
        let mut programmes = Vec::new();
        parse_xmltv(xml.as_bytes(), |item| {
            if let XmltvItem::Programme(p) = item {
                programmes.push(p);
            }
        })
        .unwrap();

        let numbers: Vec<_> = programmes
            .iter()
            .map(|p| (p.season, p.episode))
            .collect();
        assert_eq!(
            numbers,
            [(Some(2), Some(5)), (None, Some(27)), (None, None)]
        );
        assert_eq!(programmes[0].title, "A Drama");
    }

    fn dt(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    #[test]
    fn converts_programme_times_to_utc() {
        assert_eq!(
            parse_xmltv_datetime("20261203180000 -0500"),
            Some(dt("2026-12-03 23:00:00"))
        );
        assert_eq!(
            parse_xmltv_datetime("20261203010000 +0530"),
            Some(dt("2026-12-02 19:30:00"))
        );
        assert_eq!(
            parse_xmltv_datetime("20261203180000 +0000"),
            Some(dt("2026-12-03 18:00:00"))
        );
    }

    #[test]
    fn missing_or_malformed_offset_is_utc() {
        let utc = Some(dt("2026-12-03 18:00:00"));
        assert_eq!(parse_xmltv_datetime("20261203180000"), utc);
        assert_eq!(parse_xmltv_datetime("202612031800"), utc);
        for bad in ["EST", "+5", "-05:00", "+2500", "+0560", "0500", "+-500"] {
            assert_eq!(
                parse_xmltv_datetime(&format!("20261203180000 {bad}")),
                utc,
                "{bad}"
            );
        }
        assert_eq!(parse_xmltv_datetime("not a date +0000"), None);
    }
}

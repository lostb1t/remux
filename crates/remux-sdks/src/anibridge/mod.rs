//! anibridge-mappings (<https://github.com/anibridge/anibridge-mappings>,
//! MIT): which TMDB or TVDB season and episodes an AniList entry covers.
//!
//! The file maps `anilist:<id>` to descriptors such as `tmdb_show:95479:s1`,
//! each with episode ranges: `{"1-23": "25-47"}` says the entry's episodes
//! 1-23 are that season's episodes 25-47. Only series seasons are kept here:
//! specials (season 0), movies and other databases are dropped while reading,
//! so the 9 MB file shrinks to well under 1 MB in memory. Ranges with a
//! ratio (`|2`: two of the entry's episodes make one, or the other way round)
//! are rare and skipped.
//!
//! Both numberings are kept and looked up separately: TMDB and TVDB often
//! split a long anime differently (Re:ZERO's second season is TMDB season 1,
//! episodes 26-38, and TVDB season 2, episodes 1-13), and a library may
//! follow either.

use anyhow::{Result, anyhow, bail};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, Visitor},
};
use std::collections::{BTreeMap, HashMap};

pub const MAPPINGS_URL: &str = "https://github.com/anibridge/anibridge-mappings/releases/download/v3/mappings.min.json";

/// The database a series id belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Provider {
    Tmdb,
    Tvdb,
}

/// One episode of a TMDB or TVDB series, with the episode of the AniList
/// entry it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedEpisode {
    pub provider: Provider,
    pub show_id: i64,
    pub season: i64,
    pub episode: i64,
    pub anilist_episode: i64,
}

/// `5` is `(5, Some(5))`, `1-12` is `(1, Some(12))`, `1156-` is open-ended.
type Range = (i64, Option<i64>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Span {
    /// The entry's episodes.
    source: Range,
    /// The season's episodes, in order. `16,23` names two single episodes.
    target: Vec<Range>,
}

impl Span {
    /// The season's episodes this span covers once `progress` of the entry's
    /// episodes are watched, each with the entry's episode it is.
    fn watched(&self, progress: i64) -> Vec<(i64, i64)> {
        let (start, end) = self.source;
        let last = end.map_or(progress, |e| e.min(progress));
        let mut out = Vec::new();
        let mut source = start;
        for &(from, to) in &self.target {
            let mut episode = from;
            while source <= last && to.is_none_or(|to| episode <= to) {
                out.push((episode, source));
                episode += 1;
                source += 1;
            }
        }
        out
    }

    /// The entry's episode that is this season's `episode`, if covered.
    fn source_of(&self, episode: i64) -> Option<i64> {
        let mut offset = 0;
        for &(from, to) in &self.target {
            if episode >= from && to.is_none_or(|to| episode <= to) {
                let source = self
                    .source
                    .0
                    + offset
                    + episode
                    - from;
                return self
                    .source
                    .1
                    .is_none_or(|end| source <= end)
                    .then_some(source);
            }
            offset += to? - from + 1;
        }
        None
    }

    /// The entry's last episode in this span, unless both ends are open.
    fn last_source(&self) -> Option<i64> {
        let (start, end) = self.source;
        let covered = self
            .target
            .iter()
            .map(|&(from, to)| to.map(|to| to - from + 1))
            .sum::<Option<i64>>()
            .map(|n| start + n - 1);
        match (end, covered) {
            (Some(end), Some(covered)) => Some(end.min(covered)),
            (end, covered) => end.or(covered),
        }
    }
}

/// One season of one series an entry covers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeasonMap {
    provider: Provider,
    show_id: i64,
    season: i64,
    spans: Vec<Span>,
}

/// The mappings of every AniList entry that covers a series season.
#[derive(Debug, Default)]
pub struct Mappings {
    /// Per entry, both numberings.
    by_entry: HashMap<i64, Vec<SeasonMap>>,
    /// Per series, every entry covering one of its seasons in that numbering.
    by_show: HashMap<(Provider, i64), Vec<i64>>,
}

/// What the file holds at the top level: `$meta` and the AniList entries,
/// read straight from the bytes so the other databases' entries are skipped
/// without being built.
#[derive(Default)]
struct Raw {
    schema_version: Option<String>,
    /// Per entry its series descriptors (`tmdb_show:…`, `tvdb_show:…`);
    /// the other databases' are dropped.
    entries: Vec<(i64, BTreeMap<String, serde_json::Value>)>,
}

impl<'de> Deserialize<'de> for Raw {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RawVisitor;

        #[derive(Deserialize)]
        struct Meta {
            schema_version: Option<String>,
        }

        impl<'de> Visitor<'de> for RawVisitor {
            type Value = Raw;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("the anibridge mappings object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Raw, A::Error> {
                let mut raw = Raw::default();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "$meta" {
                        raw.schema_version = map
                            .next_value::<Meta>()?
                            .schema_version;
                    } else if let Some(id) = key
                        .strip_prefix("anilist:")
                        .and_then(|id| {
                            id.parse()
                                .ok()
                        })
                    {
                        let descriptors: BTreeMap<String, serde_json::Value> = map
                            .next_value::<BTreeMap<String, serde_json::Value>>()?
                            .into_iter()
                            .filter(|(k, _)| {
                                k.starts_with("tmdb_show:")
                                    || k.starts_with("tvdb_show:")
                            })
                            .collect();
                        if !descriptors.is_empty() {
                            raw.entries
                                .push((id, descriptors));
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(raw)
            }
        }

        deserializer.deserialize_map(RawVisitor)
    }
}

fn parse_number(text: &str) -> Result<i64> {
    text.parse()
        .map_err(|_| anyhow!("anibridge mappings: bad episode number {text:?}"))
}

/// `5`, `1-12` or `1156-`.
fn parse_range(text: &str) -> Result<Range> {
    match text.split_once('-') {
        None => {
            let n = parse_number(text)?;
            Ok((n, Some(n)))
        }
        Some((from, "")) => Ok((parse_number(from)?, None)),
        Some((from, to)) => {
            let (from, to) = (parse_number(from)?, parse_number(to)?);
            if to < from {
                bail!("anibridge mappings: backwards range {text:?}");
            }
            Ok((from, Some(to)))
        }
    }
}

/// A span, or `None` for one with a ratio.
fn parse_span(source: &str, target: &str) -> Result<Option<Span>> {
    if target.contains('|') {
        return Ok(None);
    }
    Ok(Some(Span {
        source: parse_range(source)?,
        target: target
            .split(',')
            .map(parse_range)
            .collect::<Result<_>>()?,
    }))
}

/// `tmdb_show:95479:s1`, or `None` for season 0.
fn parse_descriptor(text: &str) -> Result<Option<(Provider, i64, i64)>> {
    let bad = || anyhow!("anibridge mappings: bad descriptor {text:?}");
    let mut parts = text.split(':');
    let provider = match parts.next() {
        Some("tmdb_show") => Provider::Tmdb,
        Some("tvdb_show") => Provider::Tvdb,
        _ => return Err(bad()),
    };
    let show_id = parts
        .next()
        .and_then(|id| {
            id.parse()
                .ok()
        })
        .ok_or_else(bad)?;
    let season: i64 = parts
        .next()
        .and_then(|s| s.strip_prefix('s'))
        .and_then(|s| {
            s.parse()
                .ok()
        })
        .ok_or_else(bad)?;
    if parts
        .next()
        .is_some()
    {
        return Err(bad());
    }
    Ok((season != 0).then_some((provider, show_id, season)))
}

/// One entry's series seasons, or an error if any of them is not shaped as
/// expected.
fn read_entry(
    descriptors: BTreeMap<String, serde_json::Value>,
) -> Result<Vec<SeasonMap>> {
    let mut seasons = Vec::new();
    for (descriptor, ranges) in descriptors {
        let Some((provider, show_id, season)) = parse_descriptor(&descriptor)? else {
            continue;
        };
        let ranges: BTreeMap<String, String> = serde_json::from_value(ranges)?;
        let mut spans = Vec::new();
        for (source, target) in &ranges {
            spans.extend(parse_span(source, target)?);
        }
        if !spans.is_empty() {
            seasons.push(SeasonMap {
                provider,
                show_id,
                season,
                spans,
            });
        }
    }
    Ok(seasons)
}

impl Mappings {
    /// Reads the v3 file. An entry not shaped as expected is skipped whole
    /// rather than guessed at; a schema other than 3.x, or a file of which
    /// no entry could be read, is an error.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let raw: Raw = serde_json::from_slice(bytes)?;
        let version = raw
            .schema_version
            .unwrap_or_default();
        if !version.starts_with("3.") {
            bail!("anibridge mappings: schema {version:?} is not 3.x");
        }
        let mut out = Mappings::default();
        let mut skipped = 0;
        for (anilist_id, descriptors) in raw.entries {
            let Ok(seasons) = read_entry(descriptors) else {
                skipped += 1;
                continue;
            };
            if seasons.is_empty() {
                continue;
            }
            for s in &seasons {
                let entries = out
                    .by_show
                    .entry((s.provider, s.show_id))
                    .or_default();
                if !entries.contains(&anilist_id) {
                    entries.push(anilist_id);
                }
            }
            out.by_entry
                .insert(anilist_id, seasons);
        }
        if skipped > 0 {
            tracing::warn!(
                skipped,
                "anibridge mappings: skipped entries that could not be read"
            );
        }
        if out
            .by_entry
            .is_empty()
        {
            bail!("anibridge mappings: no entry could be read");
        }
        Ok(out)
    }

    /// The series episodes in `provider`'s numbering that an entry with
    /// `progress` episodes watched covers.
    pub fn watched_episodes(
        &self,
        anilist_id: i64,
        progress: i64,
        provider: Provider,
    ) -> Vec<MappedEpisode> {
        let Some(seasons) = self
            .by_entry
            .get(&anilist_id)
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for s in seasons
            .iter()
            .filter(|s| s.provider == provider)
        {
            for span in &s.spans {
                out.extend(
                    span.watched(progress)
                        .into_iter()
                        .map(|(episode, anilist_episode)| MappedEpisode {
                            provider: s.provider,
                            show_id: s.show_id,
                            season: s.season,
                            episode,
                            anilist_episode,
                        }),
                );
            }
        }
        out
    }

    /// Every season map of `key`, with the entry it belongs to.
    fn seasons_of(
        &self,
        key: (Provider, i64),
    ) -> impl Iterator<Item = (i64, &SeasonMap)> {
        self.by_show
            .get(&key)
            .into_iter()
            .flatten()
            .flat_map(move |id| {
                self.by_entry
                    .get(id)
                    .into_iter()
                    .flatten()
                    .filter(move |s| (s.provider, s.show_id) == key)
                    .map(move |s| (*id, s))
            })
    }

    /// The entries, and their episode, that one episode of `provider`'s
    /// series `show_id` is. Usually one.
    pub fn entry_episode(
        &self,
        provider: Provider,
        show_id: i64,
        season: i64,
        episode: i64,
    ) -> Vec<(i64, i64)> {
        let mut out = Vec::new();
        for (id, s) in self
            .seasons_of((provider, show_id))
            .filter(|(_, s)| s.season == season)
        {
            if let Some(source) = s
                .spans
                .iter()
                .find_map(|span| span.source_of(episode))
            {
                push_max(&mut out, id, source);
            }
        }
        out
    }

    /// For a whole series: each entry covering it with the highest of its
    /// episodes in it. An entry whose range is open-ended (still airing) is
    /// left out, since its last episode is not known.
    pub fn entry_last_episodes(
        &self,
        provider: Provider,
        show_id: i64,
    ) -> Vec<(i64, i64)> {
        let mut out = Vec::new();
        for (id, s) in self.seasons_of((provider, show_id)) {
            for last in s
                .spans
                .iter()
                .filter_map(Span::last_source)
            {
                push_max(&mut out, id, last);
            }
        }
        out
    }
}

/// Adds `(id, episode)`, keeping only the highest episode per entry.
fn push_max(out: &mut Vec<(i64, i64)>, id: i64, episode: i64) {
    match out
        .iter_mut()
        .find(|(seen, _)| *seen == id)
    {
        Some((_, best)) => *best = (*best).max(episode),
        None => out.push((id, episode)),
    }
}

/// Outcome of [`fetch`].
pub enum Fetched {
    /// The `etag` sent still names the current file.
    NotModified,
    Updated {
        mappings: Mappings,
        etag: Option<String>,
    },
}

/// Downloads `url` unless `etag` still names the current file.
#[cfg(not(target_arch = "wasm32"))]
pub async fn fetch(url: &str, etag: Option<&str>) -> anyhow::Result<Fetched> {
    let mut request = crate::SHARED_HTTP_CLIENT
        .get(url)
        .timeout(std::time::Duration::from_secs(120));
    if let Some(etag) = etag {
        request = request.header(http::header::IF_NONE_MATCH, etag);
    }
    let response = request
        .send()
        .await?;
    if response.status() == http::StatusCode::NOT_MODIFIED {
        return Ok(Fetched::NotModified);
    }
    let response = response.error_for_status()?;
    let etag = response
        .headers()
        .get(http::header::ETAG)
        .and_then(|v| {
            v.to_str()
                .ok()
        })
        .map(str::to_string);
    let bytes = response
        .bytes()
        .await?;
    Ok(Fetched::Updated {
        mappings: Mappings::from_json(&bytes)?,
        etag,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Entries as they are in the 2026-11-22 file, trimmed to what matters.
    fn sample() -> serde_json::Value {
        json!({
            "$meta": { "schema_version": "3.0.3", "generated_on": "2026-11-22T09:11:00Z" },
            // Jujutsu Kaisen: TMDB and TVDB agree.
            "anilist:113415": {
                "anidb:15275:R": { "1-24": "1-24" },
                "mal:40748": { "1-24": "1-24" },
                "tmdb_show:95479:s1": { "1-24": "1-24" },
                "tvdb_show:377543:s1": { "1-24": "1-24" }
            },
            // Jujutsu Kaisen 2nd season: TMDB counts it on in season 1, and
            // also lists it as season 2.
            "anilist:145064": {
                "tmdb_show:95479:s1": { "1-23": "25-47" },
                "tmdb_show:95479:s2": { "1-23": "1-23" },
                "tvdb_show:377543:s2": { "1-23": "1-23" }
            },
            // Re:ZERO 2nd season: TMDB counts it on in season 1, TVDB
            // starts season 2.
            "anilist:108632": {
                "tmdb_show:65942:s1": { "1-13": "26-38" },
                "tvdb_show:305089:s2": { "1-13": "1-13" }
            },
            // Solo Leveling: on TVDB only.
            "anilist:151807": {
                "mal:52299": { "1-12": "1-12" },
                "tvdb_show:389597:s1": { "1-12": "1-12" }
            },
            // A special and a ratio, both skipped.
            "anilist:1": {
                "tmdb_show:30991:s0": { "1": "1" },
                "tmdb_show:30991:s1": { "1-26": "1-26", "27-28": "27|2" }
            },
            // Split and open-ended targets.
            "anilist:102401": { "tvdb_show:75911:s1": { "1-2": "16,23" } },
            "anilist:213805": { "tvdb_show:459627:s2": { "1-": "1-" } },
            "mal:40748": { "1-24": "1-24" }
        })
    }

    fn parse(data: serde_json::Value) -> Result<Mappings> {
        Mappings::from_json(
            data.to_string()
                .as_bytes(),
        )
    }

    fn mappings() -> Mappings {
        parse(sample()).unwrap()
    }

    fn ep(
        provider: Provider,
        show_id: i64,
        season: i64,
        episode: i64,
        anilist_episode: i64,
    ) -> MappedEpisode {
        MappedEpisode {
            provider,
            show_id,
            season,
            episode,
            anilist_episode,
        }
    }

    use Provider::{Tmdb, Tvdb};

    #[test]
    fn only_series_seasons_without_a_ratio_are_kept() {
        let m = mappings();
        assert_eq!(
            m.by_entry
                .len(),
            7
        );
        assert!(
            m.watched_episodes(40748, 5, Tmdb)
                .is_empty()
        );
        let all = m.watched_episodes(1, 28, Tmdb);
        assert_eq!(all.len(), 26);
        assert!(
            all.iter()
                .all(|e| e.season == 1)
        );
    }

    #[test]
    fn progress_rolls_out_in_each_numbering() {
        let m = mappings();
        assert_eq!(
            m.watched_episodes(113415, 2, Tmdb),
            vec![ep(Tmdb, 95479, 1, 1, 1), ep(Tmdb, 95479, 1, 2, 2)]
        );
        assert_eq!(
            m.watched_episodes(145064, 2, Tmdb),
            vec![
                ep(Tmdb, 95479, 1, 25, 1),
                ep(Tmdb, 95479, 1, 26, 2),
                ep(Tmdb, 95479, 2, 1, 1),
                ep(Tmdb, 95479, 2, 2, 2),
            ]
        );
        assert_eq!(
            m.watched_episodes(108632, 1, Tmdb),
            vec![ep(Tmdb, 65942, 1, 26, 1)]
        );
        assert_eq!(
            m.watched_episodes(108632, 1, Tvdb),
            vec![ep(Tvdb, 305089, 2, 1, 1)]
        );
        assert!(
            m.watched_episodes(151807, 1, Tmdb)
                .is_empty()
        );
        assert_eq!(
            m.watched_episodes(151807, 1, Tvdb),
            vec![ep(Tvdb, 389597, 1, 1, 1)]
        );
    }

    #[test]
    fn progress_never_runs_past_the_mapped_range() {
        let m = mappings();
        let all = m.watched_episodes(113415, 99, Tmdb);
        assert_eq!(all.len(), 24);
        assert_eq!(
            all.last()
                .unwrap()
                .episode,
            24
        );
        assert!(
            m.watched_episodes(113415, 0, Tmdb)
                .is_empty()
        );
    }

    #[test]
    fn split_and_open_ended_targets_follow_the_entry() {
        let m = mappings();
        assert_eq!(
            m.watched_episodes(102401, 2, Tvdb)
                .iter()
                .map(|e| e.episode)
                .collect::<Vec<_>>(),
            vec![16, 23]
        );
        assert_eq!(
            m.watched_episodes(213805, 3, Tvdb)
                .len(),
            3
        );
    }

    #[test]
    fn an_episode_maps_back_to_its_entry_in_either_numbering() {
        let m = mappings();
        // Season 1 episode 30 on TMDB is the second season's episode 6.
        assert_eq!(m.entry_episode(Tmdb, 95479, 1, 30), vec![(145064, 6)]);
        assert_eq!(m.entry_episode(Tmdb, 95479, 1, 3), vec![(113415, 3)]);
        assert_eq!(m.entry_episode(Tmdb, 95479, 2, 23), vec![(145064, 23)]);
        assert!(
            m.entry_episode(Tmdb, 95479, 1, 48)
                .is_empty()
        );
        assert_eq!(m.entry_episode(Tvdb, 377543, 2, 1), vec![(145064, 1)]);
        // Re:ZERO's second season, episode 5, in both numberings.
        assert_eq!(m.entry_episode(Tmdb, 65942, 1, 30), vec![(108632, 5)]);
        assert_eq!(m.entry_episode(Tvdb, 305089, 2, 5), vec![(108632, 5)]);
        assert!(
            m.entry_episode(Tmdb, 65942, 2, 5)
                .is_empty()
        );
        assert_eq!(m.entry_episode(Tvdb, 75911, 1, 23), vec![(102401, 2)]);
        assert!(
            m.entry_episode(Tvdb, 75911, 1, 17)
                .is_empty()
        );
    }

    #[test]
    fn a_whole_series_maps_to_each_entrys_last_episode() {
        let m = mappings();
        let mut series = m.entry_last_episodes(Tvdb, 377543);
        series.sort();
        assert_eq!(series, vec![(113415, 24), (145064, 23)]);
        assert_eq!(m.entry_last_episodes(Tvdb, 75911), vec![(102401, 2)]);
        // An open target with a known end on the entry's side.
        let mut data = sample();
        data["anilist:300001"] = json!({ "tvdb_show:500001:s1": { "1-12": "13-" } });
        assert_eq!(
            parse(data)
                .unwrap()
                .entry_last_episodes(Tvdb, 500001),
            vec![(300001, 12)]
        );
        // Still airing: the last episode is not known.
        assert!(
            m.entry_last_episodes(Tvdb, 459627)
                .is_empty()
        );
    }

    #[test]
    fn an_entry_that_cannot_be_read_is_skipped_but_not_a_foreign_file() {
        for bad in [
            json!({ "1-12": 12 }),
            json!({ "1-12": "" }),
            json!({ "1|2": "1-12" }),
            json!({ "12-1": "1-12" }),
            json!(null),
        ] {
            let mut data = sample();
            data["anilist:151807"]["tvdb_show:389597:s1"] = bad;
            let m = parse(data).unwrap();
            assert!(
                m.watched_episodes(151807, 1, Tvdb)
                    .is_empty()
            );
            assert_eq!(
                m.watched_episodes(113415, 1, Tmdb)
                    .len(),
                1
            );
        }
        let mut data = sample();
        data["anilist:151807"]["tvdb_show:389597:s1:x"] = json!({ "1-12": "1-12" });
        assert!(
            parse(data)
                .unwrap()
                .watched_episodes(151807, 1, Tvdb)
                .is_empty()
        );

        let mut data = sample();
        data["$meta"]["schema_version"] = json!("4.0.0");
        assert!(
            parse(data)
                .unwrap_err()
                .to_string()
                .contains("4.0.0")
        );
        assert!(parse(json!({ "$meta": { "schema_version": "3.1.0" } })).is_err());
        assert!(parse(json!([])).is_err());
    }

    #[tokio::test]
    async fn fetch_sends_the_etag_and_keeps_a_current_file() {
        let server = httpmock::MockServer::start();
        let unchanged = server.mock(|when, then| {
            when.path("/m.json")
                .header("if-none-match", "\"v1\"");
            then.status(304);
        });
        let fresh = server.mock(|when, then| {
            when.path("/m.json")
                .matches(|req| {
                    !req.headers
                        .iter()
                        .flatten()
                        .any(|(k, _)| k.eq_ignore_ascii_case("if-none-match"))
                });
            then.status(200)
                .header("etag", "\"v1\"")
                .body(sample().to_string());
        });
        let url = server.url("/m.json");

        let Fetched::Updated { mappings, etag } = fetch(&url, None)
            .await
            .unwrap()
        else {
            panic!("expected a download");
        };
        assert_eq!(
            mappings
                .by_entry
                .len(),
            7
        );
        assert_eq!(etag.as_deref(), Some("\"v1\""));
        assert!(matches!(
            fetch(&url, etag.as_deref())
                .await
                .unwrap(),
            Fetched::NotModified
        ));
        fresh.assert_hits(1);
        unchanged.assert_hits(1);
    }
}

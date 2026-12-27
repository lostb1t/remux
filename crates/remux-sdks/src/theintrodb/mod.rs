use crate::{
    CachedEndpoint, ClientError, Endpoint, RestClient,
    remux::{MediaSegments, Segment},
};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const BASE_URL: &str = "https://api.theintrodb.org/v4";
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
/// Releases of one cut differ by seconds (logos, a trimmed end), other cuts
/// often by less than the 5 minutes the API matches within.
const MAX_DURATION_DIFF_MS: i64 = 60_000;

/// A missing start is the start of the file, a missing end its end.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TheIntroDbSegment {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
}

/// `/media` lists every known segment of a movie or an episode, by type.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TheIntroDbResponse {
    /// Length of the release the segments were timed on.
    group_duration_ms: Option<i64>,
    #[serde(default)]
    intro: Vec<TheIntroDbSegment>,
    #[serde(default)]
    recap: Vec<TheIntroDbSegment>,
    #[serde(default)]
    credits: Vec<TheIntroDbSegment>,
    #[serde(default)]
    preview: Vec<TheIntroDbSegment>,
}

impl TheIntroDbResponse {
    /// Whether the segments were timed on the cut being played. The API falls
    /// back to the most submitted version when none is close to `duration_ms`.
    /// Where either length is unknown a movie's can't be trusted.
    fn is_same_cut(&self, is_movie: bool, duration_ms: Option<i64>) -> bool {
        match (duration_ms, self.group_duration_ms) {
            (Some(played), Some(timed)) => {
                (played - timed).abs() <= MAX_DURATION_DIFF_MS
            }
            _ => !is_movie,
        }
    }

    /// `duration_ms` is the played file's, where known.
    fn into_segments(self, duration_ms: Option<i64>) -> MediaSegments {
        let duration = duration_ms.or(self.group_duration_ms);
        let segment = |s: &TheIntroDbSegment| {
            let start = s
                .start_ms
                .unwrap_or(0);
            let end = match (s.end_ms, duration) {
                (Some(end), Some(duration)) => end.min(duration),
                (end, duration) => end.or(duration)?,
            };
            (end > start).then_some(Segment {
                start_ticks: start * 10_000,
                end_ticks: end * 10_000,
            })
        };
        // Credits or a preview from the very start would be the whole file.
        let has_start = |s: &&TheIntroDbSegment| s.start_ms > Some(0);
        MediaSegments {
            intro: self
                .intro
                .first()
                .and_then(segment),
            recap: self
                .recap
                .first()
                .and_then(segment),
            // The last one: credits can be split by a scene.
            outro: self
                .credits
                .iter()
                .rfind(has_start)
                .and_then(segment),
            preview: self
                .preview
                .iter()
                .find(has_start)
                .and_then(segment),
            ..MediaSegments::default()
        }
    }
}

#[derive(Clone, Serialize)]
struct MediaEndpoint {
    imdb_id: String,
    /// Season and episode number; none for a movie.
    episode: Option<(i64, i64)>,
    duration_ms: Option<i64>,
}

impl Endpoint for MediaEndpoint {
    type Output = TheIntroDbResponse;

    fn path(&self) -> String {
        // `details` adds `group_duration_ms`.
        let mut path = format!("/media?imdb_id={}&details=true", self.imdb_id);
        if let Some((season, episode)) = self.episode {
            path.push_str(&format!("&season={season}&episode={episode}"));
        }
        if let Some(duration_ms) = self.duration_ms {
            path.push_str(&format!("&duration_ms={duration_ms}"));
        }
        path
    }
}

/// `imdb_id` is the movie's, or the show's with the season and episode number.
/// `duration_ms` is the length of the file being played; a movie of unknown
/// length has no segments, since they could be another cut's.
pub async fn fetch_segments(
    imdb_id: &str,
    episode: Option<(i64, i64)>,
    duration_ms: Option<i64>,
) -> Result<MediaSegments> {
    let is_movie = episode.is_none();
    if is_movie && duration_ms.is_none() {
        return Ok(MediaSegments::default());
    }
    let client = RestClient::new(BASE_URL)
        .map_err(|e| anyhow!("theintrodb client error: {e}"))?
        .with_retry(crate::ExponentialBackoff::builder().build_with_max_retries(3));

    let ep = MediaEndpoint {
        imdb_id: imdb_id.to_string(),
        episode,
        duration_ms,
    };
    match client
        .execute(ep.with_cache(CACHE_TTL))
        .await
    {
        Ok(resp) if resp.is_same_cut(is_movie, duration_ms) => {
            Ok(resp.into_segments(duration_ms))
        }
        Ok(_) => Ok(MediaSegments::default()),
        Err(ClientError::Http { status: 404, .. }) => Ok(MediaSegments::default()),
        Err(e) => Err(anyhow!("theintrodb request failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(json: serde_json::Value) -> TheIntroDbResponse {
        serde_json::from_value(json).unwrap()
    }

    fn ticks(segment: Option<Segment>) -> Option<(i64, i64)> {
        segment.map(|s| (s.start_ticks, s.end_ticks))
    }

    #[test]
    fn open_segments_run_from_the_start_and_to_the_end_of_the_file() {
        let resp = response(serde_json::json!({
            "group_duration_ms": 8_888_000,
            "intro": [{"start_ms": null, "end_ms": 38_000}],
            "credits": [
                {"start_ms": 8_100_000, "end_ms": 8_200_000},
                {"start_ms": 8_455_000, "end_ms": null},
            ],
        }));
        let segments = resp
            .clone()
            .into_segments(Some(8_890_000));
        assert_eq!(ticks(segments.intro), Some((0, 380_000_000)));
        assert_eq!(
            ticks(segments.outro),
            Some((84_550_000_000, 88_900_000_000))
        );
        assert!(
            segments
                .recap
                .is_none()
        );
        // Without the file's length, the one the segments were timed on.
        assert_eq!(
            ticks(
                resp.into_segments(None)
                    .outro
            ),
            Some((84_550_000_000, 88_880_000_000))
        );
    }

    #[test]
    fn a_segment_ends_with_the_file() {
        let segments = response(serde_json::json!({
            "credits": [{"start_ms": 8_000_000, "end_ms": 8_888_000}],
        }))
        .into_segments(Some(8_880_000));
        assert_eq!(
            ticks(segments.outro),
            Some((80_000_000_000, 88_800_000_000))
        );
    }

    #[test]
    fn credits_need_a_start() {
        let segments = response(serde_json::json!({
            "credits": [{"start_ms": null, "end_ms": null}],
            "preview": [{"start_ms": 0, "end_ms": null}],
        }))
        .into_segments(Some(8_880_000));
        assert!(segments.is_empty());
    }

    #[test]
    fn segments_of_another_cut_are_ignored() {
        // Timed on a 2:58:25 theatrical cut.
        let resp = response(serde_json::json!({"group_duration_ms": 10_705_000}));
        for is_movie in [true, false] {
            assert!(resp.is_same_cut(is_movie, Some(10_718_000)));
            // The 3:48 extended cut, and one inside the API's 5 minutes.
            assert!(!resp.is_same_cut(is_movie, Some(13_680_000)));
            assert!(!resp.is_same_cut(is_movie, Some(10_900_000)));
        }
    }

    #[test]
    fn a_movie_needs_both_lengths() {
        let timed = response(serde_json::json!({"group_duration_ms": 10_705_000}));
        let untimed = response(serde_json::json!({"group_duration_ms": null}));
        assert!(!timed.is_same_cut(true, None));
        assert!(!untimed.is_same_cut(true, Some(10_705_000)));
        assert!(timed.is_same_cut(false, None));
        assert!(untimed.is_same_cut(false, Some(1_300_000)));
    }

    #[test]
    fn the_path_carries_what_is_known() {
        let path = |episode, duration_ms| {
            MediaEndpoint {
                imdb_id: "tt1".to_string(),
                episode,
                duration_ms,
            }
            .path()
        };
        assert_eq!(
            path(None, Some(7_200_000)),
            "/media?imdb_id=tt1&details=true&duration_ms=7200000"
        );
        assert_eq!(
            path(Some((2, 3)), None),
            "/media?imdb_id=tt1&details=true&season=2&episode=3"
        );
    }
}

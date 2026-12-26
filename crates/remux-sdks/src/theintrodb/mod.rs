use crate::{
    CachedEndpoint, ClientError, Endpoint, RestClient,
    remux::{MediaSegments, Segment},
};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const BASE_URL: &str = "https://api.theintrodb.org/v4";
const CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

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

fn to_segment(s: Option<&TheIntroDbSegment>, duration: Option<i64>) -> Option<Segment> {
    let s = s?;
    let start = s
        .start_ms
        .unwrap_or(0);
    let end = s
        .end_ms
        .or(duration)?;
    (end > start).then_some(Segment {
        start_ticks: start * 10_000,
        end_ticks: end * 10_000,
    })
}

impl From<TheIntroDbResponse> for MediaSegments {
    fn from(resp: TheIntroDbResponse) -> Self {
        let duration = resp.group_duration_ms;
        MediaSegments {
            intro: to_segment(
                resp.intro
                    .first(),
                duration,
            ),
            recap: to_segment(
                resp.recap
                    .first(),
                duration,
            ),
            // The last one: credits can be split by a scene.
            outro: to_segment(
                resp.credits
                    .last(),
                duration,
            ),
            preview: to_segment(
                resp.preview
                    .first(),
                duration,
            ),
            ..MediaSegments::default()
        }
    }
}

#[derive(Clone, Serialize)]
struct MediaEndpoint {
    imdb_id: String,
    /// Season and episode number; none for a movie.
    episode: Option<(i64, i64)>,
}

impl Endpoint for MediaEndpoint {
    type Output = TheIntroDbResponse;

    fn path(&self) -> String {
        // `details` adds `group_duration_ms`.
        let mut path = format!("/media?imdb_id={}&details=true", self.imdb_id);
        if let Some((season, episode)) = self.episode {
            path.push_str(&format!("&season={season}&episode={episode}"));
        }
        path
    }
}

/// `imdb_id` is the movie's, or the show's with the season and episode number.
pub async fn fetch_segments(
    imdb_id: &str,
    episode: Option<(i64, i64)>,
) -> Result<MediaSegments> {
    let client = RestClient::new(BASE_URL)
        .map_err(|e| anyhow!("theintrodb client error: {e}"))?
        .with_retry(crate::ExponentialBackoff::builder().build_with_max_retries(3));

    let ep = MediaEndpoint {
        imdb_id: imdb_id.to_string(),
        episode,
    };
    match client
        .execute(ep.with_cache(CACHE_TTL))
        .await
    {
        Ok(resp) => Ok(resp.into()),
        Err(ClientError::Http { status: 404, .. }) => Ok(MediaSegments::default()),
        Err(e) => Err(anyhow!("theintrodb request failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_segments_run_from_the_start_and_to_the_end() {
        let resp: TheIntroDbResponse = serde_json::from_value(serde_json::json!({
            "group_duration_ms": 8_888_000,
            "intro": [{"start_ms": null, "end_ms": 38_000}],
            "credits": [
                {"start_ms": 8_100_000, "end_ms": 8_200_000},
                {"start_ms": 8_455_000, "end_ms": null},
            ],
        }))
        .unwrap();
        let segments = MediaSegments::from(resp);
        let ticks = |s: Option<Segment>| s.map(|s| (s.start_ticks, s.end_ticks));
        assert_eq!(ticks(segments.intro), Some((0, 380_000_000)));
        assert_eq!(
            ticks(segments.outro),
            Some((84_550_000_000, 88_880_000_000))
        );
        assert!(
            segments
                .recap
                .is_none()
        );
    }

    #[test]
    fn a_movie_is_asked_for_without_numbers() {
        let path = |episode| {
            MediaEndpoint {
                imdb_id: "tt1".to_string(),
                episode,
            }
            .path()
        };
        assert_eq!(path(None), "/media?imdb_id=tt1&details=true");
        assert_eq!(
            path(Some((2, 3))),
            "/media?imdb_id=tt1&details=true&season=2&episode=3"
        );
    }
}

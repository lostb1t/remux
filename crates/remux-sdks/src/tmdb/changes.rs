use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::Endpoint;

/// TMDB refuses a changes query whose `start_date` to `end_date` range is
/// longer than this.
pub const CHANGES_MAX_DAYS: i64 = 14;

/// Which list `ChangesEndpoint` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangesKind {
    Movie,
    Tv,
}

/// `GET /movie/changes` or `GET /tv/changes`: the ids of the titles edited
/// between `start_date` and `end_date` (TMDB defaults to the last 24 hours),
/// 100 per page. A series is listed when one of its seasons or episodes
/// changed too.
#[skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
pub struct ChangesEndpoint {
    #[serde(skip)]
    pub kind: ChangesKind,
    pub start_date: Option<NaiveDate>,
    pub end_date: Option<NaiveDate>,
    pub page: Option<u32>,
}

impl Endpoint for ChangesEndpoint {
    type Output = ChangesResponse;

    fn path(&self) -> String {
        match self.kind {
            ChangesKind::Movie => "movie/changes",
            ChangesKind::Tv => "tv/changes",
        }
        .to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChangesResponse {
    #[serde(default)]
    pub results: Vec<ChangedItem>,
    #[serde(default)]
    pub page: u32,
    #[serde(default)]
    pub total_pages: u32,
    #[serde(default)]
    pub total_results: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChangedItem {
    pub id: i64,
    pub adult: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_endpoint_sends_its_dates_and_page() {
        let ep = ChangesEndpoint {
            kind: ChangesKind::Tv,
            start_date: NaiveDate::from_ymd_opt(2026, 11, 20),
            end_date: NaiveDate::from_ymd_opt(2026, 11, 30),
            page: Some(3),
        };
        assert_eq!(ep.path(), "tv/changes");
        assert_eq!(
            ep.query(),
            vec![
                ("start_date".to_string(), "2026-11-20".to_string()),
                ("end_date".to_string(), "2026-11-30".to_string()),
                ("page".to_string(), "3".to_string()),
            ]
        );
        let ep = ChangesEndpoint {
            kind: ChangesKind::Movie,
            start_date: None,
            end_date: None,
            page: None,
        };
        assert_eq!(ep.path(), "movie/changes");
        assert!(
            ep.query()
                .is_empty()
        );
    }

    #[test]
    fn changes_response_parses_tmdb_shape() {
        let r: ChangesResponse = serde_json::from_value(serde_json::json!({
            "results": [{"id": 550, "adult": false}, {"id": 13, "adult": null}],
            "page": 1,
            "total_pages": 7,
            "total_results": 650
        }))
        .unwrap();
        assert_eq!(
            r.results
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            [550, 13]
        );
        assert_eq!(r.total_pages, 7);
    }
}

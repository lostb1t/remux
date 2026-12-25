//use progenitor::generate_api;
//generate_api!("src/sdks/tmdb/openapi.yml");
//generate_api!(
//    spec = "src/sdks/tmdb/tmdb_openapi_3_0_validated.yaml",      // The OpenAPI document
//    interface = Builder
//);

use crate::Endpoint;
use serde::{Deserialize, Serialize};

pub mod changes;
pub use changes::*;
pub mod lookup;
pub use lookup::*;
pub mod movie;
pub use movie::*;
pub mod series;
pub use series::*;
pub mod translations;
pub use translations::*;

pub trait IdSetter {
    fn id(self, id: i64) -> Self;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindByIdEndpoint {
    #[serde(skip)]
    pub external_id: String,
    pub external_source: String,
}

impl Endpoint for FindByIdEndpoint {
    type Output = FindByIdResponse;

    fn path(&self) -> String {
        format!("find/{}", self.external_id)
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalIdType {
    ImdbId,
    FacebookId,
    InstagramId,
    TvdbId,
    TiktokId,
    TwitterId,
    WikidataId,
    YoutubeId,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct FindByIdResponse {
    #[serde(default)]
    pub movie_results: Vec<Movie>,
    #[serde(default)]
    pub tv_results: Vec<Series>,
    #[serde(default)]
    pub tv_episode_results: Vec<series::Episode>,
}

// pub fn get_endpoint_for_media_type(t: media::MediaType) -> tmdb::MediaEndpoint {
//     match t {
//         MediaType::Movie => tmdb::MediaEndpoint::Movie,
//         MediaType::TVShow => tmdb::MediaEndpoint::TVShow,
//     }
// }

pub fn default_append_to_response() -> Vec<String> {
    vec![
        "genres".to_string(),
        "images".to_string(),
        "external_ids".to_string(),
        "credits".to_string(),
        "release_dates".to_string(),
        "content_ratings".to_string(),
    ]
}

/// `append_to_response=translations`: the title and overview in each language
/// TMDB has them in.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Translations {
    #[serde(default)]
    pub translations: Vec<Translation>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Translation {
    #[serde(default)]
    pub iso_639_1: String,
    #[serde(default)]
    pub iso_3166_1: String,
    #[serde(default)]
    pub data: TranslationData,
}

/// Movies carry `title`, series carry `name`; either is empty when the
/// translated title equals the original.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TranslationData {
    pub title: Option<String>,
    pub name: Option<String>,
    pub overview: Option<String>,
}

impl Translations {
    /// The first non-empty overview in `language` (ISO 639-1), from the
    /// language's home country first, then any other.
    pub fn overview(&self, language: &str) -> Option<remux_utils::NonEmptyString> {
        self.in_language(language, None)
            .find_map(|t| {
                t.data
                    .overview
                    .clone()
                    .and_then(|o| remux_utils::NonEmptyString::try_new(o).ok())
            })
    }
}

/// `append_to_response=videos`: trailers, teasers, clips and the like.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Videos {
    #[serde(default)]
    pub results: Vec<Video>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Video {
    pub key: String,
    pub site: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: Option<String>,
    #[serde(default)]
    pub official: bool,
    pub iso_639_1: Option<String>,
}

impl Videos {
    /// The YouTube trailers, best first: those in `language` (an ISO 639-1
    /// code), then official ones, otherwise in TMDB's order. Teasers stand
    /// in only when there is no trailer at all.
    pub fn youtube_trailers(&self, language: Option<&str>) -> Vec<&Video> {
        let youtube = |kind: &str| {
            self.results
                .iter()
                .filter(|v| {
                    v.site == "YouTube"
                        && v.kind == kind
                        && !v
                            .key
                            .is_empty()
                })
                .collect::<Vec<_>>()
        };
        let mut trailers = youtube("Trailer");
        if trailers.is_empty() {
            trailers = youtube("Teaser");
        }
        trailers.sort_by_key(|v| {
            (
                language.is_none()
                    || v.iso_639_1
                        .as_deref()
                        != language,
                !v.official,
            )
        });
        trailers
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ImageEntry {
    pub file_path: String,
    pub iso_639_1: Option<String>,
    pub vote_average: Option<f64>,
    pub vote_count: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Images {
    #[serde(default)]
    pub logos: Vec<ImageEntry>,
    /// Posters (movies/series — vertical artwork).
    #[serde(default)]
    pub posters: Vec<ImageEntry>,
    /// Backdrops (movies/series — wide hero artwork).
    #[serde(default)]
    pub backdrops: Vec<ImageEntry>,
    /// Stills (episode-level horizontal frames). TMDB returns these when
    /// asked under `tv/{id}/season/{s}/episode/{e}/images`.
    #[serde(default)]
    pub stills: Vec<ImageEntry>,
}

impl Images {
    /// Best English logo, falling back to any language.
    pub fn best_logo(&self) -> Option<&str> {
        self.logos
            .iter()
            .filter(|e| {
                e.iso_639_1
                    .as_deref()
                    == Some("en")
            })
            .max_by(|a, b| {
                a.vote_average
                    .partial_cmp(&b.vote_average)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .or_else(|| {
                self.logos
                    .iter()
                    .next()
            })
            .map(|e| {
                e.file_path
                    .as_str()
            })
    }

    /// Best English-language backdrop (title card with text overlay).
    /// Returns None if no English-tagged backdrop exists.
    pub fn best_thumb(&self) -> Option<&str> {
        self.backdrops
            .iter()
            .filter(|e| {
                e.iso_639_1
                    .as_deref()
                    == Some("en")
            })
            .max_by(|a, b| {
                a.vote_average
                    .partial_cmp(&b.vote_average)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|e| {
                e.file_path
                    .as_str()
            })
    }
}

#[derive(
    strum_macros::Display,
    strum_macros::EnumString,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize,
    ::schemars::JsonSchema,
)]
pub enum Status {
    #[serde(rename = "Rumored")]
    Rumored,
    #[serde(rename = "Planned")]
    Planned,
    #[serde(rename = "In Production")]
    InProduction,
    #[serde(rename = "Post Production")]
    PostProduction,
    #[serde(rename = "Released")]
    Released,
    #[serde(rename = "Canceled")]
    Canceled,
    #[serde(rename = "Pilot")]
    Pilot,
    #[serde(rename = "Returning Series")]
    ReturningSeries,
    #[serde(rename = "Ended")]
    Ended,
}
//use serde::{Serialize, Deserialize};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Creator {
    pub id: u64,
    pub credit_id: String,
    pub name: String,
    pub original_name: String,
    pub gender: Option<u8>,
    pub profile_path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CastMember {
    pub id: i64,
    pub name: String,
    pub character: Option<String>,
    pub profile_path: Option<String>,
    pub order: i32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CrewMember {
    pub id: i64,
    pub name: String,
    pub job: String,
    pub department: String,
    pub profile_path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Credits {
    pub cast: Vec<CastMember>,
    pub crew: Vec<CrewMember>,
}

/// `append_to_response=aggregate_credits` on a series: everyone who was
/// in any episode, not only the latest season's cast that `credits` has.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AggregateCredits {
    #[serde(default)]
    pub cast: Vec<AggregateCastMember>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AggregateCastMember {
    pub id: i64,
    pub name: String,
    pub profile_path: Option<String>,
    #[serde(default)]
    pub roles: Vec<AggregateRole>,
    #[serde(default)]
    pub total_episode_count: i64,
    #[serde(default)]
    pub order: i32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AggregateRole {
    pub character: Option<String>,
    #[serde(default)]
    pub episode_count: i64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ExternalIds {
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Genre {
    pub id: u64,
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Network {
    pub id: u64,
    pub logo_path: Option<String>,
    pub name: String,
    pub origin_country: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProductionCompany {
    pub id: u64,
    pub logo_path: Option<String>,
    pub name: String,
    pub origin_country: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProductionCountry {
    pub iso_3166_1: String,
    pub name: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct SpokenLanguage {
    pub english_name: String,
    pub iso_639_1: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct PaginatedResponse<T> {
    pub page: u32,
    pub results: Vec<T>,
    pub total_pages: u32,
    pub total_results: u32,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DiscoverQuery {
    // Common parameters
    pub language: Option<String>,
    pub sort_by: Option<String>,
    pub page: Option<u32>,
    pub timezone: Option<String>,
    pub include_null_first_air_dates: Option<bool>,
    pub with_watch_providers: Option<String>,
    pub watch_region: Option<String>,
    pub with_genres: Option<String>,
    pub with_keywords: Option<String>,
    #[serde(rename = "with_runtime.gte")]
    pub with_runtime_gte: Option<u32>,
    #[serde(rename = "with_runtime.lte")]
    pub with_runtime_lte: Option<u32>,
    pub with_original_language: Option<String>,
    pub without_genres: Option<String>,
    pub with_watch_monetization_types: Option<String>,
    pub without_keywords: Option<String>,
    pub with_status: Option<String>,
    pub with_type: Option<String>,
    pub with_networks: Option<String>,
    pub with_companies: Option<String>,
    pub with_people: Option<String>,
    pub with_origin_country: Option<String>,
    #[serde(rename = "vote_count.gte")]
    pub vote_count_gte: Option<u32>,
    #[serde(rename = "vote_count.lte")]
    pub vote_count_lte: Option<u32>,
    #[serde(rename = "vote_average.gte")]
    pub vote_average_gte: Option<f32>,

    // Movie-specific parameters
    pub region: Option<String>,
    pub certification_country: Option<String>,
    pub certification: Option<String>,
    pub certification_lte: Option<String>,
    pub certification_gte: Option<String>,
    pub include_adult: Option<bool>,
    pub include_video: Option<bool>,
    pub primary_release_year: Option<u32>,
    #[serde(rename = "primary_release_date.gte")]
    pub primary_release_date_gte: Option<String>,
    #[serde(rename = "primary_release_date.lte")]
    pub primary_release_date_lte: Option<String>,
    #[serde(rename = "release_date.gte")]
    pub release_date_gte: Option<String>,
    #[serde(rename = "release_date.lte")]
    pub release_date_lte: Option<String>,
    pub with_release_type: Option<String>,
    pub year: Option<u32>,

    // TV-specific parameters
    pub first_air_date_year: Option<u32>,
    #[serde(rename = "first_air_date.gte")]
    pub first_air_date_gte: Option<String>,
    #[serde(rename = "first_air_date.lte")]
    pub first_air_date_lte: Option<String>,
    #[serde(rename = "air_date.gte")]
    pub air_date_gte: Option<String>,
    #[serde(rename = "air_date.lte")]
    pub air_date_lte: Option<String>,
    pub screened_theatrically: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    PopularityAsc,
    PopularityDesc,
    ReleaseDateAsc,
    ReleaseDateDesc,
    RevenueAsc,
    RevenueDesc,
    PrimaryReleaseDateAsc,
    PrimaryReleaseDateDesc,
    VoteAverageAsc,
    VoteAverageDesc,
    VoteCountAsc,
    VoteCountDesc,
    OriginalTitleAsc,
    OriginalTitleDesc,
    TitleAsc,
    TitleDesc,
}

/// TMDB person search result entry.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PersonResult {
    pub id: i64,
    pub name: String,
    pub profile_path: Option<String>,
    pub known_for_department: Option<String>,
    pub popularity: Option<f64>,
}

/// `GET /search/person?query=…`
#[derive(Debug, Clone, Serialize)]
pub struct PersonSearchEndpoint {
    pub query: String,
}

impl Endpoint for PersonSearchEndpoint {
    type Output = PaginatedResponse<PersonResult>;

    fn path(&self) -> String {
        "search/person".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// TMDB person details response.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PersonDetails {
    pub id: i64,
    pub name: String,
    pub biography: Option<String>,
    pub birthday: Option<String>,
    pub place_of_birth: Option<String>,
    pub imdb_id: Option<String>,
    pub profile_path: Option<String>,
}

/// `GET /person/{person_id}`
#[derive(Debug, Clone, Serialize)]
pub struct PersonDetailsEndpoint {
    pub person_id: i64,
}

impl Endpoint for PersonDetailsEndpoint {
    type Output = PersonDetails;

    fn path(&self) -> String {
        format!("person/{}", self.person_id)
    }
}

/// Whether a person credit is a movie or a TV show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CreditMediaType {
    Movie,
    Tv,
    #[serde(other)]
    Other,
}

/// One title in a person's `combined_credits`, as cast or crew. Movies carry
/// `title`/`release_date`, TV shows `name`/`first_air_date`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PersonCredit {
    pub id: i64,
    pub media_type: CreditMediaType,
    pub title: Option<String>,
    pub name: Option<String>,
    #[serde(default, deserialize_with = "crate::deserialize_option_naive_date")]
    pub release_date: Option<chrono::NaiveDate>,
    #[serde(default, deserialize_with = "crate::deserialize_option_naive_date")]
    pub first_air_date: Option<chrono::NaiveDate>,
    pub poster_path: Option<String>,
    pub popularity: Option<f64>,
    #[serde(default)]
    pub genre_ids: Vec<i64>,
    #[serde(default)]
    pub adult: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PersonCombinedCredits {
    #[serde(default)]
    pub cast: Vec<PersonCredit>,
    #[serde(default)]
    pub crew: Vec<PersonCredit>,
}

/// `GET /person/{person_id}/combined_credits`, titles in `language` when set.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
pub struct PersonCombinedCreditsEndpoint {
    #[serde(skip)]
    pub person_id: i64,
    pub language: Option<String>,
}

impl Endpoint for PersonCombinedCreditsEndpoint {
    type Output = PersonCombinedCredits;

    fn path(&self) -> String {
        format!("person/{}/combined_credits", self.person_id)
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// `GET /discover/movie`
#[derive(Debug, Clone)]
pub struct DiscoverMovieEndpoint {
    pub query: DiscoverQuery,
}

impl Endpoint for DiscoverMovieEndpoint {
    type Output = PaginatedResponse<movie::MovieSearchResult>;

    fn path(&self) -> String {
        "discover/movie".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        &self.query
    }
}

/// `GET /discover/tv`
#[derive(Debug, Clone)]
pub struct DiscoverTvEndpoint {
    pub query: DiscoverQuery,
}

impl Endpoint for DiscoverTvEndpoint {
    type Output = PaginatedResponse<series::SeriesSearchResult>;

    fn path(&self) -> String {
        "discover/tv".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        &self.query
    }
}

/// Time window for TMDB trending endpoints.
#[derive(Debug, Clone, Copy)]
pub enum TrendingWindow {
    Day,
    Week,
}

impl TrendingWindow {
    fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
        }
    }
}

/// `GET /trending/movie/{window}`
#[derive(Debug, Clone)]
pub struct TrendingMovieEndpoint {
    pub window: TrendingWindow,
    pub page: Option<u32>,
}

impl Endpoint for TrendingMovieEndpoint {
    type Output = PaginatedResponse<movie::MovieSearchResult>;

    fn path(&self) -> String {
        format!(
            "trending/movie/{}",
            self.window
                .as_str()
        )
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        [(
            "page",
            self.page
                .map(|p| p.to_string()),
        )]
    }
}

/// `GET /trending/tv/{window}`
#[derive(Debug, Clone)]
pub struct TrendingTvEndpoint {
    pub window: TrendingWindow,
    pub page: Option<u32>,
}

impl Endpoint for TrendingTvEndpoint {
    type Output = PaginatedResponse<series::SeriesSearchResult>;

    fn path(&self) -> String {
        format!(
            "trending/tv/{}",
            self.window
                .as_str()
        )
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        [(
            "page",
            self.page
                .map(|p| p.to_string()),
        )]
    }
}

/// A single streaming/rental/purchase provider entry.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct WatchProvider {
    pub provider_id: i64,
    pub provider_name: String,
    pub logo_path: Option<String>,
}

/// Per-country availability from `/watch/providers`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct WatchProviderCountry {
    #[serde(default)]
    pub flatrate: Vec<WatchProvider>,
    #[serde(default)]
    pub rent: Vec<WatchProvider>,
    #[serde(default)]
    pub buy: Vec<WatchProvider>,
}

/// Response for `/movie/{id}/watch/providers` and `/tv/{id}/watch/providers`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct WatchProvidersResponse {
    pub id: i64,
    /// Keys are ISO 3166-1 alpha-2 country codes.
    #[serde(default)]
    pub results: std::collections::HashMap<String, WatchProviderCountry>,
}

/// `GET /movie/{movie_id}/watch/providers`
#[derive(Debug, Clone, Serialize)]
pub struct MovieWatchProvidersEndpoint {
    #[serde(skip)]
    pub movie_id: i64,
}

impl Endpoint for MovieWatchProvidersEndpoint {
    type Output = WatchProvidersResponse;

    fn path(&self) -> String {
        format!("movie/{}/watch/providers", self.movie_id)
    }
}

/// `GET /tv/{series_id}/watch/providers`
#[derive(Debug, Clone, Serialize)]
pub struct TvWatchProvidersEndpoint {
    #[serde(skip)]
    pub series_id: i64,
}

impl Endpoint for TvWatchProvidersEndpoint {
    type Output = WatchProvidersResponse;

    fn path(&self) -> String {
        format!("tv/{}/watch/providers", self.series_id)
    }
}

/// Response for `GET /watch/providers/movie` and `GET /watch/providers/tv`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AllWatchProvidersResponse {
    #[serde(default)]
    pub results: Vec<WatchProvider>,
}

/// `GET /watch/providers/movie` — list all streaming providers for movies.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AllMovieWatchProvidersEndpoint {
    pub language: Option<String>,
    pub watch_region: Option<String>,
}

impl Endpoint for AllMovieWatchProvidersEndpoint {
    type Output = AllWatchProvidersResponse;

    fn path(&self) -> String {
        "watch/providers/movie".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

//https://files.tmdb.org/p/exports/movie_ids_05_15_2024.json.gz

#[cfg(test)]
mod tests {
    use super::*;

    /// TMDB names its range filters with a dot (`first_air_date.gte`); the
    /// unset filters are left out of the query.
    #[test]
    fn discover_query_uses_tmdb_range_parameter_names() {
        let endpoint = DiscoverTvEndpoint {
            query: DiscoverQuery {
                first_air_date_gte: Some("2025-12-01".into()),
                primary_release_date_lte: Some("2026-01-01".into()),
                with_runtime_gte: Some(20),
                with_people: Some("287".into()),
                vote_count_gte: Some(50),
                vote_count_lte: Some(800),
                ..Default::default()
            },
        };
        let mut query = endpoint.query();
        query.sort();
        assert_eq!(
            query,
            [
                ("first_air_date.gte", "2025-12-01"),
                ("primary_release_date.lte", "2026-01-01"),
                ("vote_count.gte", "50"),
                ("vote_count.lte", "800"),
                ("with_people", "287"),
                ("with_runtime.gte", "20"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    #[test]
    fn youtube_trailers_put_the_language_and_official_ones_first() {
        let videos: Videos = serde_json::from_value(serde_json::json!({"results": [
            {"key": "clip", "site": "YouTube", "type": "Clip", "official": true, "iso_639_1": "de"},
            {"key": "vimeo", "site": "Vimeo", "type": "Trailer", "official": true, "iso_639_1": "de"},
            {"key": "fan", "site": "YouTube", "type": "Trailer", "official": false, "iso_639_1": "en"},
            {"key": "en", "site": "YouTube", "type": "Trailer", "official": true, "iso_639_1": "en"},
            {"key": "de", "site": "YouTube", "type": "Trailer", "official": false, "iso_639_1": "de"},
            {"key": "teaser", "site": "YouTube", "type": "Teaser", "official": true, "iso_639_1": "de"}
        ]}))
        .unwrap();
        let keys = |language| {
            videos
                .youtube_trailers(language)
                .into_iter()
                .map(|v| {
                    v.key
                        .as_str()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(Some("de")), ["de", "en", "fan"]);
        assert_eq!(keys(None), ["en", "fan", "de"]);
    }

    #[test]
    fn teasers_stand_in_when_there_is_no_trailer() {
        let videos: Videos = serde_json::from_value(serde_json::json!({"results": [
            {"key": "teaser", "site": "YouTube", "type": "Teaser", "official": true}
        ]}))
        .unwrap();
        assert_eq!(videos.youtube_trailers(None)[0].key, "teaser");
    }
}

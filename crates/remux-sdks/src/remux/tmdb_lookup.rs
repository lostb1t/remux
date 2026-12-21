//! Admin lookups the dashboard's discover catalog editor uses to pick TMDB
//! ids by name.

use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::Endpoint;

/// A TMDB id and the name shown for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TmdbNamedId {
    pub id: i64,
    pub name: String,
}

/// Things a discover filter refers to by TMDB id.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[derive(::schemars::JsonSchema)]
pub enum TmdbEntity {
    Keyword,
    Company,
    /// No TMDB search, only lookup by id.
    Network,
    Person,
}

/// The media kind of a discover catalog.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[derive(::schemars::JsonSchema)]
pub enum TmdbMedia {
    Movie,
    Series,
}

/// `GET /remux/tmdb/search?kind=keyword&query=…`: the first page of TMDB
/// matches.
#[derive(::schemars::JsonSchema, Debug, Clone, Serialize, Deserialize)]
pub struct SearchTmdb {
    pub kind: TmdbEntity,
    pub query: String,
}

impl Endpoint for SearchTmdb {
    type Output = Vec<TmdbNamedId>;

    fn path(&self) -> String {
        "/remux/tmdb/search".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// `GET /remux/tmdb/names?kind=network&ids=213,49`: the names of these ids,
/// unknown ids left out. At most [`GetTmdbNames::MAX_IDS`] ids are looked up.
#[derive(::schemars::JsonSchema, Debug, Clone, Serialize, Deserialize)]
pub struct GetTmdbNames {
    pub kind: TmdbEntity,
    /// Comma separated ids.
    pub ids: String,
}

impl GetTmdbNames {
    pub const MAX_IDS: usize = 50;
}

impl Endpoint for GetTmdbNames {
    type Output = Vec<TmdbNamedId>;

    fn path(&self) -> String {
        "/remux/tmdb/names".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// `GET /remux/tmdb/genres?media=movie`
#[derive(::schemars::JsonSchema, Debug, Clone, Serialize, Deserialize)]
pub struct GetTmdbGenres {
    pub media: TmdbMedia,
}

impl Endpoint for GetTmdbGenres {
    type Output = Vec<TmdbNamedId>;

    fn path(&self) -> String {
        "/remux/tmdb/genres".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// `GET /remux/tmdb/watchproviders?media=series&watch_region=MX`; every
/// region's providers when `watch_region` is unset.
#[skip_serializing_none]
#[derive(::schemars::JsonSchema, Debug, Clone, Serialize, Deserialize)]
pub struct GetTmdbWatchProviders {
    pub media: TmdbMedia,
    pub watch_region: Option<String>,
}

impl Endpoint for GetTmdbWatchProviders {
    type Output = Vec<TmdbNamedId>;

    fn path(&self) -> String {
        "/remux/tmdb/watchproviders".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

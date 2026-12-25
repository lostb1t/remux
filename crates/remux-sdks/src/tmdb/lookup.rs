//! Lookups that turn a name into the TMDB id a discover filter takes, and
//! back.

use super::{AllWatchProvidersResponse, PaginatedResponse};
use crate::Endpoint;
use serde::{Deserialize, Serialize};

/// A keyword, company, network or person as an id and its name.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct NamedEntity {
    pub id: i64,
    pub name: String,
}

/// `GET /search/keyword?query=…`
#[derive(Debug, Clone, Serialize)]
pub struct KeywordSearchEndpoint {
    pub query: String,
}

impl Endpoint for KeywordSearchEndpoint {
    type Output = PaginatedResponse<NamedEntity>;

    fn path(&self) -> String {
        "search/keyword".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// `GET /search/company?query=…`
#[derive(Debug, Clone, Serialize)]
pub struct CompanySearchEndpoint {
    pub query: String,
}

impl Endpoint for CompanySearchEndpoint {
    type Output = PaginatedResponse<NamedEntity>;

    fn path(&self) -> String {
        "search/company".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// `GET /keyword/{id}`
#[derive(Debug, Clone, Serialize)]
pub struct KeywordEndpoint {
    #[serde(skip)]
    pub id: i64,
}

impl Endpoint for KeywordEndpoint {
    type Output = NamedEntity;

    fn path(&self) -> String {
        format!("keyword/{}", self.id)
    }
}

/// `GET /company/{id}`
#[derive(Debug, Clone, Serialize)]
pub struct CompanyEndpoint {
    #[serde(skip)]
    pub id: i64,
}

impl Endpoint for CompanyEndpoint {
    type Output = NamedEntity;

    fn path(&self) -> String {
        format!("company/{}", self.id)
    }
}

/// `GET /network/{id}`; TMDB has no network search.
#[derive(Debug, Clone, Serialize)]
pub struct NetworkEndpoint {
    #[serde(skip)]
    pub id: i64,
}

impl Endpoint for NetworkEndpoint {
    type Output = NamedEntity;

    fn path(&self) -> String {
        format!("network/{}", self.id)
    }
}

/// `GET /person/{id}`, the name only.
#[derive(Debug, Clone, Serialize)]
pub struct PersonNameEndpoint {
    #[serde(skip)]
    pub id: i64,
}

impl Endpoint for PersonNameEndpoint {
    type Output = NamedEntity;

    fn path(&self) -> String {
        format!("person/{}", self.id)
    }
}

/// `GET /watch/providers/tv` — list all streaming providers for series.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AllTvWatchProvidersEndpoint {
    pub language: Option<String>,
    pub watch_region: Option<String>,
}

impl Endpoint for AllTvWatchProvidersEndpoint {
    type Output = AllWatchProvidersResponse;

    fn path(&self) -> String {
        "watch/providers/tv".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

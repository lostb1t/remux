//! OpenAPI 3.0 document generated from the routes registered through the
//! `remux-macros` attributes (`#[get]`, `#[post]`, `#[route]`, ...).
//!
//! Every route is recorded at compile time as a [`RouteDoc`], so the spec
//! always lists exactly the routes the server serves. Request and response
//! schemas are not derived yet: most handlers return `impl IntoResponse`, so
//! the shape is not visible to the macro. Operations therefore describe the
//! method, path, path parameters, the presence of a JSON body and the
//! handler's doc comment.

use axum::{Json, http::header};
use remux_macros::get;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// Produces the schema of a request or response type.
///
/// Returns `None` when the type does not implement `JsonSchema` yet; the
/// operation is then documented without a schema.
pub type SchemaFn = fn(&mut schemars::SchemaGenerator) -> Option<schemars::Schema>;

/// Autoref specialisation used by the route macros: types that derive
/// `JsonSchema` get a real schema, all others fall back to `None`, so
/// schemas can be added type by type without breaking the build.
#[doc(hidden)]
pub mod probe {
    use schemars::{JsonSchema, Schema, SchemaGenerator};
    use std::marker::PhantomData;

    pub struct Probe<T>(pub PhantomData<T>);

    pub trait SchemaPresent {
        fn schema(&self, g: &mut SchemaGenerator) -> Option<Schema>;
    }
    impl<T: JsonSchema> SchemaPresent for Probe<T> {
        fn schema(&self, g: &mut SchemaGenerator) -> Option<Schema> {
            Some(g.subschema_for::<T>())
        }
    }

    pub trait SchemaMissing {
        fn schema(&self, g: &mut SchemaGenerator) -> Option<Schema>;
    }
    impl<T> SchemaMissing for &Probe<T> {
        fn schema(&self, _: &mut SchemaGenerator) -> Option<Schema> {
            None
        }
    }
}

/// Compile-time description of one route, submitted by the route macros.
pub struct RouteDoc {
    pub methods: &'static [&'static str],
    pub path: &'static str,
    pub handler: &'static str,
    pub module: &'static str,
    pub docs: &'static str,
    pub json_body: bool,
    /// Schema of the `Json<T>` request body, when `T` is visible to the macro.
    pub body_schema: Option<SchemaFn>,
    /// Schema of an explicit `Json<T>` response.
    pub response_schema: Option<SchemaFn>,
}

inventory::collect!(RouteDoc);

/// Convert an axum path (`/items/{id}`, `/files/{*rest}`) to an OpenAPI path
/// template and return its parameter names.
fn template(path: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(path.len());
    let mut params = Vec::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            break;
        };
        let name = rest[start + 1..start + end].trim_start_matches('*');
        out.push('{');
        out.push_str(name);
        out.push('}');
        params.push(name.to_string());
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    (out, params)
}

/// Tag an operation by the API module that defines it (`api::items` -> `items`).
fn tag(module: &str) -> &str {
    module
        .rsplit("::")
        .next()
        .unwrap_or(module)
}

pub fn build_spec(version: &str) -> Value {
    let mut docs: Vec<&RouteDoc> = inventory::iter::<RouteDoc>
        .into_iter()
        .collect();
    docs.sort_by_key(|d| (d.path, d.handler));

    let mut generator = schemars::generate::SchemaSettings::openapi3().into_generator();
    let mut paths: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for doc in docs {
        let (path, params) = template(doc.path);
        let item = paths
            .entry(path)
            .or_default();
        for method in doc.methods {
            let method = method.to_ascii_lowercase();
            let summary = doc
                .docs
                .lines()
                .next()
                .unwrap_or_default();
            let mut op = json!({
                "operationId": if doc.methods.len() > 1 {
                    format!("{}_{}", doc.handler, method)
                } else {
                    doc.handler.to_string()
                },
                "tags": [tag(doc.module)],
                "parameters": params.iter().map(|p| json!({
                    "name": p, "in": "path", "required": true,
                    "schema": { "type": "string" },
                })).collect::<Vec<_>>(),
                "responses": { "default": { "description": "Response" } },
            });
            if let Some(schema) = doc
                .response_schema
                .and_then(|f| f(&mut generator))
            {
                op["responses"] = json!({ "200": {
                    "description": "Success",
                    "content": { "application/json": { "schema": schema } },
                } });
            }
            if !summary.is_empty() {
                op["summary"] = json!(summary);
                op["description"] = json!(doc.docs);
            }
            if doc.json_body && method != "get" {
                let schema = match doc
                    .body_schema
                    .and_then(|f| f(&mut generator))
                {
                    Some(schema) => json!(schema),
                    None => json!({ "type": "object" }),
                };
                op["requestBody"] = json!({
                    "content": { "application/json": { "schema": schema } },
                });
            }
            item.insert(method, op);
        }
    }

    json!({
        "openapi": "3.0.3",
        "info": {
            "title": "Remux API",
            "description": "Jellyfin-compatible API plus Remux extensions.",
            "version": version,
        },
        "paths": paths,
        "components": {
            "schemas": generator.take_definitions(true),
            "securitySchemes": {
                "MediaBrowser": {
                    "type": "apiKey", "in": "header", "name": "Authorization",
                    "description": "`MediaBrowser Token=\"<token>\", ...` (also accepted as X-Emby-Token or the api_key query parameter).",
                },
            },
        },
        "security": [{ "MediaBrowser": [] }],
    })
}

/// The generated OpenAPI document.
#[get("/openapi.json")]
pub async fn openapi_json() -> impl axum::response::IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/json")],
        Json(build_spec(env!("CARGO_PKG_VERSION"))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_axum_paths() {
        assert_eq!(
            template("/items/{id}/files/{*rest}"),
            (
                "/items/{id}/files/{rest}".into(),
                vec!["id".into(), "rest".into()]
            )
        );
        assert_eq!(template("/system/info"), ("/system/info".into(), vec![]));
    }

    #[test]
    fn typed_json_responses_get_schemas() {
        let spec = build_spec("test");
        let op = &spec["paths"]["/remux/watch-providers"]["get"];
        assert!(
            op["responses"]["200"]["content"]["application/json"]["schema"].is_object()
        );
        assert!(spec["components"]["schemas"]["StreamProvider"].is_object());
        // Untyped handlers keep the generic response.
        assert!(
            spec["paths"]["/system/info/public"]["get"]["responses"]["default"]
                .is_object()
        );
    }

    #[test]
    fn spec_lists_registered_routes() {
        let spec = build_spec("test");
        assert!(spec["paths"]["/openapi.json"]["get"].is_object());
        assert!(
            spec["paths"]
                .as_object()
                .unwrap()
                .len()
                > 100
        );
    }
}

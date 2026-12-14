//! OpenAPI 3.0 document generated from the routes registered through the
//! `remux-macros` attributes (`#[get]`, `#[post]`, `#[route]`, ...).
//!
//! Every route is recorded at compile time as a [`RouteDoc`], so the spec
//! always lists exactly the routes the server serves. Request and response
//! schemas are not derived yet: most handlers return `impl IntoResponse`, so
//! the shape is not visible to the macro. Operations therefore describe the
//! method, path, path parameters, the presence of a JSON body and the
//! handler's doc comment.

use axum::http::header;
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
    /// Explicit operation summary from `summary = ".."`; empty when not set.
    pub summary: &'static str,
    pub json_body: bool,
    /// Schema of the `Json<T>` request body, when `T` is visible to the macro.
    pub body_schema: Option<SchemaFn>,
    /// Schema of an explicit `Json<T>` response.
    pub response_schema: Option<SchemaFn>,
    /// Schema of the `Query<T>` extractor; its properties become query parameters.
    pub query_schema: Option<SchemaFn>,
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

/// OpenAPI 3.0 has no boolean schemas, but schemars emits `true` for "any
/// value" (e.g. `serde_json::Value`). Rewrite them as `{}` / `{"not": {}}`.
fn fix_boolean_schemas(v: &mut Value) {
    fn schema(v: &mut Value) {
        match v {
            Value::Bool(true) => *v = json!({}),
            Value::Bool(false) => *v = json!({ "not": {} }),
            other => fix_boolean_schemas(other),
        }
    }
    match v {
        Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                match key.as_str() {
                    "schema" | "items" => schema(val),
                    "allOf" | "anyOf" | "oneOf" => {
                        if let Value::Array(items) = val {
                            items
                                .iter_mut()
                                .for_each(schema);
                        }
                    }
                    "properties" | "schemas" => {
                        if let Value::Object(props) = val {
                            props
                                .values_mut()
                                .for_each(schema);
                        }
                    }
                    _ => fix_boolean_schemas(val),
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(fix_boolean_schemas),
        _ => {}
    }
}

/// `include_item_types` / `IncludeItemTypes` -> `includeItemTypes`. Query structs accept every
/// casing, and camelCase is what Jellyfin documents.
fn camel_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = false;
    let mut chars = name.chars();
    if let Some(first) = chars.next() {
        out.push(first.to_ascii_lowercase());
    }
    for c in chars {
        if c == '_' {
            upper = true;
        } else if upper {
            out.push(c.to_ascii_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// Turn the properties of a `Query<T>` struct schema into `in: query`
/// parameters, carrying over each property's schema and required flag.
fn query_parameters(
    schema: &schemars::Schema,
    definitions: &Map<String, Value>,
) -> Vec<Value> {
    let mut schema = schema.as_value();
    if let Some(name) = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| {
            r.rsplit('/')
                .next()
        })
        && let Some(def) = definitions.get(name)
    {
        schema = def;
    }
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| {
            r.iter()
                .filter_map(Value::as_str)
                .collect()
        })
        .unwrap_or_default();
    let Some(props) = schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    props
        .iter()
        .map(|(name, prop)| {
            json!({
                "name": camel_case(name),
                "in": "query",
                "required": required.contains(&name.as_str()),
                "schema": prop,
            })
        })
        .collect()
}

/// The document is built once on first request: the route table is fixed at
/// compile time.
static SPEC_JSON: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    serde_json::to_string(&build_spec(env!("CARGO_PKG_VERSION")))
        .expect("OpenAPI document serialises")
});

/// schemars emits JSON Schema 2020-12 nullability (`"type": ["x", "null"]`,
/// `anyOf: [.., {"type": "null"}]`) for schemas it did not run its OpenAPI
/// transforms over (query parameters read from the raw definitions). Rewrite
/// those into the OpenAPI 3.0 form `nullable: true`.
fn normalize_nullable(v: &mut Value) {
    match v {
        Value::Object(map) => {
            if let Some(Value::Array(types)) = map
                .get("type")
                .cloned()
            {
                let non_null: Vec<Value> = types
                    .iter()
                    .filter(|t| *t != "null")
                    .cloned()
                    .collect();
                if non_null.len() != types.len() {
                    map.insert("nullable".into(), json!(true));
                }
                match non_null.as_slice() {
                    [one] => {
                        map.insert("type".into(), one.clone());
                    }
                    _ => {
                        map.remove("type");
                    }
                }
            }
            if let Some(Value::Array(any)) = map
                .get("anyOf")
                .cloned()
            {
                let non_null: Vec<Value> = any
                    .iter()
                    .filter(|s| s.get("type") != Some(&json!("null")))
                    .cloned()
                    .collect();
                if non_null.len() != any.len() {
                    map.remove("anyOf");
                    map.insert("nullable".into(), json!(true));
                    match non_null.as_slice() {
                        [one] => {
                            if let Value::Object(one) = one {
                                for (k, val) in one {
                                    map.insert(k.clone(), val.clone());
                                }
                            }
                            if map.contains_key("$ref") {
                                let r = map
                                    .remove("$ref")
                                    .unwrap();
                                map.insert("allOf".into(), json!([{ "$ref": r }]));
                            }
                        }
                        _ => {
                            map.insert("anyOf".into(), Value::Array(non_null));
                        }
                    }
                }
            }
            // Remux serialises UUIDs without dashes, which is not RFC 4122, so
            // a nil-UUID default would fail `format: uuid` validation.
            if map.get("format") == Some(&json!("uuid")) {
                map.remove("default");
            }
            map.values_mut()
                .for_each(normalize_nullable);
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(normalize_nullable),
        _ => {}
    }
}

pub fn build_spec(version: &str) -> Value {
    let mut docs: Vec<&RouteDoc> = inventory::iter::<RouteDoc>
        .into_iter()
        .collect();
    docs.sort_by_key(|d| (d.path, d.handler));

    let mut generator = schemars::generate::SchemaSettings::openapi3().into_generator();
    let mut operation_ids = std::collections::HashSet::new();
    let mut paths: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for doc in docs {
        let (path, params) = template(doc.path);
        let item = paths
            .entry(path.clone())
            .or_default();
        for method in doc.methods {
            let method = method.to_ascii_lowercase();
            // A handler registered on several paths or methods would repeat
            // its name; operationId must be unique across the document.
            let mut operation_id = if doc
                .methods
                .len()
                > 1
            {
                format!("{}_{}", doc.handler, method)
            } else {
                doc.handler
                    .to_string()
            };
            if !operation_ids.insert(operation_id.clone()) {
                let suffix: String = path
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .collect();
                operation_id = format!("{operation_id}{suffix}");
                operation_ids.insert(operation_id.clone());
            }
            let mut op = json!({
                "operationId": operation_id,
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
            if !doc
                .summary
                .is_empty()
            {
                op["summary"] = json!(doc.summary);
            }
            if let Some(schema) = doc
                .query_schema
                .and_then(|f| f(&mut generator))
            {
                let query = query_parameters(&schema, generator.definitions());
                op["parameters"]
                    .as_array_mut()
                    .expect("parameters is an array")
                    .extend(query);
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

    let mut spec = json!({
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
    });
    fix_boolean_schemas(&mut spec);
    normalize_nullable(&mut spec);
    spec
}

/// The generated OpenAPI document.
#[get("/api-docs/openapi.json")]
pub async fn openapi_json() -> impl axum::response::IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/json")],
        SPEC_JSON.as_str(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `OPENAPI_DUMP=/tmp/openapi.json cargo test -p remux-server --lib dump_spec`
    /// writes the spec to disk so it can be fed to an external validator.
    #[test]
    fn dump_spec() {
        if let Ok(path) = std::env::var("OPENAPI_DUMP") {
            std::fs::write(
                path,
                serde_json::to_vec_pretty(&build_spec("test")).unwrap(),
            )
            .unwrap();
        }
    }

    #[test]
    fn boolean_schemas_are_rewritten() {
        let mut v = json!({ "a": { "schema": true, "properties": { "x": true, "y": { "type": "string" } } } });
        fix_boolean_schemas(&mut v);
        assert_eq!(v["a"]["schema"], json!({}));
        assert_eq!(v["a"]["properties"]["x"], json!({}));
        assert_eq!(v["a"]["properties"]["y"]["type"], "string");
    }

    #[test]
    fn operation_ids_are_unique() {
        let spec = build_spec("test");
        let mut seen = std::collections::HashSet::new();
        for item in spec["paths"]
            .as_object()
            .unwrap()
            .values()
        {
            for op in item
                .as_object()
                .unwrap()
                .values()
            {
                let id = op["operationId"]
                    .as_str()
                    .unwrap();
                assert!(seen.insert(id.to_string()), "duplicate operationId {id}");
            }
        }
    }

    #[test]
    fn query_structs_become_query_parameters() {
        let spec = build_spec("test");
        let params = spec["paths"]["/items"]["get"]["parameters"]
            .as_array()
            .unwrap();
        let names: Vec<&str> = params
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert!(names.contains(&"includeItemTypes"), "{names:?}");
        assert!(
            params
                .iter()
                .all(|p| p["in"] == "query")
        );
    }

    #[test]
    fn core_endpoints_have_response_hints() {
        let spec = build_spec("test");
        for (path, method) in [
            ("/items", "get"),
            ("/items/{id}", "get"),
            ("/userviews", "get"),
            ("/sessions", "get"),
            ("/system/info", "get"),
            ("/items/{id}/playbackinfo", "post"),
        ] {
            let op = &spec["paths"][path][method];
            assert!(
                op["responses"]["200"]["content"]["application/json"]["schema"]
                    .is_object(),
                "{method} {path} has no response schema"
            );
        }
    }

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
            spec["paths"]["/sessions/logout"]["post"]["responses"]["default"]
                .is_object()
        );
    }

    #[test]
    fn spec_lists_registered_routes() {
        let spec = build_spec("test");
        assert!(spec["paths"]["/api-docs/openapi.json"]["get"].is_object());
        assert!(
            spec["paths"]
                .as_object()
                .unwrap()
                .len()
                > 100
        );
    }
}

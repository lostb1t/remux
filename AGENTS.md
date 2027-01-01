# remux-server

Jellyfin-compatible media server written in Rust.

## Crates

| Crate | Purpose |
|---|---|
| `remux-server` | Core library and server binary. Contains all API handlers, DB layer, services, transcoding, and the axum router. |
| `remux-desktop` | macOS/Windows system-tray app. Embeds the server and launches it in a background thread, opens a browser window to the admin UI. |
| `remux-dashboard` | Dioxus (WASM) frontend for the admin dashboard, served by the server at `/admin`. |
| `remux-macros` | Proc-macros for axum route auto-registration (`#[get]`, `#[post]`, etc.) via `inventory`. |
| `remux-sdks` | Typed API clients for third-party services: Stremio, IntroDB, and a partial TMDB client. |
| `remux-utils` | Shared utilities: an in-memory `Store` (LRU cache), the `retry!` macro, and UUID helpers. |

## Architecture

- **State**: `AppState` → `AppContext` → `Config`. Handlers receive `State(state): State<AppState>` and access config via `state.ctx.config`.
- **Database**: SQLite via SQLx. Connection string lives in `Config.database_url`.

In general use Parse, don't Validate and Type-Driven Design in Rust.

## Configuration

All operator-configurable settings must be fields on `Config` (in `crates/remux-server/src/lib.rs`), loaded via the `config` crate from a config file and environment variables. Do **not** read runtime settings with bare `std::env::var` — add a field to `Config` instead so it participates in the full config system (file, env var, serde default, serialize for logging).

Exceptions: bootstrapping env vars that must be read before `Config` is loaded (`CONFIG`, `FFMPEG_PATH`, `FFPROBE_PATH`) stay as direct `std::env::var` reads.

If a field's default depends on another field (e.g. `database_url` derived from `data_dir`), use `Option<String>` for the derived field and implement `Config::resolve()` to fill it in post-deserialization. Call `.resolve()` in `main.rs` immediately after loading.

## Git workflow

Always run `cargo fmt` on every crate you touched before committing. CI enforces formatting and will fail the build if it's skipped.

When the user says "commit and close issue", include `(fixes #N)` in the commit subject line to auto-close the issue via GitHub. Example: `feat: allow JS injection on branding page (fixes #190)`.

## Coding conventions

- Prefer `strum`-derived enums over raw strings for any value that has a fixed set of variants (media kinds, image types, codec names, etc.). Use `#[derive(EnumString, Display, ...)]` so the enum round-trips cleanly through serde and DB layers without stringly-typed branches.


## Policy filter rules

Filter rules must **not** apply to collection/folder container queries — only to content items. See `get_by_filter` in the db layer.

The deliberate exceptions are the collection visibility rules, `CollectionId` and `CollectionTag` (`FilterRule::is_collection_visibility`): a user policy can use them to show or hide collections in that user's browse views (userviews, boxset listings), by id or by the collection's own tags. They match the *collection row itself*, never its member content, so a hidden collection's items stay visible everywhere else they'd otherwise appear (other collections, search, general browsing). They are collected by `collection_visibility_filters` and applied only to collection rows by `push_collection_visibility`; `apply_policy_filter_rules` drops them from content queries. A content `Tag` rule must not be extended to collection rows instead: an allow rule like "Tag is kids" would then hide every collection not tagged `kids`. Do not use `CollectionMember`-style "content that belongs to collection X" filtering for this: it operates on `media_relations`, which only exists for manually-curated collections — smart collections have no stored membership, so it silently filters nothing for them.

## API conventions

- API handler paths must always be lowercase (e.g. `#[get("/useritems/{id}")]`, not `/UserItems/{Id}`).
- The API MUST remain fully compatible with Jellyfin’s public API shape and behavior.
- All endpoints in `remux-server/src/api` should mimic Jellyfin’s API exactly in:
  - route paths
  - request/response structure
  - field names
  - field semantics

### API types use `#[dto]`

Every struct in a Jellyfin API request or response body MUST use `#[dto]` (from `remux-macros`); query parameters use `#[query]`. Don't write the derives and serde attributes out by hand: a type that does misses what the macro gives all the others, such as

- leaving empty fields out instead of sending `null`, as Jellyfin does
- writing `Uuid` fields without dashes, as Jellyfin does (so make an id a `Uuid`, never a `String`)
- PascalCase names, `Default`, and defaults for missing fields

`#[dto]` also fills in a default for every field that is missing when it is read. For a request body that is dangerous: a default would be saved as if the client sent it. Use `#[dto(required)]` there, unless every field is an `Option` or a missing one really means the default. It is also the one for generic types and fields without a `Default`.

Only leave the macro out when neither form can express the type (an enum, a type that must send `null` or reads itself, a Remux type that isn't PascalCase), and say why in a comment. When you touch an older type that is still written out by hand, switch it.

### Extension rules (remux namespace)

- Custom fields are allowed only as **additive extensions**.
- All custom fields MUST live under a `remux` namespace object.
  Example:
  ```json
  {
    "Id": "abc",
    "Name": "Movie",
    "remux": {
      "custom_field": "value"
    }
  }

### Testing Guidelines

Unit Tests

Prefer placing unit tests in the same source file as the code being tested.

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn example() {
        // ...
    }
}

Reasons:

* Keeps tests close to the implementation.
* Makes it easier to maintain tests when code changes.
* Allows testing of private functions, structs, and modules.
* Follows common Rust ecosystem conventions.

Unit tests should be used for:

* Helper functions
* Parsing logic
* Business rules
* Data transformations
* Utility modules
* Small isolated components

Integration Tests

Place integration tests in the tests/ directory.

tests/
├── api.rs
├── database.rs
└── workflows.rs

Integration tests should only interact with the crate through its public API.

Use integration tests for:

* End-to-end workflows
* Public API validation
* Database interactions
* HTTP endpoints
* Cross-module behavior
* Regression tests spanning multiple components

Preferred Approach

Default to colocated unit tests (#[cfg(test)]) unless the test exercises behavior across multiple modules or validates the public API. Small focused tests should remain alongside the implementation.

When adding new functionality, prefer adding tests to the same file rather than creating a new integration test unless there is a clear end-to-end testing requirement.
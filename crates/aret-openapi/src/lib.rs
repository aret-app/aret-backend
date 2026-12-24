//! The merged OpenAPI 3.1 spec of the Aret API, as clients see it through the gateway
//! (aret-backend#5): each service's spec, generated from its handlers, under its gateway
//! prefix (`/api/identity`, `/api/tracks`, `/api/places`, `/api/weather`).
//!
//! The spec is committed as `openapi/aret.json` and the iOS app generates its client from it
//! (`swift-openapi-generator`). A test fails when the file and the code disagree; to update it:
//!
//! ```text
//! cargo run -p aret-openapi > openapi/aret.json
//! ```

use utoipa::OpenApi;
use utoipa::openapi::{InfoBuilder, OpenApiBuilder, ServerBuilder};

/// Where the committed spec lives, from the workspace root.
pub const SPEC_PATH: &str = "openapi/aret.json";

/// The whole API: the four services under their gateway prefixes.
pub fn spec() -> utoipa::openapi::OpenApi {
    let base = OpenApiBuilder::new()
        .info(
            InfoBuilder::new()
                .title("Aret API")
                .version(env!("CARGO_PKG_VERSION"))
                .description(Some(
                    "The Aret backend through its gateway. Accounts (login, registration, recovery) \
                     are Ory Kratos's own API under /kratos. Every answer may also be 429 Too Many \
                     Requests (rate limits per address) with a problem+json body and Retry-After.",
                ))
                .build(),
        )
        .servers(Some([ServerBuilder::new()
            .url("http://127.0.0.1:8080")
            .description(Some("Local stack (aret-backend compose.yaml)"))
            .build()]))
        .build();
    base.nest("/api/identity", aret_identity::ApiDoc::openapi())
        .nest("/api/tracks", aret_tracks::ApiDoc::openapi())
        .nest("/api/places", aret_places::ApiDoc::openapi())
        .nest("/api/weather", aret_weather::ApiDoc::openapi())
}

/// The spec as committed: pretty JSON with a final newline.
pub fn spec_json() -> String {
    let mut json = spec().to_pretty_json().expect("the spec is valid JSON");
    json.push('\n');
    json
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_spec_matches_the_code() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(SPEC_PATH);
        let committed = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            committed == spec_json(),
            "{SPEC_PATH} is out of date: run `cargo run -p aret-openapi > {SPEC_PATH}`"
        );
    }

    #[test]
    fn every_referenced_schema_is_defined() {
        // A `$ref` to a schema no ApiDoc registers breaks client generation (the app's tiles
        // endpoint referenced `Tileset`, never defined)
        const PREFIX: &str = "#/components/schemas/";
        let spec = spec();
        let defined = spec
            .components
            .as_ref()
            .map(|components| components.schemas.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let json = spec_json();
        for piece in json.split(PREFIX).skip(1) {
            let name = piece.split('"').next().unwrap_or_default();
            assert!(
                defined.iter().any(|schema| schema == name),
                "{name} is referenced but not defined: add it to its service's ApiDoc \
                 `components(schemas(...))`"
            );
        }
    }

    #[test]
    fn every_public_endpoint_is_documented() {
        let paths: Vec<String> = spec().paths.paths.keys().cloned().collect();
        for expected in [
            "/api/identity/v1/account",
            "/api/tracks/v1/tracks",
            "/api/tracks/v1/tracks/{id}",
            "/api/tracks/v1/tracks/{id}/gpx",
            "/api/tracks/v1/tracks/{id}/points",
            "/api/tracks/v1/tracks/gpx",
            "/api/places/v1/places",
            "/api/places/v1/routes",
            "/api/places/v1/routes/{osm_id}",
            "/api/places/v1/routes/{osm_id}/gpx",
            "/api/places/v1/tours",
            "/api/places/v1/tours/detail",
            "/api/places/v1/tours/gpx",
            "/api/weather/v1/radar",
            "/api/weather/v1/radar/{frame}/{z}/{x}/{y}",
            "/api/weather/v1/forecast",
            "/api/weather/v1/forecast/usage",
            "/api/weather/v1/route",
            "/api/weather/v1/route/days",
            "/api/places/v1/plan",
            "/api/places/v1/plan/gpx",
        ] {
            assert!(
                paths.iter().any(|p| p == expected),
                "{expected} missing from {paths:?}"
            );
        }
        assert!(
            !paths.iter().any(|p| p.contains("/internal/")),
            "internal endpoints stay out"
        );
    }
}

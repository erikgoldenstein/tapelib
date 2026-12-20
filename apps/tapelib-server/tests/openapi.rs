//! The committed OpenAPI document (the web client's types are generated from it) matches the
//! server. `UPDATE_OPENAPI=1 cargo test -p tapelib-server --test openapi` rewrites it.

use std::path::Path;

#[test]
fn committed_openapi_matches_the_server() {
    let doc = tapelib_server::openapi();
    let json = format!("{}\n", doc.to_pretty_json().unwrap());
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tapelib-web/openapi.json");
    if std::env::var_os("UPDATE_OPENAPI").is_some() {
        std::fs::write(&path, &json).unwrap();
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == json,
        "{} is stale: run UPDATE_OPENAPI=1 cargo test -p tapelib-server --test openapi, then npm run gen in apps/tapelib-web",
        path.display()
    );
    // Every route is described.
    let paths: Vec<&String> = doc.paths.paths.keys().collect();
    for p in [
        "/v1/shoots",
        "/v1/projects",
        "/v1/ingests/{id}/seal",
        "/v1/events",
        "/v1/derived/{cid}/{recipe}",
    ] {
        assert!(paths.iter().any(|x| *x == p), "{p} missing from {paths:?}");
    }
}

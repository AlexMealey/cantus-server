use std::path::Path;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use cantus_server::{api, config::Config, server};
use http_body_util::BodyExt;
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

const ORIGIN: &str = "https://music.example";

fn config(data: &Path, extra: &[(&str, &str)]) -> Config {
    Config::from_lookup(|key| match key {
        "CANTUS_DATA_DIR" => Some(data.to_str().unwrap().into()),
        "CANTUS_CORS_ORIGINS" => Some(ORIGIN.into()),
        _ => extra
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.to_string()),
    })
    .unwrap()
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let (parts, body) = router.clone().oneshot(request).await.unwrap().into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    (
        parts.status,
        parts.headers,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

async fn get(router: &Router, path: &str) -> (StatusCode, HeaderMap, String) {
    send(router, Request::get(path).body(Body::empty()).unwrap()).await
}

fn assert_json_error(response: &(StatusCode, HeaderMap, String), status: u16, code: &str) {
    let (actual, headers, body) = response;
    assert_eq!(actual.as_u16(), status, "{body}");
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["error"]["code"], code);
    assert!(!body["error"]["message"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn health_follows_the_database() {
    let data = TempDir::new().unwrap();
    let app = server::build(&config(data.path(), &[])).await.unwrap();

    let (status, _, body) = get(&app.router, "/api/v1/health").await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, r#"{"status":"ok"}"#)
    );

    app.db.close().await;
    let response = get(&app.router, "/api/v1/health").await;
    assert_json_error(&response, 503, "database_unavailable");
}

#[tokio::test]
async fn server_id_survives_restarts() {
    let data = TempDir::new().unwrap();
    let mut ids = Vec::new();
    for name in ["First", "Renamed"] {
        let config = config(data.path(), &[("CANTUS_SERVER_NAME", name)]);
        let app = server::build(&config).await.unwrap();
        let (status, _, body) = get(&app.router, "/api/v1/server").await;
        assert_eq!(status, StatusCode::OK);
        let info: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(info["name"], name);
        assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
        let id = info["id"].as_str().unwrap();
        assert_eq!(id.len(), 36);
        ids.push(id.to_owned());
        app.db.close().await;
    }
    assert_eq!(ids[0], ids[1]);

    let other = TempDir::new().unwrap();
    let app = server::build(&config(other.path(), &[])).await.unwrap();
    let (_, _, body) = get(&app.router, "/api/v1/server").await;
    assert!(!body.contains(&ids[0]), "servers must not share an ID");
}

#[tokio::test]
async fn unmatched_requests_get_json_errors() {
    let data = TempDir::new().unwrap();
    let router = server::build(&config(data.path(), &[]))
        .await
        .unwrap()
        .router;

    assert_json_error(&get(&router, "/").await, 404, "not_found");
    assert_json_error(&get(&router, "/api/v1/nope").await, 404, "not_found");

    let post = Request::post("/api/v1/server").body(Body::empty()).unwrap();
    let response = send(&router, post).await;
    assert_json_error(&response, 405, "method_not_allowed");
    assert_eq!(response.1[header::ALLOW], "GET,HEAD");
}

#[tokio::test]
async fn only_listed_origins_pass_cors() {
    let data = TempDir::new().unwrap();
    let router = server::build(&config(data.path(), &[]))
        .await
        .unwrap()
        .router;

    for (origin, allowed) in [(ORIGIN, true), ("https://evil.example", false)] {
        // Errors must be readable too, or the web app cannot show them.
        for path in ["/api/v1/server", "/api/v1/nope"] {
            let request = Request::get(path)
                .header(header::ORIGIN, origin)
                .body(Body::empty())
                .unwrap();
            let (_, headers, _) = send(&router, request).await;
            let header = headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN);
            assert_eq!(header.is_some(), allowed, "{origin} {path}");
        }
    }

    let preflight = Request::options("/api/v1/server")
        .header(header::ORIGIN, ORIGIN)
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "PATCH")
        .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
        .body(Body::empty())
        .unwrap();
    let (status, headers, _) = send(&router, preflight).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], ORIGIN);
    let allowed = headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
        .to_str()
        .unwrap();
    assert!(allowed.contains("authorization"));
}

#[tokio::test]
async fn web_app_is_served_with_spa_fallback() {
    let data = TempDir::new().unwrap();
    let web = TempDir::new().unwrap();
    let immutable = web.path().join("_app/immutable");
    std::fs::create_dir_all(&immutable).unwrap();
    std::fs::write(web.path().join("index.html"), "<p>index</p>").unwrap();
    std::fs::write(immutable.join("a.js"), "script").unwrap();
    std::fs::write(data.path().join("secret.txt"), "secret").unwrap();
    let web_dir = web.path().to_str().unwrap();
    let config = config(data.path(), &[("CANTUS_WEB_DIR", web_dir)]);
    let router = server::build(&config).await.unwrap().router;

    for path in ["/", "/albums/123"] {
        let (status, headers, body) = get(&router, path).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "<p>index</p>"));
        assert_eq!(headers[header::CONTENT_TYPE], "text/html");
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    }

    let (status, headers, body) = get(&router, "/_app/immutable/a.js").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "script"));
    assert!(
        headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("immutable")
    );

    let missing_script = get(&router, "/_app/immutable/old.js").await;
    assert_json_error(&missing_script, 404, "not_found");
    assert_json_error(&get(&router, "/api/v1/nope").await, 404, "not_found");
    assert_eq!(get(&router, "/api/v1/health").await.0, StatusCode::OK);

    let data_name = data.path().file_name().unwrap().to_str().unwrap();
    for up in ["..", "%2e%2e"] {
        let (_, _, body) = get(&router, &format!("/{up}/{data_name}/secret.txt")).await;
        assert!(!body.contains("secret"), "path traversal through {up}");
    }
}

#[tokio::test]
async fn web_directory_without_index_is_rejected() {
    let data = TempDir::new().unwrap();
    let web = TempDir::new().unwrap();
    let config = config(
        data.path(),
        &[("CANTUS_WEB_DIR", web.path().to_str().unwrap())],
    );
    assert!(server::build(&config).await.is_err());
}

#[test]
fn committed_openapi_document_is_current() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/openapi.json");
    let committed = std::fs::read_to_string(path).unwrap_or_default();
    assert!(
        committed == api::openapi_json(),
        "openapi.json is stale; run `cargo run -- openapi`"
    );
}

mod system;

use sqlx::SqlitePool;
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

#[derive(Clone)]
pub struct AppState {
    pub db: SqlitePool,
    pub server: system::ServerInfo,
}

pub use system::ServerInfo;

#[derive(OpenApi)]
#[openapi(info(title = "Cantus API", license(name = "Private")))]
struct ApiDoc;

pub fn router() -> OpenApiRouter<AppState> {
    let v1 = OpenApiRouter::new()
        .routes(routes!(system::get_health))
        .routes(routes!(system::get_server));
    OpenApiRouter::with_openapi(ApiDoc::openapi()).nest("/api/v1", v1)
}

/// The document committed as `openapi.json`.
pub fn openapi_json() -> String {
    let mut json = router()
        .into_openapi()
        .to_pretty_json()
        .expect("the OpenAPI document serialises");
    json.push('\n');
    json
}

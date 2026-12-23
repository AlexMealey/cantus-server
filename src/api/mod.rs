mod auth;
mod extract;
mod system;
mod users;

use std::sync::Arc;

use sqlx::SqlitePool;
use utoipa::{
    Modify, OpenApi,
    openapi::security::{Http, HttpAuthScheme, SecurityScheme},
};
use utoipa_axum::{router::OpenApiRouter, routes};

#[derive(Clone)]
pub struct AppState {
    pub db: SqlitePool,
    pub server: system::ServerInfo,
    pub limiter: Arc<Limiter>,
    /// Lets the first administrator be created. `None` once accounts exist.
    pub setup_token: Option<Arc<str>>,
    /// Whether to believe the proxy's `X-Forwarded-For` header.
    pub behind_proxy: bool,
}

pub use system::ServerInfo;

use crate::auth::limiter::Limiter;

#[derive(OpenApi)]
#[openapi(info(title = "Cantus API", license(name = "Private")), modifiers(&BearerAuth))]
struct ApiDoc;

struct BearerAuth;

impl Modify for BearerAuth {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        openapi
            .components
            .get_or_insert_default()
            .add_security_scheme(
                "bearer",
                SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
            );
    }
}

pub async fn has_users(db: &mut sqlx::SqliteConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users)")
        .fetch_one(db)
        .await
}

pub fn router() -> OpenApiRouter<AppState> {
    let v1 = OpenApiRouter::new()
        .routes(routes!(system::get_health))
        .routes(routes!(system::get_server))
        .routes(routes!(auth::set_up))
        .routes(routes!(auth::login))
        .routes(routes!(auth::refresh))
        .routes(routes!(auth::logout))
        .routes(routes!(auth::inspect_link))
        .routes(routes!(auth::accept_link))
        .routes(routes!(auth::me))
        .routes(routes!(auth::change_password))
        .routes(routes!(auth::list_devices))
        .routes(routes!(auth::remove_device))
        .routes(routes!(users::list_users))
        .routes(routes!(users::update_user))
        .routes(routes!(users::create_reset_link))
        .routes(routes!(users::list_invites, users::create_invite))
        .routes(routes!(users::cancel_invite));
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

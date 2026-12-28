mod artist_fix;
mod auth;
mod browse;
mod changes;
mod edit;
mod extract;
mod known;
mod library;
mod lookup;
mod lyrics;
mod media;
mod names;
mod party;
mod playlists;
mod related;
mod small;
mod songs;
mod system;
mod tagging;
mod tags;
pub mod uploads;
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
    pub library: Arc<Library>,
    pub small: Arc<Smaller>,
    pub lookup: Arc<Lookup>,
    pub backups: Arc<Backups>,
    pub limiter: Arc<Limiter>,
    pub parties: Arc<Parties>,
    pub tagging: Arc<tagging::Tagging>,
    pub lyrics: Arc<lyrics::Finder>,
    pub artists: Arc<artist_fix::Fixer>,
    /// Lets the first administrator be created. `None` once accounts exist.
    pub setup_token: Option<Arc<str>>,
    /// Whether to believe the proxy's `X-Forwarded-For` header.
    pub behind_proxy: bool,
}

pub use party::Parties;
pub use system::ServerInfo;

use crate::{
    auth::{limiter::Limiter, now},
    backup::Backups,
    library::{Library, small::Smaller},
    lookup::Lookup,
};

impl AppState {
    /// Problems are logged; the hourly run tries again.
    pub async fn maintain(&self) {
        match self.backups.nightly(&self.db, now()).await {
            Ok(true) => self.library.wake_backups(),
            Ok(false) => {}
            Err(error) => {
                tracing::error!(error = format!("{error:#}"), "cannot back up the database")
            }
        }
        self.clean_up().await;
    }

    /// Finds lyrics for songs on the list, for as long as the server runs.
    pub async fn find_lyrics(&self) {
        lyrics::work(self).await;
    }

    /// Takes joint artist names on the list apart, for as long as the server runs.
    pub async fn fix_artists(&self) {
        artist_fix::work(self).await;
    }

    pub async fn clean_up(&self) {
        if let Err(error) = self.library.clean_up(&self.db).await {
            tracing::error!(%error, "clean-up failed");
        }
        if let Err(error) = self.lookup.clean_up().await {
            tracing::warn!(%error, "cannot remove old lookups");
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    info(title = "Cantus API", license(name = "Private")),
    modifiers(&BearerAuth),
    components(schemas(party::PartyCommand, party::PartyMessage))
)]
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
        .routes(routes!(system::get_backup))
        .routes(routes!(
            small::get_small_files,
            small::make_small_files,
            small::stop_small_files
        ))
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
        .routes(routes!(users::cancel_invite))
        .routes(routes!(uploads::create_upload))
        .routes(routes!(
            uploads::get_upload,
            uploads::upload_offset,
            uploads::send_upload,
            uploads::cancel_upload
        ))
        .routes(routes!(library::create_image))
        .routes(routes!(library::list_releases, library::create_release))
        .routes(routes!(
            library::get_release,
            library::delete_release,
            edit::edit_release
        ))
        .routes(routes!(browse::search))
        .routes(routes!(related::find_related))
        .routes(routes!(browse::list_loose_songs))
        .routes(routes!(browse::list_artists))
        .routes(routes!(names::match_artists))
        .routes(routes!(known::match_library))
        .routes(routes!(browse::get_artist, edit::edit_artist))
        .routes(routes!(edit::merge_releases))
        .routes(routes!(edit::merge_artists))
        .routes(routes!(songs::get_song, songs::edit_song))
        .routes(routes!(songs::get_lyrics, songs::set_lyrics))
        .routes(routes!(songs::list_duplicates))
        .routes(routes!(songs::dismiss_duplicate))
        .routes(routes!(songs::set_fingerprint))
        .routes(routes!(songs::merge_songs))
        .routes(routes!(changes::list_changes))
        .routes(routes!(changes::undo_change))
        .routes(routes!(changes::forget_change))
        .routes(routes!(lookup::lookup_status))
        .routes(routes!(lookup::get_settings, lookup::set_settings))
        .routes(routes!(lookup::find_releases))
        .routes(routes!(lookup::get_found_release))
        .routes(routes!(lookup::match_release))
        .routes(routes!(lookup::match_song))
        .routes(routes!(lookup::preview_cover, lookup::find_cover))
        .routes(routes!(lookup::find_lyrics))
        .routes(routes!(lookup::find_exact_lyrics))
        .routes(routes!(
            lyrics::get_search,
            lyrics::start_search,
            lyrics::stop_search
        ))
        .routes(routes!(
            artist_fix::get_fix,
            artist_fix::start_fix,
            artist_fix::stop_fix
        ))
        .routes(routes!(lookup::find_tags))
        .routes(routes!(tags::list_tags))
        .routes(routes!(tags::get_tag, tags::edit_tag, tags::delete_tag))
        .routes(routes!(tags::merge_tags))
        .routes(routes!(tags::match_tags))
        .routes(routes!(tags::replace_tags))
        .routes(routes!(
            tagging::get_search,
            tagging::start_search,
            tagging::stop_search
        ))
        .routes(routes!(
            playlists::list_playlists,
            playlists::create_playlist
        ))
        .routes(routes!(
            playlists::get_playlist,
            playlists::update_playlist,
            playlists::delete_playlist
        ))
        .routes(routes!(playlists::add_songs))
        .routes(routes!(playlists::remove_song))
        .routes(routes!(playlists::move_song))
        .routes(routes!(playlists::list_people))
        .routes(routes!(
            playlists::share_playlist,
            playlists::unshare_playlist
        ))
        .routes(routes!(party::list_parties, party::create_party))
        .routes(routes!(party::join_party))
        .routes(routes!(party::friends::list_friends))
        .routes(routes!(party::friends::listen_along))
        .routes(routes!(party::friends::report_listening))
        .routes(routes!(party::friends::set_sharing))
        .routes(routes!(media::media_token))
        .routes(routes!(media::audio))
        .routes(routes!(media::small))
        .routes(routes!(media::image));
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

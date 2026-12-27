use std::{any::Any, future::Future, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Context;
use axum::{
    Router,
    extract::Request,
    http::{HeaderValue, Method, header},
    response::{IntoResponse, Response},
};
use sqlx::SqlitePool;
use tokio::{net::TcpListener, sync::oneshot};
use tower_http::{
    catch_panic::CatchPanicLayer,
    cors::{AllowOrigin, CorsLayer},
    set_header::SetResponseHeaderLayer,
    trace::TraceLayer,
};

use crate::{
    api::{self, AppState, ServerInfo, uploads},
    auth::token,
    backup::{self, Backups},
    config::Config,
    db,
    error::ApiError,
    library::{
        Library,
        bucket::{self, Bucket},
        small::Smaller,
    },
    lookup::Lookup,
    web::WebApp,
};

pub struct App {
    pub router: Router,
    pub db: SqlitePool,
    pub state: AppState,
    /// Present while the server has no accounts.
    pub setup_token: Option<String>,
}

/// Opens the database and assembles the router.
pub async fn build(config: &Config) -> anyhow::Result<App> {
    // Checked first so that a bad path does not leave a new database behind.
    let web = config.web_dir.clone().map(WebApp::new).transpose()?;
    let db = db::open(&config.data_dir).await?;
    let setup_required = !api::has_users(&mut *db.acquire().await?).await?;
    let setup_token = setup_required.then(token::generate);
    if let Some(token) = &setup_token {
        tracing::warn!("no accounts yet; create the administrator with setup token {token}");
    }
    let mut library = Library::open(&config.data_dir, config.min_free, &db).await?;
    match &config.s3 {
        Some(settings) => library.bucket = Some(Bucket::new(settings)?),
        None => bucket::check_absent(&library, &db).await?,
    }
    let state = AppState {
        server: ServerInfo {
            id: db::server_id(&db).await?,
            name: config.server_name.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            setup_required,
        },
        library: Arc::new(library),
        small: Arc::new(Smaller::new(&config.ffmpeg).await),
        lookup: Arc::new(Lookup::new(&config.services, &config.data_dir).await?),
        backups: Arc::new(Backups::new(&config.data_dir)),
        limiter: Default::default(),
        parties: Default::default(),
        tagging: Default::default(),
        lyrics: Default::default(),
        artists: Default::default(),
        setup_token: setup_token.as_deref().map(Into::into),
        behind_proxy: config.behind_proxy,
        db: db.clone(),
    };

    let (router, _) = api::router().split_for_parts();
    let router = router
        .method_not_allowed_fallback(|| async { ApiError::MethodNotAllowed })
        .fallback(move |request: Request| fallback(web, request))
        .with_state(state.clone());
    Ok(App {
        state,
        router: with_middleware(router, config.cors_origins.clone()),
        db,
        setup_token,
    })
}

/// Middleware shared by all routes. CORS is outermost so that browsers can read
/// error responses too, including those from panics.
fn with_middleware(router: Router, origins: Vec<HeaderValue>) -> Router {
    let trace = TraceLayer::new_for_http().make_span_with(|request: &Request| {
        // Path only: query strings will carry signed media URLs.
        tracing::info_span!("request", method = %request.method(), path = request.uri().path())
    });
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::RANGE,
            uploads::LENGTH,
            uploads::OFFSET,
            uploads::METADATA,
            uploads::RESUMABLE,
        ])
        .expose_headers([
            header::LOCATION,
            header::CONTENT_RANGE,
            uploads::LENGTH,
            uploads::OFFSET,
            uploads::RESUMABLE,
        ])
        // Saves an extra request before most calls. Browsers cap this at 2 hours or a day.
        .max_age(Duration::from_secs(24 * 60 * 60));
    router
        .layer(CatchPanicLayer::custom(panic_response))
        // API replies are private, and some contain tokens.
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(trace)
        .layer(cors)
}

async fn fallback(web: Option<WebApp>, request: Request) -> Response {
    let path = request.uri().path();
    let is_api = path == "/api" || path.starts_with("/api/");
    match web {
        Some(web) if !is_api => web.serve(request).await,
        _ => ApiError::NotFound.into_response(),
    }
}

fn panic_response(panic: Box<dyn Any + Send + 'static>) -> Response {
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("unknown");
    tracing::error!(message, "request handler panicked");
    ApiError::Internal.into_response()
}

/// Serves until `shutdown` resolves, then drains open requests for at most
/// `config.shutdown_grace` and closes the database.
pub async fn run(
    config: Config,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let _lock = backup::lock(&config.data_dir)?;
    let app = build(&config).await?;
    tracing::info!(
        address = %listener.local_addr()?,
        data_dir = %config.data_dir.display(),
        version = env!("CARGO_PKG_VERSION"),
        "listening"
    );

    let (small, library, db) = (
        app.state.small.clone(),
        app.state.library.clone(),
        app.db.clone(),
    );
    let shrinking = tokio::spawn(async move { small.work(&library, &db).await });
    let state = app.state.clone();
    let moving = tokio::spawn(async move {
        if let Some(bucket) = &state.library.bucket {
            let shrinking = state.small.available;
            tokio::join!(
                bucket.work(&state.library, &state.db, shrinking),
                bucket.copy_backups(&state.backups),
            );
        }
    });
    let state = app.state.clone();
    let finding =
        tokio::spawn(async move { tokio::join!(state.find_lyrics(), state.fix_artists()) });
    let state = app.state;
    let cleaning = tokio::spawn(async move {
        let mut hourly = tokio::time::interval(Duration::from_secs(60 * 60));
        loop {
            hourly.tick().await;
            state.maintain().await;
        }
    });

    let (draining_tx, draining) = oneshot::channel();
    let server = axum::serve(
        listener,
        app.router
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.await;
        tracing::info!("shutting down");
        let _ = draining_tx.send(());
    });
    let deadline = async {
        if draining.await.is_err() {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(config.shutdown_grace).await;
    };
    tokio::select! {
        result = server.into_future() => result.context("server failed")?,
        () = deadline => tracing::warn!("closing connections that did not finish in time"),
    }
    cleaning.abort();
    finding.abort();
    let _ = finding.await;
    // Starts the current song again next time.
    shrinking.abort();
    moving.abort();
    let _ = shrinking.await;
    let _ = moving.await;
    app.db.close().await;
    tracing::info!("stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::StatusCode, routing::get};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn panics_become_json_errors_readable_across_origins() {
        async fn panics() {
            panic!("secret detail");
        }
        let origin = HeaderValue::from_static("https://music.example");
        let router = with_middleware(Router::new().route("/", get(panics)), vec![origin.clone()]);
        let request = Request::get("/")
            .header(header::ORIGIN, &origin)
            .body(Body::empty())
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            origin
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains(r#""code":"internal""#), "{body}");
        assert!(!body.contains("secret"), "{body}");
    }
}

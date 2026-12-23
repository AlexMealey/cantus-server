use std::{io, path::PathBuf};

use anyhow::ensure;
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use tower_http::services::{ServeDir, ServeFile};

use crate::error::ApiError;

/// Serves a built single-page app.
#[derive(Clone)]
pub struct WebApp {
    files: ServeDir,
    index: ServeFile,
}

impl WebApp {
    pub fn new(dir: PathBuf) -> anyhow::Result<Self> {
        let index = dir.join("index.html");
        ensure!(
            index.is_file(),
            "web directory has no index.html: {}",
            dir.display()
        );
        Ok(Self {
            files: ServeDir::new(dir),
            index: ServeFile::new(index),
        })
    }

    pub async fn serve(mut self, request: Request) -> Response {
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            return ApiError::NotFound.into_response();
        }
        let path = request.uri().path().to_owned();
        let index_request = without_body(&request);

        let mut result = self.files.try_call(request).await;
        let missing = is_missing(&result);
        if missing {
            // Only app routes get the index. HTML in place of a missing script
            // would hide the 404 and could be cached by a service worker.
            let is_file = path.rsplit('/').next().is_some_and(|s| s.contains('.'));
            if is_file {
                return ApiError::NotFound.into_response();
            }
            result = self.index.try_call(index_request).await;
        }
        let mut response = match result {
            Ok(response) => response.map(Body::new),
            Err(error) => {
                tracing::error!(%error, "cannot read web file");
                return ApiError::Internal.into_response();
            }
        };
        // SvelteKit puts content hashes in the names below this path.
        let cache = if path.starts_with("/_app/immutable/") && !missing {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        response
    }
}

/// `ServeDir` reports a missing file as either a 404 or an I/O error.
fn is_missing<B>(result: &io::Result<Response<B>>) -> bool {
    match result {
        Ok(response) => response.status() == StatusCode::NOT_FOUND,
        Err(error) => matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        ),
    }
}

fn without_body(request: &Request) -> Request {
    let mut copy = Request::new(Body::empty());
    *copy.method_mut() = request.method().clone();
    *copy.uri_mut() = request.uri().clone();
    *copy.headers_mut() = request.headers().clone();
    copy
}

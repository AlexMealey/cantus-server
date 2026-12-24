use std::{
    convert::Infallible,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use axum::{
    Json,
    body::Bytes,
    extract::{ConnectInfo, FromRequest, FromRequestParts},
    http::request::Parts,
};

use super::AppState;
use crate::error::ApiError;

/// A JSON request body whose errors have the usual shape.
#[derive(FromRequest)]
#[from_request(via(Json), rejection(ApiError))]
pub struct Body<T>(pub T);

/// Query parameters whose errors have the usual shape.
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(ApiError))]
pub struct Query<T>(pub T);

/// A small binary body, limited to axum's default of 2 MB.
#[derive(FromRequest)]
#[from_request(rejection(ApiError))]
pub struct RawImage(pub Bytes);

/// The address a request came from, for rate limiting.
pub struct ClientIp(pub IpAddr);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Infallible> {
        // Only the last entry was written by our own proxy; clients can forge the rest.
        let forwarded = || {
            let header = parts
                .headers
                .get_all("x-forwarded-for")
                .iter()
                .next_back()?;
            header
                .to_str()
                .ok()?
                .rsplit(',')
                .next()?
                .trim()
                .parse()
                .ok()
        };
        let peer = || {
            let info = parts.extensions.get::<ConnectInfo<SocketAddr>>()?;
            Some(info.0.ip())
        };
        let ip = state.behind_proxy.then(forwarded).flatten().or_else(peer);
        Ok(Self(ip.unwrap_or(Ipv4Addr::UNSPECIFIED.into())))
    }
}

use std::fmt::Display;

use axum::{
    Json,
    extract::rejection::{BytesRejection, JsonRejection, QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use utoipa::ToSchema;

/// Body of every error response.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorDetail {
    /// Stable identifier for programs, such as `not_found`.
    #[schema(value_type = String)]
    pub code: &'static str,
    /// Explanation for people. May change between versions.
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0}")]
    Invalid(String),
    #[error("Sign in to continue.")]
    Unauthorized,
    #[error("The username or password is wrong.")]
    InvalidCredentials,
    #[error("You do not have permission to do this.")]
    Forbidden,
    #[error("The requested resource does not exist.")]
    NotFound,
    #[error("This link has expired or was already used.")]
    LinkInvalid,
    #[error("This method is not supported here.")]
    MethodNotAllowed,
    #[error("That username is taken.")]
    UsernameTaken,
    #[error("This server is already set up.")]
    AlreadySetUp,
    #[error("Too many attempts. Try again in 15 minutes.")]
    RateLimited,
    #[error("This file is too large.")]
    TooLarge,
    #[error("The upload continued from the wrong place.")]
    UploadOffset,
    #[error("Another connection is still sending this upload.")]
    UploadBusy,
    #[error("The server's disk is nearly full.")]
    DiskFull,
    #[error("An administrator has not turned on online lookups.")]
    LookupDisabled,
    #[error("{0}")]
    LookupFailed(String),
    #[error("The database is unavailable.")]
    DatabaseUnavailable,
    #[error("An internal error occurred.")]
    Internal,
}

impl ApiError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    /// Logs the cause, which clients must not see.
    pub fn internal(context: &str, error: impl Display) -> Self {
        tracing::error!(%error, "{context}");
        Self::Internal
    }

    fn parts(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Invalid(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::InvalidCredentials => (StatusCode::FORBIDDEN, "invalid_credentials"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
            Self::LookupDisabled => (StatusCode::CONFLICT, "lookup_disabled"),
            Self::LookupFailed(_) => (StatusCode::BAD_GATEWAY, "lookup_failed"),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            Self::LinkInvalid => (StatusCode::NOT_FOUND, "link_invalid"),
            Self::MethodNotAllowed => (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"),
            Self::UsernameTaken => (StatusCode::CONFLICT, "username_taken"),
            Self::AlreadySetUp => (StatusCode::CONFLICT, "already_set_up"),
            Self::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
            Self::UploadOffset => (StatusCode::CONFLICT, "upload_offset"),
            Self::UploadBusy => (StatusCode::LOCKED, "upload_busy"),
            Self::DiskFull => (StatusCode::INSUFFICIENT_STORAGE, "disk_full"),
            Self::DatabaseUnavailable => (StatusCode::SERVICE_UNAVAILABLE, "database_unavailable"),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        Self::internal("database query failed", error)
    }
}

impl From<JsonRejection> for ApiError {
    fn from(rejection: JsonRejection) -> Self {
        Self::invalid(rejection.body_text())
    }
}

impl From<QueryRejection> for ApiError {
    fn from(rejection: QueryRejection) -> Self {
        Self::invalid(rejection.body_text())
    }
}

impl From<BytesRejection> for ApiError {
    fn from(rejection: BytesRejection) -> Self {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Self::TooLarge
        } else {
            Self::invalid(rejection.body_text())
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = self.parts();
        let error = ErrorDetail {
            code,
            message: self.to_string(),
        };
        (status, Json(ErrorBody { error })).into_response()
    }
}

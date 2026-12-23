use std::sync::LazyLock;

use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash},
};
use tokio::sync::Semaphore;

use crate::error::ApiError;

/// Each hash uses about 19 MiB and a full core, so only two may run at once.
static SLOTS: Semaphore = Semaphore::const_new(2);

/// Compared against when a user does not exist, so that response times do not
/// reveal which usernames are taken.
static DUMMY: LazyLock<String> = LazyLock::new(|| compute("not a real password").unwrap());

fn compute(password: &str) -> Result<String, ApiError> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| ApiError::internal("cannot hash password", error))
}

async fn run<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let _slot = SLOTS.acquire().await.expect("never closed");
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| ApiError::internal("password task failed", error))?
}

pub fn validate(password: &str) -> Result<(), ApiError> {
    match password.chars().count() {
        0..10 => Err(ApiError::invalid(
            "Use at least 10 characters for the password.",
        )),
        10..=256 => Ok(()),
        _ => Err(ApiError::invalid(
            "Use at most 256 characters for the password.",
        )),
    }
}

pub async fn hash(password: String) -> Result<String, ApiError> {
    validate(&password)?;
    run(move || compute(&password)).await
}

pub async fn verify(password: String, stored: Option<String>) -> Result<bool, ApiError> {
    run(move || {
        let exists = stored.is_some();
        let stored = stored.unwrap_or_else(|| DUMMY.clone());
        let parsed = PasswordHash::new(&stored)
            .map_err(|error| ApiError::internal("stored password hash is invalid", error))?;
        let matches = Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok();
        Ok(matches && exists)
    })
    .await
}

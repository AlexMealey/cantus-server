//! Asks MusicBrainz, the Cover Art Archive, LRCLIB and Last.fm about music. All requests
//! come from the server, because MusicBrainz allows one per second per address
//! and wants to know whom to contact about them.

use std::{
    collections::HashMap,
    sync::Mutex as SyncMutex,
    time::{Duration, Instant},
};

use reqwest::{Client, Response, StatusCode, Url, header};
use serde::de::DeserializeOwned;
use tokio::{sync::Mutex, time::sleep};

use crate::{config::Services, error::ApiError};

const CACHE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const CACHE_ENTRIES: usize = 300;
const ATTEMPTS: usize = 5;
/// Less than the web app waits.
pub const PATIENCE: Duration = Duration::from_secs(18);
const MAX_REPLY: usize = 8 << 20;

/// One external service, asked one thing at a time.
pub struct Service {
    name: &'static str,
    base: Url,
    interval: Duration,
    last: Mutex<Option<Instant>>,
}

pub struct Lookup {
    client: Client,
    pub musicbrainz: Service,
    pub cover_art: Service,
    pub lrclib: Service,
    pub lastfm: Service,
    cache: SyncMutex<HashMap<Url, (Instant, Vec<u8>)>>,
}

impl Service {
    fn new(name: &'static str, base: &Url, interval_ms: u64) -> Self {
        Self {
            name,
            base: base.clone(),
            interval: Duration::from_millis(interval_ms),
            last: Mutex::new(None),
        }
    }

    pub fn url(&self, path: &[&str], query: &[(&str, &str)]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("checked when read")
            .pop_if_empty()
            .extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        url
    }

    fn failed(&self, what: &str) -> ApiError {
        ApiError::LookupFailed(format!("{} {what}", self.name))
    }
}

impl Lookup {
    pub fn new(services: &Services) -> anyhow::Result<Self> {
        Ok(Self {
            client: Client::builder()
                .timeout(PATIENCE)
                .redirect(reqwest::redirect::Policy::limited(5))
                .build()?,
            musicbrainz: Service::new("MusicBrainz", &services.musicbrainz, 1100),
            cover_art: Service::new("The Cover Art Archive", &services.cover_art, 500),
            lrclib: Service::new("LRCLIB", &services.lrclib, 300),
            lastfm: Service::new("Last.fm", &services.lastfm, 300),
            cache: Default::default(),
        })
    }

    /// `None` if the service has no such thing.
    pub async fn json<T: DeserializeOwned>(
        &self,
        service: &Service,
        url: Url,
        contact: &str,
    ) -> Result<Option<T>, ApiError> {
        let known = self.cached(&url);
        let bytes = match known {
            Some(bytes) => bytes,
            None => match self.bytes(service, url.clone(), contact).await? {
                Some(bytes) => bytes,
                None => return Ok(None),
            },
        };
        let value = serde_json::from_slice(&bytes).map_err(|error| {
            tracing::warn!(%error, service = service.name, "unexpected reply");
            service.failed("sent an unexpected reply.")
        })?;
        self.remember(url, bytes);
        Ok(Some(value))
    }

    fn cached(&self, url: &Url) -> Option<Vec<u8>> {
        let cache = self.cache.lock().unwrap();
        let (stored, bytes) = cache.get(url)?;
        (stored.elapsed() < CACHE_LIFETIME).then(|| bytes.clone())
    }

    fn remember(&self, url: Url, bytes: Vec<u8>) {
        let mut cache = self.cache.lock().unwrap();
        if cache.len() >= CACHE_ENTRIES {
            let oldest = cache.iter().min_by_key(|(_, (stored, _))| *stored);
            if let Some(oldest) = oldest.map(|(url, _)| url.clone()) {
                cache.remove(&oldest);
            }
        }
        cache.entry(url).or_insert((Instant::now(), bytes));
    }

    pub async fn bytes(
        &self,
        service: &Service,
        url: Url,
        contact: &str,
    ) -> Result<Option<Vec<u8>>, ApiError> {
        let work = self.request(service, url, contact);
        match tokio::time::timeout(PATIENCE, work).await {
            Ok(result) => result,
            Err(_) => Err(service.failed("is busy. Try again in a moment.")),
        }
    }

    async fn request(
        &self,
        service: &Service,
        url: Url,
        contact: &str,
    ) -> Result<Option<Vec<u8>>, ApiError> {
        // Held throughout, so requests queue up here.
        let mut last = service.last.lock().await;
        for _ in 0..ATTEMPTS {
            if let Some(last) = *last {
                sleep(service.interval.saturating_sub(last.elapsed())).await;
            }
            *last = Some(Instant::now());
            let agent = format!("Cantus/{} ( {contact} )", env!("CARGO_PKG_VERSION"));
            let request = self.client.get(url.clone());
            let response = request.header(header::USER_AGENT, agent).send().await;
            let response = response.map_err(|error| {
                tracing::warn!(error = %error.without_url(), service = service.name, "lookup failed");
                service.failed("cannot be reached.")
            })?;
            match response.status() {
                StatusCode::OK => return self.read(service, response).await.map(Some),
                StatusCode::NOT_FOUND => return Ok(None),
                StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS => {
                    let wait = response.headers().get(header::RETRY_AFTER);
                    let wait = wait.and_then(|value| value.to_str().ok()?.parse().ok());
                    // Their servers are often busy for a few seconds.
                    sleep(Duration::from_secs(wait.unwrap_or(2).max(1))).await;
                }
                status => {
                    tracing::warn!(%status, service = service.name, "lookup refused");
                    return Err(service.failed("refused the request."));
                }
            }
        }
        Err(service.failed("is busy. Try again in a moment."))
    }

    async fn read(&self, service: &Service, mut response: Response) -> Result<Vec<u8>, ApiError> {
        let mut bytes = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if bytes.len() + chunk.len() <= MAX_REPLY => {
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => return Ok(bytes),
                _ => return Err(service.failed("stopped answering.")),
            }
        }
    }
}

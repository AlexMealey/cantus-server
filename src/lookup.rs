//! Asks MusicBrainz, the Cover Art Archive, LRCLIB and Last.fm about music. All requests
//! come from the server, because MusicBrainz allows one per second per address
//! and wants to know whom to contact about them.

use std::{
    collections::HashMap,
    path::Path,
    sync::Mutex as SyncMutex,
    time::{Duration, Instant},
};

use anyhow::Context;
use reqwest::{Client, Response, StatusCode, Url, header};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteAutoVacuum, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use tokio::{sync::Mutex, time::sleep};

use crate::{
    auth::{DAY, now},
    config::Services,
    db,
    error::ApiError,
};

const MEMORY_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const MEMORY_ENTRIES: usize = 300;
/// In days. Music that is missing today may be added soon.
const FOUND: i64 = 30;
const MISSING: i64 = 7;
const STORED_ENTRIES: i64 = 5000;
const ATTEMPTS: usize = 5;
/// Less than the web app waits.
pub const PATIENCE: Duration = Duration::from_secs(18);
const MAX_REPLY: usize = 8 << 20;

/// Where replies are kept.
#[derive(Clone, Copy, PartialEq)]
enum Keep {
    /// In `lookup.db`
    Stored,
    /// There too if nothing was found, otherwise in memory
    MissingStored,
    /// In memory for a day, and nowhere else
    Memory,
}

/// One external service, asked one thing at a time.
pub struct Service {
    name: &'static str,
    base: Url,
    interval: Duration,
    keep: Keep,
    /// When the next request may go out
    next: Mutex<Instant>,
}

/// What a service said. `None` if it has no such thing.
type Reply = Option<Vec<u8>>;

/// Leaves out what is not used.
type Tidy<'a> = &'a (dyn Fn(Vec<u8>) -> Result<Vec<u8>, ApiError> + Sync);

pub struct Lookup {
    client: Client,
    pub musicbrainz: Service,
    pub cover_art: Service,
    pub lrclib: Service,
    pub lastfm: Service,
    memory: SyncMutex<HashMap<Url, (Instant, Reply)>>,
    /// Separate from the library, so that it is not in every backup
    stored: SqlitePool,
}

impl Service {
    fn new(name: &'static str, base: &Url, interval_ms: u64, keep: Keep) -> Self {
        // The limits are those of the public services, not of a mirror on this computer.
        let own = matches!(base.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        Self {
            name,
            base: base.clone(),
            interval: Duration::from_millis(if own { 20 } else { interval_ms }),
            keep,
            next: Mutex::new(Instant::now()),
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

    fn busy(&self) -> ApiError {
        self.failed("is busy. Try again in a moment.")
    }
}

/// Opens the stored replies. Losing them does no harm.
async fn open(path: &Path) -> anyhow::Result<SqlitePool> {
    let options = db::options(path)
        .create_if_missing(true)
        .auto_vacuum(SqliteAutoVacuum::Full)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS replies (
            url       TEXT    PRIMARY KEY,
            body      BLOB,  -- NULL if there is no such thing
            forget_at INTEGER NOT NULL
        ) STRICT",
    )
    .execute(&pool)
    .await?;
    Ok(pool)
}

/// Whether a list has nothing in it, such as `{"releases":[]}`
fn is_empty(reply: &Reply) -> bool {
    reply
        .as_ref()
        .is_none_or(|body| body.len() < 20 && body.windows(2).any(|part| part == b"[]"))
}

impl Lookup {
    pub async fn new(services: &Services, data_dir: &Path) -> anyhow::Result<Self> {
        let path = data_dir.join("lookup.db");
        let stored = match open(&path).await {
            Ok(stored) => stored,
            Err(error) => {
                tracing::warn!(%error, "starting over with stored lookups");
                for end in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(data_dir.join(format!("lookup.db{end}")));
                }
                open(&path).await.context("cannot store lookups")?
            }
        };
        Ok(Self {
            client: Client::builder()
                .timeout(PATIENCE)
                .redirect(reqwest::redirect::Policy::limited(5))
                .build()?,
            // Half of the one request per second that it allows
            musicbrainz: Service::new("MusicBrainz", &services.musicbrainz, 2000, Keep::Stored),
            cover_art: Service::new(
                "The Cover Art Archive",
                &services.cover_art,
                500,
                Keep::Stored,
            ),
            // Half of about 90 requests per minute. Found lyrics are stored with the song.
            lrclib: Service::new("LRCLIB", &services.lrclib, 1350, Keep::MissingStored),
            lastfm: Service::new("Last.fm", &services.lastfm, 300, Keep::Memory),
            memory: Default::default(),
            stored,
        })
    }

    /// `None` if the service has no such thing.
    pub async fn json<T: Serialize + DeserializeOwned>(
        &self,
        service: &Service,
        url: Url,
        contact: &str,
    ) -> Result<Option<T>, ApiError> {
        let unexpected = |error| {
            tracing::warn!(%error, service = service.name, "unexpected reply");
            service.failed("sent an unexpected reply.")
        };
        let tidy = |body: Vec<u8>| {
            let value: T = serde_json::from_slice(&body).map_err(unexpected)?;
            serde_json::to_vec(&value).map_err(unexpected)
        };
        let reply = self.ask(service, url, contact, Some(&tidy)).await?;
        reply
            .map(|body| serde_json::from_slice(&body).map_err(unexpected))
            .transpose()
    }

    /// A small file, which is kept like other replies.
    pub async fn small_file(
        &self,
        service: &Service,
        url: Url,
        contact: &str,
    ) -> Result<Reply, ApiError> {
        self.ask(service, url, contact, Some(&Ok)).await
    }

    /// A file for the caller to keep. Only remembers if there is none.
    pub async fn file(
        &self,
        service: &Service,
        url: Url,
        contact: &str,
    ) -> Result<Reply, ApiError> {
        self.ask(service, url, contact, None).await
    }

    async fn ask(
        &self,
        service: &Service,
        url: Url,
        contact: &str,
        tidy: Option<Tidy<'_>>,
    ) -> Result<Reply, ApiError> {
        if let Some(known) = self.known(service, &url).await {
            return Ok(known);
        }
        let work = self.request(service, url, contact, tidy);
        match tokio::time::timeout(PATIENCE, work).await {
            Ok(result) => result,
            Err(_) => Err(service.busy()),
        }
    }

    async fn known(&self, service: &Service, url: &Url) -> Option<Reply> {
        if service.keep != Keep::Stored {
            let memory = self.memory.lock().unwrap();
            if let Some((stored, reply)) = memory.get(url)
                && stored.elapsed() < MEMORY_LIFETIME
            {
                return Some(reply.clone());
            }
        }
        if service.keep == Keep::Memory {
            return None;
        }
        sqlx::query_scalar("SELECT body FROM replies WHERE url = ? AND forget_at > ?")
            .bind(url.as_str())
            .bind(now())
            .fetch_optional(&self.stored)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "cannot read stored lookups");
                None
            })
    }

    async fn remember(&self, service: &Service, url: &Url, reply: &Reply) {
        let missing = is_empty(reply);
        if service.keep == Keep::Memory || service.keep == Keep::MissingStored && !missing {
            let mut memory = self.memory.lock().unwrap();
            if memory.len() >= MEMORY_ENTRIES {
                let oldest = memory.iter().min_by_key(|(_, (stored, _))| *stored);
                if let Some(oldest) = oldest.map(|(url, _)| url.clone()) {
                    memory.remove(&oldest);
                }
            }
            memory.insert(url.clone(), (Instant::now(), reply.clone()));
            return;
        }
        let days = if missing { MISSING } else { FOUND };
        let stored = sqlx::query("INSERT OR REPLACE INTO replies VALUES (?, ?, ?)")
            .bind(url.as_str())
            .bind(reply)
            .bind(now() + days * DAY)
            .execute(&self.stored)
            .await;
        if let Err(error) = stored {
            tracing::warn!(%error, "cannot store a lookup");
        }
    }

    /// Makes room in the stored replies.
    pub async fn clean_up(&self) -> sqlx::Result<()> {
        sqlx::query(
            "DELETE FROM replies WHERE forget_at <= ? OR url IN
                (SELECT url FROM replies ORDER BY forget_at DESC LIMIT -1 OFFSET ?)",
        )
        .bind(now())
        .bind(STORED_ENTRIES)
        .execute(&self.stored)
        .await?;
        Ok(())
    }

    async fn request(
        &self,
        service: &Service,
        url: Url,
        contact: &str,
        tidy: Option<Tidy<'_>>,
    ) -> Result<Reply, ApiError> {
        let deadline = Instant::now() + PATIENCE;
        // Held throughout, so requests queue up here.
        let mut next = service.next.lock().await;
        // Someone else may have asked the same thing meanwhile.
        if let Some(known) = self.known(service, &url).await {
            return Ok(known);
        }
        for _ in 0..ATTEMPTS {
            if *next > deadline {
                break;
            }
            sleep(next.saturating_duration_since(Instant::now())).await;
            *next = Instant::now() + service.interval;
            let agent = format!("Cantus/{} ( {contact} )", env!("CARGO_PKG_VERSION"));
            let request = self.client.get(url.clone());
            let response = request.header(header::USER_AGENT, agent).send().await;
            let response = response.map_err(|error| {
                tracing::warn!(error = %error.without_url(), service = service.name, "lookup failed");
                service.failed("cannot be reached.")
            })?;
            match response.status() {
                StatusCode::OK => {
                    let mut body = self.read(service, response).await?;
                    if let Some(tidy) = tidy {
                        body = tidy(body)?;
                    }
                    let reply = Some(body);
                    if tidy.is_some() {
                        self.remember(service, &url, &reply).await;
                    }
                    return Ok(reply);
                }
                StatusCode::NOT_FOUND => {
                    self.remember(service, &url, &None).await;
                    return Ok(None);
                }
                // Nothing it could know, such as a song of several hours
                StatusCode::BAD_REQUEST => return Ok(None),
                StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS => {
                    let wait = response.headers().get(header::RETRY_AFTER);
                    let wait = wait.and_then(|value| value.to_str().ok()?.parse().ok());
                    // Their servers are often busy for a few seconds. This counts for everyone
                    // who asks, also if this person gives up. The rest is chance, so that many
                    // servers do not come back at the same moment.
                    let wait = Duration::from_secs(wait.unwrap_or(2).clamp(1, DAY as u64));
                    let chance = getrandom::u32().unwrap_or(0) % 500;
                    *next = Instant::now() + wait + Duration::from_millis(chance.into());
                }
                status => {
                    tracing::warn!(%status, service = service.name, "lookup refused");
                    return Err(service.failed("refused the request."));
                }
            }
        }
        Err(service.busy())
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

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{Router, extract::Request, http::StatusCode, response::IntoResponse};
    use serde_json::{Value, json};

    use super::*;

    /// A service that counts requests. Paths decide the answer.
    async fn service(asked: Arc<AtomicUsize>) -> Url {
        let app = Router::new().fallback(move |request: Request| async move {
            asked.fetch_add(1, Ordering::SeqCst);
            match request.uri().path() {
                "/missing" => StatusCode::NOT_FOUND.into_response(),
                "/later" => {
                    (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")]).into_response()
                }
                _ => axum::Json(json!({"a": 1})).into_response(),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{address}").parse().unwrap()
    }

    async fn lookup(base: &Url, folder: &Path) -> Lookup {
        let services = Services {
            musicbrainz: base.clone(),
            cover_art: base.clone(),
            lrclib: base.clone(),
            lastfm: base.clone(),
        };
        Lookup::new(&services, folder).await.unwrap()
    }

    #[test]
    fn public_services_get_half_of_what_they_allow() {
        let folder = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let public = "https://service.example".parse().unwrap();
        let lookup = runtime.block_on(lookup(&public, folder.path()));
        assert!(lookup.lrclib.interval >= Duration::from_secs(60) / 45);
        assert!(lookup.musicbrainz.interval >= Duration::from_secs(2));
    }

    #[tokio::test]
    async fn requests_keep_their_distance_and_are_not_repeated() {
        let asked = Arc::new(AtomicUsize::new(0));
        let base = service(asked.clone()).await;
        let folder = tempfile::tempdir().unwrap();
        let mut lookup = lookup(&base, folder.path()).await;
        lookup.musicbrainz.interval = Duration::from_millis(200);
        let started = Instant::now();
        let ask = |path: &'static str| {
            let url = lookup.musicbrainz.url(&[path], &[]);
            lookup.json::<Value>(&lookup.musicbrainz, url, "x")
        };
        let (a, b, c, d) = tokio::join!(ask("one"), ask("one"), ask("two"), ask("missing"));
        assert_eq!(a.unwrap(), b.unwrap());
        assert!(c.unwrap().is_some());
        assert_eq!(d.unwrap(), None);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert!(started.elapsed() >= Duration::from_millis(400));
        assert_eq!(ask("missing").await.unwrap(), None);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn everyone_waits_when_a_service_says_so() {
        let asked = Arc::new(AtomicUsize::new(0));
        let base = service(asked.clone()).await;
        let folder = tempfile::tempdir().unwrap();
        let lookup = lookup(&base, folder.path()).await;
        for path in ["later", "one"] {
            let url = lookup.lrclib.url(&[path], &[]);
            let started = Instant::now();
            let reply = lookup.json::<Value>(&lookup.lrclib, url, "x").await;
            assert!(matches!(reply, Err(ApiError::LookupFailed(_))), "{path}");
            assert!(started.elapsed() < Duration::from_secs(5), "{path}");
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn replies_survive_a_restart_except_those_of_lastfm() {
        let asked = Arc::new(AtomicUsize::new(0));
        let base = service(asked.clone()).await;
        let folder = tempfile::tempdir().unwrap();
        for expected in [6, 8] {
            let lookup = lookup(&base, folder.path()).await;
            for service in [&lookup.musicbrainz, &lookup.lrclib, &lookup.lastfm] {
                for path in ["found", "missing"] {
                    let url = service.url(&[path], &[("from", service.name)]);
                    let _ = lookup.json::<Value>(service, url, "x").await.unwrap();
                }
            }
            // The second time: both of Last.fm, and lyrics that were found.
            assert_eq!(
                asked.load(Ordering::SeqCst),
                expected + (expected == 8) as usize
            );
            let stored: Vec<String> = sqlx::query_scalar("SELECT url FROM replies")
                .fetch_all(&lookup.stored)
                .await
                .unwrap();
            assert_eq!(stored.len(), 3);
            assert!(!stored.iter().any(|url| url.contains("Last")));
            lookup.stored.close().await;
        }
        // Whatever is in the file, the server starts.
        std::fs::write(folder.path().join("lookup.db"), "no database at all").unwrap();
        lookup(&base, folder.path()).await;
    }
}

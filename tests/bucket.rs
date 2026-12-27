//! Originals in a bucket. Uses a small imitation of S3, or a real one if
//! `CANTUS_TEST_S3_ENDPOINT` is set: with the bucket `cantus-test`, the region
//! `us-east-1`, and `cantus-test` as the access key and `cantus-secret` as the secret.
//! The tests share its files, so then run them with `--test-threads 1`.

mod common;

use std::{
    collections::HashMap,
    future::Future,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use cantus_server::{
    backup,
    config::Config,
    library::{bucket::key, hex},
    s3::{Fetched, Settings, Storage},
    server,
};
use common::{Device, PASSWORD, PNG, Server, device, fixture};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

#[derive(Default)]
struct Fake {
    files: Mutex<HashMap<String, (HeaderMap, Bytes)>>,
    down: AtomicBool,
    keep: AtomicBool,
}

async fn answer(
    State(fake): State<Arc<Fake>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if fake.down.load(Ordering::SeqCst) {
        let reason = "<Error><Code>SlowDown</Code></Error>";
        return (StatusCode::SERVICE_UNAVAILABLE, reason).into_response();
    }
    let signed = |text: &str| text.contains("Signature=") && text.contains("cantus-test");
    let known = match headers.get(header::AUTHORIZATION) {
        Some(value) => signed(value.to_str().unwrap()),
        None => method == Method::GET && uri.query().is_some_and(signed),
    };
    if !known {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut files = fake.files.lock().unwrap();
    let path = uri.path().to_owned();
    match method {
        Method::PUT => {
            if headers["x-amz-content-sha256"] != hex(&Sha256::digest(&body)).as_str() {
                return StatusCode::BAD_REQUEST.into_response();
            }
            files.insert(path, (headers, body));
            StatusCode::OK.into_response()
        }
        Method::GET
            if uri
                .query()
                .is_some_and(|query| query.starts_with("list-type=2")) =>
        {
            let prefix = uri.query().unwrap().split_once("prefix=").unwrap().1;
            let prefix = format!("/cantus-test/{}", prefix.replace("%2F", "/"));
            let keys = files.keys().filter(|path| path.starts_with(&prefix));
            let keys: String = keys
                .map(|path| path.strip_prefix("/cantus-test/").unwrap())
                .map(|key| format!("<Contents><Key>{key}</Key></Contents>"))
                .collect();
            format!("<ListBucketResult>{keys}</ListBucketResult>").into_response()
        }
        Method::DELETE if fake.keep.load(Ordering::SeqCst) => StatusCode::FORBIDDEN.into_response(),
        Method::DELETE => {
            files.remove(&path);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => match files.get(&path) {
            Some((about, bytes)) => (
                [(header::CONTENT_TYPE, about[header::CONTENT_TYPE].clone())],
                bytes.clone(),
            )
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
    }
}

struct Remote {
    endpoint: String,
    storage: Storage,
    /// Not with a real one
    fake: Option<Arc<Fake>>,
}

const TONES: [&str; 3] = ["tone.flac", "tone.mp3", "tone.m4a"];

fn tone_key(name: &str) -> String {
    let hash = hex(&Sha256::digest(fixture(name)));
    key(&hash, name.split_once('.').unwrap().1)
}

impl Remote {
    async fn new() -> Self {
        let real = std::env::var("CANTUS_TEST_S3_ENDPOINT").ok();
        let (endpoint, fake) = match real {
            Some(endpoint) => (endpoint, None),
            None => {
                let fake = Arc::new(Fake::default());
                let router = Router::new()
                    .fallback(answer)
                    .layer(DefaultBodyLimit::disable())
                    .with_state(fake.clone());
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = format!("http://{}", listener.local_addr().unwrap());
                tokio::spawn(async move { axum::serve(listener, router).await });
                (endpoint, Some(fake))
            }
        };
        let storage = Storage::new(&Settings {
            endpoint: endpoint.parse().unwrap(),
            region: "us-east-1".into(),
            bucket: "cantus-test".into(),
            access_key: "cantus-test".into(),
            secret_key: "cantus-secret".into(),
        })
        .unwrap();
        for name in TONES {
            storage.delete(&tone_key(name)).await.unwrap();
        }
        for key in storage.list("backups/").await.unwrap() {
            storage.delete(&key).await.unwrap();
        }
        Self {
            endpoint,
            storage,
            fake,
        }
    }

    async fn open(&self, data: TempDir) -> Server {
        let ffmpeg = std::env::var("CANTUS_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        let settings = [
            ("CANTUS_S3_ENDPOINT", self.endpoint.as_str()),
            ("CANTUS_S3_REGION", "us-east-1"),
            ("CANTUS_S3_BUCKET", "cantus-test"),
            ("CANTUS_S3_ACCESS_KEY", "cantus-test"),
            ("CANTUS_S3_SECRET_KEY", "cantus-secret"),
            ("CANTUS_FFMPEG", &ffmpeg),
        ];
        Server::open_with(data, &settings).await
    }

    async fn start(&self) -> (Server, Device) {
        let server = self.open(TempDir::new().unwrap()).await;
        let input = json!({"setup_token": server.setup_token, "username": "root",
            "password": PASSWORD, "device_name": "Test"});
        let (_, body) = server.call("POST", "/setup", "", input).await;
        (server, device(&body))
    }

    async fn has(&self, name: &str) -> bool {
        self.storage.size(&tone_key(name)).await.unwrap().is_some()
    }
}

/// Lets the worker run until `done`.
async fn work<F: Future<Output = bool>>(server: &Server, done: impl Fn() -> F) {
    let state = &server.state;
    let bucket = state.library.bucket.as_ref().unwrap();
    let finished = async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        () = bucket.work(&state.library, &server.db, state.small.available) => {}
        () = finished => {}
        () = tokio::time::sleep(Duration::from_secs(20)) => {
            let songs: Vec<(String, bool, Option<String>)> = sqlx::query_as(
                "SELECT original, audio_files.in_bucket, coalesce(error, state)
                 FROM audio_files LEFT JOIN small_files ON audio_file_id = id",
            )
            .fetch_all(&server.db)
            .await
            .unwrap();
            panic!("too slow: {songs:?}")
        }
    }
}

async fn moved(server: &Server) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audio_files WHERE in_bucket = 1")
        .fetch_one(&server.db)
        .await
        .unwrap()
}

/// The status, and the address if the song is elsewhere.
async fn play(server: &Server, root: &Device, album: &Value, track: usize) -> (u16, String) {
    let id = album["tracks"][track]["audio"]["id"].as_str().unwrap();
    let token = server.media_token(root).await;
    let address = format!("/api/v1/media/audio/{id}?token={token}");
    let reply = server.raw("GET", &address, &[], Body::empty()).await;
    let link = reply.headers().get(header::LOCATION);
    let link = link.map_or("", |link| link.to_str().unwrap()).to_owned();
    (reply.status().as_u16(), link)
}

#[tokio::test]
async fn published_songs_move_and_play_from_the_bucket() {
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    let image = server
        .raw(
            "POST",
            "/api/v1/images",
            &[
                ("authorization", &format!("Bearer {}", root.access)),
                ("content-type", "image/png"),
            ],
            PNG.into(),
        )
        .await;
    assert_eq!(image.status(), 200);
    let (song, _unpublished) = (
        server.upload(&root, "tone.flac").await,
        server.upload(&root, "tone.mp3").await,
    );
    let (_, album) = server.publish(&root, "One", &[(&song, "One")]).await;
    assert_eq!(play(&server, &root, &album, 0).await.0, 200);

    work(&server, async || {
        moved(&server).await == 1 && server.files("music").len() == 1
    })
    .await;
    assert!(remote.has("tone.flac").await);
    assert!(!remote.has("tone.mp3").await, "not published yet");
    assert_eq!(server.files("images").len(), 1);

    let (status, link) = play(&server, &root, &album, 0).await;
    assert_eq!(status, 307);
    let reply = reqwest::get(&link).await.unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.headers()["content-type"], "audio/flac");
    assert_eq!(reply.bytes().await.unwrap(), fixture("tone.flac"));
    let stranger = reqwest::get(link.split_once('?').unwrap().0).await.unwrap();
    assert_eq!(stranger.status(), 403);

    let id = album["tracks"][0]["audio"]["id"].as_str().unwrap();
    let token = server.media_token(&root).await;
    let address = format!("/api/v1/media/audio/{id}?token={token}");
    let script = [("sec-fetch-mode", "cors")];
    let reply = server.raw("GET", &address, &script, Body::empty()).await;
    let other = reply.headers()[header::LOCATION].to_str().unwrap();
    assert_ne!(other, link, "not from the player's cache");
    assert_eq!(reqwest::get(other).await.unwrap().status(), 200);
    let address = format!("/api/v1/media/audio/{id}?token=x");
    let refused = server.raw("GET", &address, &[], Body::empty()).await;
    assert_eq!(refused.status(), 401);

    // The same song again is recognised, and not stored twice.
    let again = server.upload(&root, "tone.flac").await;
    assert_eq!(again["state"], "ready", "{again}");
    assert_eq!(server.files("music").len(), 1);
}

#[tokio::test]
async fn songs_stay_while_someone_listens() {
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    let (album, _) = server.album(&root).await;
    let id = album["tracks"][0]["audio"]["id"].as_str().unwrap();
    let token = server.media_token(&root).await;
    let address = format!("/api/v1/media/audio/{id}?token={token}");
    let player = [("sec-fetch-dest", "audio"), ("range", "bytes=0-")];
    let reply = server.raw("GET", &address, &player, Body::empty()).await;
    assert_eq!(reply.status(), 206);

    work(&server, async || moved(&server).await == 2).await;
    let state = &server.state;
    let bucket = state.library.bucket.as_ref().unwrap();
    let round = bucket.work(&state.library, &server.db, state.small.available);
    let _ = tokio::time::timeout(Duration::from_millis(500), round).await;
    assert_eq!(moved(&server).await, 2);
    assert_eq!(server.files("music").len(), 1);
    // The next part comes from the same file.
    let player = [("sec-fetch-dest", "audio"), ("range", "bytes=100-")];
    let reply = server.raw("GET", &address, &player, Body::empty()).await;
    assert_eq!(reply.status(), 206);

    state.library.stop_playing();
    work(&server, async || {
        moved(&server).await == 3 && server.files("music").is_empty()
    })
    .await;
    assert_eq!(play(&server, &root, &album, 0).await.0, 307);
}

#[tokio::test]
async fn deleted_songs_leave_the_bucket_with_the_trash() {
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    let (album, _) = server.album(&root).await;
    work(&server, async || moved(&server).await == 3).await;

    assert_eq!(server.delete(&root, &album).await, 204);
    server.state.clean_up().await;
    let changes = server.get(&root, "/changes").await;
    let path = format!("/changes/{}/undo", changes[0]["id"]);
    let (status, reply) = server.call("POST", &path, &root.access, Value::Null).await;
    assert!(status < 300, "{reply}");
    assert_eq!(play(&server, &root, &album, 0).await.0, 307);

    server.delete(&root, &album).await;
    server.empty_trash().await;
    // Uploaded again before the bucket's copy is deleted.
    let song = server.upload(&root, "tone.mp3").await;
    let (_, album) = server.publish(&root, "Again", &[(&song, "Again")]).await;
    let left = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM bucket_leftovers")
            .fetch_one(&server.db)
            .await
            .unwrap()
    };
    assert_eq!(left().await, 6, "with their smaller copies");
    work(&server, async || {
        moved(&server).await == 1 && left().await == 0
    })
    .await;
    assert!(!remote.has("tone.flac").await);
    assert!(!remote.has("tone.m4a").await);
    assert!(remote.has("tone.mp3").await);
    assert_eq!(play(&server, &root, &album, 0).await.0, 307);
}

#[tokio::test]
async fn songs_stay_until_the_bucket_has_them() {
    let remote = Remote::new().await;
    let Some(fake) = &remote.fake else { return };
    let (server, root) = remote.start().await;
    fake.down.store(true, Ordering::SeqCst);
    let (album, _) = server.album(&root).await;
    let tried = async || {
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM bucket_leftovers")
            .fetch_one(&server.db)
            .await
            .unwrap();
        left == 3
    };
    work(&server, tried).await;
    assert_eq!(moved(&server).await, 0);
    assert_eq!(server.files("music").len(), 3);
    assert_eq!(play(&server, &root, &album, 0).await.0, 200);

    // Damaged on this disk: the others move, and this one is not lost.
    let hash = hex(&Sha256::digest(fixture("tone.flac")));
    let path = server.state.library.audio_path(&hash, "flac");
    std::fs::write(&path, "damaged").unwrap();
    fake.down.store(false, Ordering::SeqCst);
    work(&server, async || {
        moved(&server).await == 2 && server.files("music").len() == 1
    })
    .await;
    assert!(path.exists());
    assert!(!remote.has("tone.flac").await);
}

#[tokio::test]
async fn single_problems_do_not_stop_the_others() {
    let remote = Remote::new().await;
    let Some(fake) = &remote.fake else { return };
    let (server, root) = remote.start().await;
    // Nothing can be deleted from the bucket.
    fake.keep.store(true, Ordering::SeqCst);
    sqlx::query("INSERT INTO bucket_leftovers VALUES ('00', 'flac')")
        .execute(&server.db)
        .await
        .unwrap();
    // More unreadable files here than failures are accepted from the bucket
    server.album(&root).await;
    let files = server.files("music");
    for path in &files {
        std::fs::remove_file(path).unwrap();
        std::fs::create_dir(path).unwrap();
    }
    let mut other = fixture("tone.mp3");
    *other.last_mut().unwrap() ^= 1;
    let (_, location) = server.create_upload(&root, "last.mp3", other.len()).await;
    server.send(&root, &location, 0, other.into()).await;
    let last = server.info(&root, &location).await.1;
    assert_eq!(last["state"], "ready", "{last}");
    let (_, other) = server.publish(&root, "Last", &[(&last, "Last")]).await;
    work(&server, async || moved(&server).await == 1).await;
    assert_eq!(play(&server, &root, &other, 0).await.0, 307);
    assert!(files.iter().all(|path| path.is_dir()));
}

#[tokio::test]
async fn an_interrupted_move_is_finished_after_a_restart() {
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    server.album(&root).await;
    work(&server, async || {
        moved(&server).await == 3 && server.files("music").is_empty()
    })
    .await;

    // One was not deleted here, and the bucket lost another before that.
    let put_back = |name: &str| {
        let path = server.data.path().join(tone_key(name));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, fixture(name)).unwrap();
    };
    put_back("tone.flac");
    put_back("tone.mp3");
    remote.storage.delete(&tone_key("tone.mp3")).await.unwrap();
    server.db.close().await;
    let server = remote.open(server.data).await;
    work(&server, async || {
        remote.has("tone.mp3").await
            && moved(&server).await == 3
            && server.files("music").is_empty()
    })
    .await;
    assert!(remote.has("tone.flac").await);
}

#[tokio::test]
async fn older_backups_find_songs_that_moved_since() {
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    let (album, _) = server.album(&root).await;
    let copy = backup::create(server.data.path()).await.unwrap();
    work(&server, async || {
        moved(&server).await == 3 && server.files("music").is_empty()
    })
    .await;
    let Server { data, db, .. } = server;
    db.close().await;

    let name = copy.to_str().unwrap();
    let restored = backup::restore(data.path(), name, None).await.unwrap();
    assert_eq!(restored.missing.len(), 3, "without the bucket");
    remote.storage.delete(&tone_key("tone.m4a")).await.unwrap();
    let restored = backup::restore(data.path(), name, Some(&remote.storage));
    let restored = restored.await.unwrap();
    assert!(restored.bucket_error.is_none());
    assert_eq!(restored.missing, [data.path().join(tone_key("tone.m4a"))]);

    let server = remote.open(data).await;
    let (_, body) = server.login("root", PASSWORD).await;
    let root = device(&body);
    assert_eq!(moved(&server).await, 0);
    assert_eq!(play(&server, &root, &album, 0).await.0, 307, "at once");
    work(&server, async || moved(&server).await == 2).await;
    assert_eq!(play(&server, &root, &album, 0).await.0, 307);
}

/// Copies backups until the bucket has exactly these, given by their day in January.
async fn copy_backups(remote: &Remote, server: &Server, days: std::ops::RangeInclusive<u32>) {
    let expected: Vec<_> = days
        .map(|day| format!("backups/cantus-2026-01-{day:02}.db"))
        .collect();
    let finished = async {
        loop {
            let mut found = remote
                .storage
                .list("backups/cantus-")
                .await
                .unwrap_or_default();
            found.sort();
            if found == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let bucket = server.state.library.bucket.as_ref().unwrap();
    tokio::select! {
        () = bucket.copy_backups(&server.state.backups) => {}
        () = finished => {}
        () = tokio::time::sleep(Duration::from_secs(20)) => panic!("too slow: {expected:?}"),
    }
}

/// Makes the nightly backup of a day in January.
async fn night(server: &Server, day: u32) {
    // 2026-01-01 at 04:00 UTC
    let time = 1_767_240_000 + i64::from(day - 1) * 24 * 60 * 60;
    assert!(
        server
            .state
            .backups
            .nightly(&server.db, time)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn nightly_backups_are_copied_and_old_ones_removed() {
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    server.album(&root).await;
    // Neither is a nightly backup: one stays here, and one stays there.
    backup::create(server.data.path()).await.unwrap();
    let own = server.data.path().join("own");
    std::fs::write(&own, "own").unwrap();
    let hash = hex(&Sha256::digest(b"own"));
    let put = remote
        .storage
        .put("backups/own.db", &own, &hash, "text/plain");
    put.await.unwrap();

    night(&server, 1).await;
    night(&server, 2).await;
    copy_backups(&remote, &server, 1..=2).await;
    for day in 3..=16 {
        night(&server, day).await;
    }
    copy_backups(&remote, &server, 3..=16).await;
    assert_eq!(remote.storage.list("backups/").await.unwrap().len(), 15);

    // A new machine keeps what the lost one copied, and can go back to it.
    let (new, _) = remote.start().await;
    night(&new, 17).await;
    copy_backups(&remote, &new, 4..=17).await;
    let Server { data, db, .. } = new;
    db.close().await;
    let name = "cantus-2026-01-16.db";
    let here = server.state.backups.path(name);
    let copy = data.path().join("backups").join(name);
    let hash = hex(&Sha256::digest(std::fs::read(here).unwrap()));
    let key = format!("backups/{name}");
    let fetched = remote.storage.get(&key, &copy, &hash);
    assert_eq!(fetched.await.unwrap(), Fetched::Whole);
    let restored = backup::restore(data.path(), name, Some(&remote.storage));
    let restored = restored.await.unwrap();
    assert_eq!((restored.accounts, restored.songs), (1, 3));
}

#[tokio::test]
async fn backups_are_copied_when_the_bucket_is_back() {
    let remote = Remote::new().await;
    let Some(fake) = &remote.fake else { return };
    let (server, _) = remote.start().await;
    fake.down.store(true, Ordering::SeqCst);
    night(&server, 1).await;
    let bucket = server.state.library.bucket.as_ref().unwrap();
    let recover = async {
        // Fails once, and then waits for five minutes or another backup.
        tokio::time::sleep(Duration::from_millis(200)).await;
        fake.down.store(false, Ordering::SeqCst);
        night(&server, 2).await;
        server.state.library.wake_backups();
        while remote.storage.list("backups/").await.unwrap().len() != 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        () = bucket.copy_backups(&server.state.backups) => {}
        () = recover => {}
        () = tokio::time::sleep(Duration::from_secs(20)) => panic!("too slow"),
    }
}

#[tokio::test]
async fn the_bucket_can_be_given_up() {
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    let (album, _) = server.album(&root).await;
    work(&server, async || {
        moved(&server).await == 3 && server.files("music").is_empty()
    })
    .await;
    let Server { data, db, .. } = server;
    db.close().await;

    let config = Config::from_lookup(|key| {
        (key == "CANTUS_DATA_DIR").then(|| data.path().to_str().unwrap().into())
    })
    .unwrap();
    let error = server::build(&config).await.err().unwrap().to_string();
    assert!(error.starts_with("3 songs are in a bucket"), "{error}");

    // The third is lost.
    for &name in &TONES[..2] {
        let path = data.path().join(tone_key(name));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let hash = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let copied = remote.storage.get(&tone_key(name), &path, &hash).await;
        assert_eq!(copied.unwrap(), Fetched::Whole);
    }
    let server = Server::open(data).await;
    assert_eq!(moved(&server).await, 0);
    assert_eq!(play(&server, &root, &album, 0).await.0, 200);
}

fn ffmpeg() -> Option<String> {
    let program = std::env::var("CANTUS_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
    if Command::new(&program).arg("-version").output().is_ok() {
        return Some(program);
    }
    eprintln!("SKIPPED: no ffmpeg. Set CANTUS_TEST_FFMPEG to its path.");
    None
}

/// Three seconds, which are worth a smaller copy.
fn noise(ffmpeg: &str) -> Vec<u8> {
    let folder = TempDir::new().unwrap();
    let path = folder.path().join("noise.flac");
    let made = Command::new(ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .args(["anoisesrc=d=3:r=44100:a=0.3", "-ac", "2"])
        .arg(&path)
        .status();
    assert!(made.unwrap().success());
    std::fs::read(path).unwrap()
}

async fn upload(server: &Server, root: &Device, bytes: &[u8]) -> Value {
    let (_, location) = server.create_upload(root, "noise.flac", bytes.len()).await;
    server.send(root, &location, 0, bytes.to_vec().into()).await;
    server.info(root, &location).await.1
}

/// Without `keep`, the choice is left out.
async fn publish(server: &Server, root: &Device, song: &Value, keep: Option<bool>) -> Value {
    let mut release = json!({"title": "Loud", "kind": "album", "artists": ["Noise"], "make_smaller": true,
        "tracks": [{"upload_id": song["id"], "disc": 1, "number": 1, "title": "Loud", "artists": ["Noise"]}]});
    if let Some(keep) = keep {
        release["keep_lossless"] = keep.into();
    }
    let (status, album) = server
        .call("POST", "/releases", &root.access, release)
        .await;
    assert_eq!(status, 200, "{album}");
    album
}

/// Lets both workers run until `done`.
async fn shrink<F: Future<Output = bool>>(server: &Server, done: impl Fn() -> F) {
    let state = &server.state;
    tokio::select! {
        () = state.small.work(&state.library, &server.db) => panic!("the worker stopped"),
        () = work(server, done) => {}
    }
}

/// What happened to the only original
async fn original(server: &Server) -> String {
    sqlx::query_scalar("SELECT original FROM audio_files")
        .fetch_one(&server.db)
        .await
        .unwrap()
}

/// The keys of the original and its smaller copy
fn keys(bytes: &[u8]) -> [String; 2] {
    let hash = hex(&Sha256::digest(bytes));
    [key(&hash, "flac"), key(&hash, "opus")]
}

async fn audio(server: &Server, root: &Device, album: &Value) -> Value {
    let id = album["release"]["id"].as_str().unwrap();
    server.get(root, &format!("/releases/{id}")).await["tracks"][0]["audio"].clone()
}

#[tokio::test]
async fn both_files_move_if_originals_are_kept() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    let bytes = noise(&ffmpeg);
    let song = upload(&server, &root, &bytes).await;
    assert_eq!(song["original_optional"], true, "{song}");
    // Older web apps do not say anything, and promise that originals stay.
    let album = publish(&server, &root, &song, None).await;

    let state = &server.state;
    let bucket = state.library.bucket.as_ref().unwrap();
    let alone = bucket.work(&state.library, &server.db, true);
    let _ = tokio::time::timeout(Duration::from_millis(300), alone).await;
    assert_eq!(moved(&server).await, 0, "waits for the smaller copy");

    // The first worker wakes the second.
    let empty = async || {
        moved(&server).await == 1
            && server.files("music").is_empty()
            && server.files("small").is_empty()
    };
    shrink(&server, empty).await;
    assert_eq!(original(&server).await, "keep");
    let found = audio(&server, &root, &album).await;
    assert_eq!(found["format"], "flac");
    let [large, small] = keys(&bytes);
    let size = remote.storage.size(&small).await.unwrap();
    assert_eq!(found["small_size"].as_u64(), size);
    assert_eq!(
        remote.storage.size(&large).await.unwrap(),
        Some(bytes.len() as u64)
    );
    let token = server.media_token(&root).await;
    let id = found["id"].as_str().unwrap();
    let address = format!("/api/v1/media/small/{id}?token={token}");
    let reply = server.raw("GET", &address, &[], Body::empty()).await;
    assert_eq!(reply.status(), 307);
    let link = reply.headers()[header::LOCATION].to_str().unwrap();
    let reply = reqwest::get(link).await.unwrap();
    assert_eq!(reply.headers()["content-type"], "audio/ogg");
    assert!(reply.bytes().await.unwrap().starts_with(b"OggS"));

    // As if it was never made: this uses the original in the bucket.
    let again = "UPDATE small_files SET state = 'waiting', size = NULL, in_bucket = 0";
    sqlx::query(again).execute(&server.db).await.unwrap();
    remote.storage.delete(&small).await.unwrap();
    shrink(&server, async || {
        remote.storage.size(&small).await.unwrap() == size && server.files("small").is_empty()
    })
    .await;
    assert!(server.files("music").is_empty());

    // Damaged in the bucket: given up, so that it does not hold up the others.
    let Some(fake) = &remote.fake else { return };
    fake.files.lock().unwrap().retain(|_, (_, bytes)| {
        let keep = !bytes.starts_with(b"OggS");
        *bytes = Bytes::from_static(b"damaged");
        keep
    });
    sqlx::query(again).execute(&server.db).await.unwrap();
    shrink(&server, async || {
        server.get(&root, "/small-files").await["failed"] == 1
    })
    .await;
}

#[tokio::test]
async fn only_the_smaller_copy_is_kept() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    let bytes = noise(&ffmpeg);
    let [large, small] = keys(&bytes);
    let song = upload(&server, &root, &bytes).await;
    let album = publish(&server, &root, &song, Some(false)).await;
    let early = backup::create(server.data.path()).await.unwrap();
    assert_eq!(play(&server, &root, &album, 0).await.0, 200);
    assert_eq!(audio(&server, &root, &album).await["format"], "flac");

    let done = async || original(&server).await == "gone" && server.files("music").is_empty();
    shrink(&server, done).await;
    assert!(server.files("small").is_empty());
    assert_eq!(remote.storage.size(&large).await.unwrap(), None);
    let size = remote.storage.size(&small).await.unwrap();
    let found = audio(&server, &root, &album).await;
    assert_eq!(found["size"].as_u64(), size, "{found}");
    assert_eq!(
        (&found["format"], &found["small_size"], &found["bit_depth"]),
        (&json!("opus"), &Value::Null, &Value::Null)
    );
    let songs = server.get(&root, "/search?q=Loud").await;
    assert_eq!(songs["songs"][0]["audio"], found);
    let (status, link) = play(&server, &root, &album, 0).await;
    assert_eq!(status, 307);
    let reply = reqwest::get(&link).await.unwrap();
    assert!(reply.bytes().await.unwrap().starts_with(b"OggS"));

    // The bucket lost the copy, and someone brings back the original.
    let path = server.data.path().join(&large);
    let copy = reqwest::get(&link).await.unwrap().bytes().await.unwrap();
    remote.storage.delete(&small).await.unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let Server { data, db, .. } = server;
    db.close().await;
    let server = remote.open(data).await;
    let (_, body) = server.login("root", PASSWORD).await;
    let root = device(&body);
    let bucket = server.state.library.bucket.as_ref().unwrap();
    let alone = bucket.work(&server.state.library, &server.db, true);
    let _ = tokio::time::timeout(Duration::from_millis(500), alone).await;
    assert!(path.is_file(), "the only file left");
    let done = async || original(&server).await == "gone" && !path.exists();
    shrink(&server, done).await;
    let size = remote.storage.size(&small).await.unwrap();
    assert_eq!(size, Some(copy.len() as u64));
    let found = audio(&server, &root, &album).await;

    // The same original is recognised, although it is not stored any more.
    let again = upload(&server, &root, &bytes).await;
    assert_eq!(again["existing"]["title"], "Loud", "{again}");
    assert_eq!(again["original_optional"], false);
    assert!(server.files("music").is_empty());

    // A backup from before that finds the smaller copy.
    let Server { data, db, .. } = server;
    db.close().await;
    let name = early.to_str().unwrap();
    let restored = backup::restore(data.path(), name, Some(&remote.storage));
    assert!(restored.await.unwrap().missing.is_empty());
    let server = remote.open(data).await;
    let (_, body) = server.login("root", PASSWORD).await;
    let root = device(&body);
    assert_eq!(original(&server).await, "drop");
    let done = async || original(&server).await == "gone";
    shrink(&server, done).await;
    assert_eq!(audio(&server, &root, &album).await, found);
    assert_eq!(play(&server, &root, &album, 0).await.0, 307);

    // Without the bucket, the smaller copy has to be here.
    let Server { data, db, .. } = server;
    db.close().await;
    let config = Config::from_lookup(|key| {
        (key == "CANTUS_DATA_DIR").then(|| data.path().to_str().unwrap().into())
    })
    .unwrap();
    assert!(server::build(&config).await.is_err());
    let path = data.path().join(&small);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let copy = reqwest::get(&link).await.unwrap().bytes().await.unwrap();
    std::fs::write(&path, &copy).unwrap();
    let server = Server::open(data).await;
    assert_eq!(play(&server, &root, &album, 0).await.0, 200);
    server.db.close().await;

    // With it again, the copy moves back, and goes with its song.
    let server = remote.open(server.data).await;
    shrink(&server, async || server.files("small").is_empty()).await;
    assert_eq!(play(&server, &root, &album, 0).await.0, 307);
    assert_eq!(server.delete(&root, &album).await, 204);
    server.empty_trash().await;
    work(&server, async || {
        remote.storage.size(&small).await.unwrap().is_none()
    })
    .await;
}

#[tokio::test]
async fn originals_stay_without_a_smaller_copy() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    let bytes = noise(&ffmpeg);
    let [large, small] = keys(&bytes);
    let song = upload(&server, &root, &bytes).await;
    let album = publish(&server, &root, &song, Some(false)).await;
    assert_eq!(original(&server).await, "drop");

    // Stopped before it was made
    let stop = server.call("DELETE", "/small-files", &root.access, Value::Null);
    assert_eq!(stop.await.0, 204);
    assert_eq!(original(&server).await, "keep");

    // The bucket loses the copy at the last moment.
    for sql in [
        "INSERT INTO small_files (audio_file_id, state, size, in_bucket)
         SELECT id, 'ready', 1000, 1 FROM audio_files",
        "UPDATE audio_files SET original = 'drop'",
    ] {
        sqlx::query(sql).execute(&server.db).await.unwrap();
    }
    work(&server, async || moved(&server).await == 1).await;
    assert_eq!(original(&server).await, "keep");
    assert_eq!(remote.storage.size(&small).await.unwrap(), None);
    assert!(remote.storage.size(&large).await.unwrap().is_some());
    assert_eq!(audio(&server, &root, &album).await["format"], "flac");

    // Part of it cannot be read, which ffmpeg only mentions.
    let mut damaged = noise(&ffmpeg);
    let middle = damaged.len() / 2;
    damaged[middle..middle + 100].fill(0);
    let [large, small] = keys(&damaged);
    let song = upload(&server, &root, &damaged).await;
    publish(&server, &root, &song, Some(false)).await;
    shrink(&server, async || moved(&server).await == 2).await;
    assert!(remote.storage.size(&small).await.unwrap().is_some());
    assert!(remote.storage.size(&large).await.unwrap().is_some());
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM audio_files WHERE original = 'keep'")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(kept, 2);
}

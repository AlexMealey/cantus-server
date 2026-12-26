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
        () = tokio::time::sleep(Duration::from_secs(20)) => panic!("too slow"),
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
    assert_eq!(left().await, 3);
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

#[tokio::test]
async fn smaller_copies_are_made_before_and_after_moving() {
    let program = std::env::var("CANTUS_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
    if Command::new(&program).arg("-version").output().is_err() {
        eprintln!("SKIPPED: no ffmpeg. Set CANTUS_TEST_FFMPEG to its path.");
        return;
    }
    let remote = Remote::new().await;
    let (server, root) = remote.start().await;
    let folder = TempDir::new().unwrap();
    let path = folder.path().join("noise.flac");
    let made = Command::new(&program)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "anoisesrc=d=3:r=44100:a=0.3",
        ])
        .args(["-ac", "2"])
        .arg(&path)
        .status();
    assert!(made.unwrap().success());
    let bytes = std::fs::read(path).unwrap();
    let (_, location) = server.create_upload(&root, "noise.flac", bytes.len()).await;
    server.send(&root, &location, 0, bytes.into()).await;
    let song = server.info(&root, &location).await.1;
    let release = json!({"title": "Loud", "kind": "album", "artists": ["Noise"], "make_smaller": true,
        "tracks": [{"upload_id": song["id"], "disc": 1, "number": 1, "title": "Loud", "artists": ["Noise"]}]});
    let (status, album) = server
        .call("POST", "/releases", &root.access, release)
        .await;
    assert_eq!(status, 200, "{album}");

    let state = &server.state;
    let _ = tokio::time::timeout(
        Duration::from_millis(300),
        state
            .library
            .bucket
            .as_ref()
            .unwrap()
            .work(&state.library, &server.db, true),
    )
    .await;
    assert_eq!(moved(&server).await, 0, "waits for the smaller copy");

    // Both at once: the first wakes the second.
    let ready = async || server.get(&root, "/small-files").await["ready"] == 1;
    let both = async || {
        work(&server, async || {
            ready().await && moved(&server).await == 1 && server.files("music").is_empty()
        })
        .await
    };
    tokio::select! {
        () = state.small.work(&state.library, &server.db) => panic!("the worker stopped"),
        () = both() => {}
    }

    // Lost, so it is made again from the original in the bucket.
    std::fs::remove_file(&server.files("small")[0]).unwrap();
    tokio::select! {
        () = state.small.work(&state.library, &server.db) => panic!("the worker stopped"),
        () = async {
            while server.files("small").len() != 1 || !ready().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => {}
        () = tokio::time::sleep(Duration::from_secs(20)) => panic!("too slow"),
    }
    assert!(server.files("music").is_empty());

    // Damaged in the bucket: given up, so that it does not hold up the others.
    let Some(fake) = &remote.fake else { return };
    for (_, bytes) in fake.files.lock().unwrap().values_mut() {
        *bytes = Bytes::from_static(b"damaged");
    }
    std::fs::remove_file(&server.files("small")[0]).unwrap();
    tokio::select! {
        () = state.small.work(&state.library, &server.db) => panic!("the worker stopped"),
        () = async {
            while server.get(&root, "/small-files").await["failed"] != 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => {}
        () = tokio::time::sleep(Duration::from_secs(20)) => panic!("too slow"),
    }
}

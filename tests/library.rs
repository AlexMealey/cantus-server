//! Uploading, publishing, streaming and deleting, through the HTTP API.

mod common;

use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use base64ct::{Base64, Encoding};
use common::{Device, Server};
use futures_util::stream;
use http_body_util::BodyExt;
use serde_json::{Value, json};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n and some pixels";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .unwrap()
}

impl Server {
    async fn create_upload(&self, device: &Device, name: &str, size: usize) -> (u16, String) {
        let metadata = format!("filename {}", Base64::encode_string(name.as_bytes()));
        let headers = [
            ("authorization", format!("Bearer {}", device.access)),
            ("tus-resumable", "1.0.0".into()),
            ("upload-length", size.to_string()),
            ("upload-metadata", metadata),
        ];
        let headers: Vec<_> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let response = self
            .raw("POST", "/api/v1/uploads", &headers, Body::empty())
            .await;
        let location = response.headers().get("location");
        let location = location
            .map_or("", |value| value.to_str().unwrap())
            .to_owned();
        (response.status().as_u16(), location)
    }

    /// Returns the status and the new offset.
    async fn send(
        &self,
        device: &Device,
        location: &str,
        offset: usize,
        body: Body,
    ) -> (u16, usize) {
        let (token, offset) = (format!("Bearer {}", device.access), offset.to_string());
        let headers = [
            ("authorization", token.as_str()),
            ("tus-resumable", "1.0.0"),
            ("upload-offset", &offset),
            ("content-type", "application/offset+octet-stream"),
        ];
        let response = self.raw("PATCH", location, &headers, body).await;
        let status = response.status().as_u16();
        (status, header(&response, "upload-offset"))
    }

    async fn offset(&self, device: &Device, location: &str) -> usize {
        let token = format!("Bearer {}", device.access);
        let headers = [
            ("authorization", token.as_str()),
            ("tus-resumable", "1.0.0"),
        ];
        header(
            &self.raw("HEAD", location, &headers, Body::empty()).await,
            "upload-offset",
        )
    }

    /// Uploads a whole fixture and returns what the server says about it.
    async fn upload(&self, device: &Device, name: &str) -> Value {
        let bytes = fixture(name);
        let (status, location) = self.create_upload(device, name, bytes.len()).await;
        assert_eq!(status, 201);
        let size = bytes.len();
        assert_eq!(
            self.send(device, &location, 0, bytes.into()).await,
            (204, size)
        );
        self.info(device, &location).await.1
    }

    async fn info(&self, device: &Device, location: &str) -> (u16, Value) {
        let path = location.strip_prefix("/api/v1").unwrap();
        self.call("GET", path, &device.access, Value::Null).await
    }

    async fn publish(
        &self,
        device: &Device,
        title: &str,
        tracks: &[(&Value, &str)],
    ) -> (u16, Value) {
        let tracks: Vec<_> = tracks
            .iter()
            .enumerate()
            .map(|(index, (upload, title))| {
                json!({"upload_id": upload["id"], "disc": 1, "number": index + 1,
                    "title": title, "artists": ["Test  Artist"]})
            })
            .collect();
        let release = json!({"title": title, "kind": "album", "year": 2024,
            "artists": ["test artist"], "tracks": tracks});
        self.call("POST", "/releases", &device.access, release)
            .await
    }

    async fn delete(&self, device: &Device, release: &Value) -> u16 {
        let path = format!("/releases/{}", release["release"]["id"].as_str().unwrap());
        self.call("DELETE", &path, &device.access, Value::Null)
            .await
            .0
    }

    async fn media_token(&self, device: &Device) -> String {
        let (_, body) = self
            .call("GET", "/me/media-token", &device.access, Value::Null)
            .await;
        body["token"].as_str().unwrap().into()
    }

    /// Stored files below a folder of the data directory.
    fn files(&self, folder: &str) -> Vec<PathBuf> {
        fn walk(path: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found)
                } else {
                    found.push(path)
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.data.path().join(folder), &mut found);
        found
    }
}

fn header(response: &axum::response::Response, name: &str) -> usize {
    let value = response.headers().get(name);
    value.map_or(0, |value| value.to_str().unwrap().parse().unwrap())
}

/// A body that delivers `bytes` and then loses its connection.
fn broken(bytes: &[u8]) -> Body {
    let parts = [
        Ok(Bytes::copy_from_slice(bytes)),
        Err(std::io::Error::other("gone")),
    ];
    Body::from_stream(stream::iter(parts))
}

#[tokio::test]
async fn uploads_resume_after_lost_connections_and_restarts() {
    let (server, root) = Server::new().await;
    let bytes = fixture("tone.flac");
    let (_, location) = server.create_upload(&root, "tone.flac", bytes.len()).await;

    let (status, _) = server
        .send(&root, &location, 0, broken(&bytes[..10_000]))
        .await;
    assert_eq!(status, 422);
    assert_eq!(server.offset(&root, &location).await, 10_000);
    assert_eq!(
        server
            .send(&root, &location, 5_000, bytes[5_000..].to_vec().into())
            .await
            .0,
        409
    );
    assert_eq!(server.info(&root, &location).await.1["state"], "receiving");

    server.db.close().await;
    let server = Server::open(server.data).await;
    let rest = bytes[10_000..].to_vec();
    assert_eq!(
        server.send(&root, &location, 10_000, rest.into()).await,
        (204, bytes.len())
    );
    let (_, info) = server.info(&root, &location).await;
    assert_eq!(info["state"], "ready", "{info}");
    assert_eq!(info["filename"], "tone.flac");
    assert_eq!(info["audio"]["format"], "flac");
    assert_eq!(server.offset(&root, &location).await, bytes.len());
    assert!(server.files("uploads").is_empty());
    assert_eq!(std::fs::read(&server.files("music")[0]).unwrap(), bytes);
}

#[tokio::test]
async fn a_file_completed_just_before_a_crash_is_still_checked() {
    let (server, root) = Server::new().await;
    let bytes = fixture("tone.mp3");
    let (_, location) = server.create_upload(&root, "tone.mp3", bytes.len()).await;
    let id = location.rsplit('/').next().unwrap();
    std::fs::write(server.data.path().join("uploads").join(id), &bytes).unwrap();
    assert_eq!(server.info(&root, &location).await.1["state"], "ready");
}

#[tokio::test]
async fn bad_uploads_are_refused() {
    let (server, root) = Server::new().await;
    let ana = server.join(&root, "ana", "listener").await;
    let ben = server.join(&root, "ben", "contributor").await;
    assert_eq!(server.create_upload(&ana, "a.mp3", 10).await.0, 403);
    assert_eq!(server.create_upload(&ben, "a.mp3", 0).await.0, 422);
    assert_eq!(
        server.create_upload(&ben, "a.mp3", 2_000_000_000).await.0,
        413
    );

    // Another person's upload is invisible, even to administrators.
    let (_, location) = server.create_upload(&ben, "../../evil.mp3", 10).await;
    assert_eq!(server.send(&root, &location, 0, "x".into()).await.0, 404);
    assert_eq!(server.info(&root, &location).await.0, 404);

    // More data than announced, and data that is not audio.
    assert_eq!(
        server
            .send(&ben, &location, 0, "x".repeat(11).into())
            .await
            .0,
        413
    );
    assert_eq!(
        server.send(&ben, &location, 0, "not audio!".into()).await.0,
        204
    );
    let (_, info) = server.info(&ben, &location).await;
    assert_eq!(info["state"], "failed");
    assert!(info["error"].as_str().unwrap().contains("FLAC"));
    assert_eq!(
        server.publish(&ben, "Album", &[(&info, "Song")]).await.0,
        422
    );
    assert!(server.files("uploads").is_empty() && server.files("music").is_empty());
}

#[tokio::test]
async fn uploads_need_free_disk_space() {
    let data = tempfile::TempDir::new().unwrap();
    let db = cantus_server::db::open(data.path()).await.unwrap();
    let library = cantus_server::library::Library::open(data.path(), 0, &db)
        .await
        .unwrap();
    assert!(library.has_space(1, 0).unwrap());
    assert!(!library.has_space(1, u64::MAX).unwrap());
    let library = cantus_server::library::Library::open(data.path(), u64::MAX, &db)
        .await
        .unwrap();
    assert!(!library.has_space(1, 0).unwrap());
}

#[tokio::test]
async fn publishing_makes_an_album() {
    let (server, root) = Server::new().await;
    let token = format!("Bearer {}", root.access);
    let headers = [
        ("authorization", token.as_str()),
        ("content-type", "image/png"),
    ];
    let image = server
        .raw("POST", "/api/v1/images", &headers, PNG.into())
        .await;
    let image = image.into_body().collect().await.unwrap().to_bytes();
    let image: Value = serde_json::from_slice(&image).unwrap();
    let html = server
        .raw(
            "POST",
            "/api/v1/images",
            &headers,
            "<script>alert(1)".into(),
        )
        .await;
    assert_eq!(html.status(), 422);

    let first = server.upload(&root, "tone.flac").await;
    let second = server.upload(&root, "tone.m4a").await;
    let release = json!({"title": "  Tones ", "kind": "ep", "year": 2024, "cover_id": image["id"],
        "artists": ["Test Artist", "TEST ARTIST", "Guest"], "tracks": [
        {"upload_id": second["id"], "disc": 2, "number": 1, "title": "Last", "artists": ["Guest"]},
        {"upload_id": first["id"], "disc": 1, "number": 1, "title": "First", "artists": ["test artist"]},
    ]});
    let mut twice = release.clone();
    twice["tracks"][0]["disc"] = 1.into();
    server
        .fails("POST", "/releases", &root.access, twice, "invalid_request")
        .await;

    let (status, album) = server
        .call("POST", "/releases", &root.access, release.clone())
        .await;
    assert_eq!(status, 200, "{album}");
    assert_eq!(album["release"]["title"], "Tones");
    assert_eq!(album["release"]["track_count"], 2);
    assert_eq!(album["release"]["cover_id"], image["id"]);
    let names: Vec<_> = album["release"]["artists"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| &a["name"])
        .collect();
    assert_eq!(names, ["Test Artist", "Guest"]);
    assert_eq!(album["tracks"][0]["title"], "First");
    assert_eq!(album["tracks"][0]["audio"]["format"], "flac");
    assert_eq!(
        album["tracks"][0]["artists"][0]["id"],
        album["release"]["artists"][0]["id"]
    );
    // Uploads are used up.
    server
        .fails(
            "POST",
            "/releases",
            &root.access,
            release,
            "invalid_request",
        )
        .await;

    let ana = server.join(&root, "ana", "listener").await;
    let (_, list) = server
        .call("GET", "/releases?limit=1", &ana.access, Value::Null)
        .await;
    assert_eq!(
        (list["total"].as_i64(), &list["items"][0]),
        (Some(1), &album["release"])
    );
    server
        .fails(
            "GET",
            "/releases?limit=x",
            &ana.access,
            Value::Null,
            "invalid_request",
        )
        .await;
}

#[tokio::test]
async fn a_failed_publish_changes_nothing() {
    let (server, root) = Server::new().await;
    let good = server.upload(&root, "tone.flac").await;
    let (status, _) = server
        .publish(
            &root,
            "Half",
            &[(&good, "One"), (&json!({"id": "x"}), "Two")],
        )
        .await;
    assert_eq!(status, 422);
    let (_, list) = server
        .call("GET", "/releases", &root.access, Value::Null)
        .await;
    assert_eq!(list["total"], 0);
    assert_eq!(
        server.publish(&root, "Whole", &[(&good, "One")]).await.0,
        200
    );
}

#[tokio::test]
async fn the_same_song_on_two_albums_is_stored_once() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let original = server.upload(&root, "tone.flac").await;
    let (_, first) = server
        .publish(&root, "Tones", &[(&original, "First Tone")])
        .await;

    // Another file with other tags, but the same audio.
    let copy = server.upload(&ben, "tone-retagged.flac").await;
    assert_eq!(copy["existing"]["title"], "First Tone");
    assert_eq!(copy["existing"]["releases"], json!(["Tones"]));
    let (_, second) = server
        .publish(&ben, "Best Of", &[(&copy, "First Tone (Live?)")])
        .await;
    assert_eq!(
        second["tracks"][0]["recording_id"],
        first["tracks"][0]["recording_id"]
    );
    assert_eq!(second["tracks"][0]["title"], "First Tone (Live?)");
    assert_eq!(server.files("music").len(), 1);
    let (_, unchanged) = server
        .call(
            "GET",
            &format!("/releases/{}", first["release"]["id"].as_str().unwrap()),
            &root.access,
            Value::Null,
        )
        .await;
    assert_eq!(unchanged["tracks"][0]["title"], "First Tone");

    // The file goes only with the last album that uses it.
    assert_eq!(server.delete(&ben, &first).await, 403);
    assert_eq!(server.delete(&root, &first).await, 204);
    assert_eq!(server.files("music").len(), 1);
    assert_eq!(server.delete(&ben, &second).await, 204);
    assert!(server.files("music").is_empty());
    assert_eq!(server.delete(&ben, &second).await, 404);
    let artists: i64 = sqlx::query_scalar("SELECT count(*) FROM artists")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(artists, 0);
}

#[tokio::test]
async fn two_simultaneous_copies_are_stored_once() {
    let (server, root) = Server::new().await;
    let (a, b) = tokio::join!(
        server.upload(&root, "tone.mp3"),
        server.upload(&root, "tone-retagged.mp3")
    );
    assert_eq!(a["audio"]["id"], b["audio"]["id"]);
    let (status, album) = server
        .publish(&root, "Twice", &[(&a, "One"), (&b, "Two")])
        .await;
    assert_eq!(status, 200, "{album}");
    assert_eq!(server.files("music").len(), 1);
}

#[tokio::test]
async fn abandoned_files_are_removed() {
    let (server, root) = Server::new().await;
    let cancelled = server.upload(&root, "tone.flac").await;
    let path = format!("/uploads/{}", cancelled["id"].as_str().unwrap());
    assert_eq!(
        server
            .call("DELETE", &path, &root.access, Value::Null)
            .await
            .0,
        204
    );
    assert!(server.files("music").is_empty());

    server.upload(&root, "tone.mp3").await;
    let (_, partial) = server.create_upload(&root, "tone.m4a", 100).await;
    server.send(&root, &partial, 0, broken(b"x")).await;
    let kept = server.upload(&root, "tone.flac").await;
    server.publish(&root, "Kept", &[(&kept, "Song")]).await;
    sqlx::query("UPDATE uploads SET updated_at = 0")
        .execute(&server.db)
        .await
        .unwrap();
    server.state.clean_up().await;
    assert_eq!(
        (server.files("uploads").len(), server.files("music").len()),
        (0, 1)
    );
}

#[tokio::test]
async fn streaming_supports_ranges_and_ends_with_the_session() {
    let (server, root) = Server::new().await;
    let upload = server.upload(&root, "tone.flac").await;
    let ana = server.join(&root, "ana", "listener").await;
    let bytes = fixture("tone.flac");
    let token = server.media_token(&ana).await;
    let audio = format!(
        "/api/v1/media/audio/{}",
        upload["audio"]["id"].as_str().unwrap()
    );
    let url = format!("{audio}?token={token}");

    let whole = server.raw("GET", &url, &[], Body::empty()).await;
    assert_eq!(whole.status(), 200);
    assert_eq!(whole.headers()["content-type"], "audio/flac");
    assert_eq!(whole.headers()["accept-ranges"], "bytes");
    assert!(
        whole.headers()["cache-control"]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    assert_eq!(whole.into_body().collect().await.unwrap().to_bytes(), bytes);

    let part = server
        .raw("GET", &url, &[("range", "bytes=100-199")], Body::empty())
        .await;
    assert_eq!(part.status(), 206);
    assert_eq!(
        part.headers()["content-range"],
        format!("bytes 100-199/{}", bytes.len()).as_str()
    );
    assert_eq!(
        part.into_body().collect().await.unwrap().to_bytes(),
        bytes[100..200]
    );
    let beyond = server
        .raw("GET", &url, &[("range", "bytes=9999999-")], Body::empty())
        .await;
    assert_eq!(beyond.status(), 416);

    // Only media tokens open media, and they open nothing else.
    for bad in ["", &ana.access, &format!("{token}0")] {
        let response = server
            .raw("GET", &format!("{audio}?token={bad}"), &[], Body::empty())
            .await;
        assert_eq!(response.status(), 401);
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    assert_eq!(
        server.raw("GET", &audio, &[], Body::empty()).await.status(),
        422
    );
    assert_eq!(server.me(&token).await, 401);
    let outside = format!("/api/v1/media/audio/..%2f..%2fcantus.db?token={token}");
    let missing = server.raw("GET", &outside, &[], Body::empty()).await;
    assert_eq!(missing.status(), 404);

    server
        .call("POST", "/auth/logout", &ana.access, Value::Null)
        .await;
    assert_eq!(
        server.raw("GET", &url, &[], Body::empty()).await.status(),
        401
    );
}

fn titles(list: &Value) -> Vec<&str> {
    let list = list.as_array().unwrap().iter();
    list.map(|item| item["title"].as_str().unwrap()).collect()
}

impl Server {
    async fn get(&self, device: &Device, path: &str) -> Value {
        let (status, body) = self.call("GET", path, &device.access, Value::Null).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    /// An album of three songs; returns it and the songs' IDs.
    async fn album(&self, device: &Device) -> (Value, Vec<String>) {
        let mut uploads = Vec::new();
        for name in ["tone.flac", "tone.mp3", "tone.m4a"] {
            uploads.push(self.upload(device, name).await);
        }
        let songs = ["Déjà Vu", "Back in Time", "NOT \"Alone\""];
        let tracks: Vec<_> = uploads.iter().zip(songs).collect();
        let (status, album) = self.publish(device, "First Light", &tracks).await;
        assert_eq!(status, 200, "{album}");
        let ids = album["tracks"].as_array().unwrap().iter();
        let ids = ids.map(|track| track["recording_id"].as_str().unwrap().to_owned());
        let ids = ids.collect();
        (album, ids)
    }
}

#[tokio::test]
async fn search_ignores_accents_and_follows_changes() {
    let (server, root) = Server::new().await;
    let (album, songs) = server.album(&root).await;

    let found = server.get(&root, "/search?q=DEJA").await;
    assert_eq!(titles(&found["songs"]), ["Déjà Vu"]);
    assert_eq!(found["songs"][0]["album"]["title"], "First Light");
    assert_eq!(found["songs"][0]["audio"]["format"], "flac");
    assert_eq!(found["releases"], json!([]));

    // Words may come from the song, its artist and its album.
    let found = server.get(&root, "/search?q=bac%20test%20light").await;
    assert_eq!(titles(&found["songs"]), ["Back in Time"]);
    let found = server.get(&root, "/search?q=arti").await;
    assert_eq!(found["artists"][0]["name"], "test artist");
    assert_eq!(found["artists"][0]["song_count"], 3);
    assert_eq!(titles(&found["releases"]), ["First Light"]);

    // Search operators are ordinary text.
    for query in ["NOT%20%22alone", "%22", "*", "a%20OR", "name:x", "(", ""] {
        server.get(&root, &format!("/search?q={query}")).await;
    }
    let found = server.get(&root, "/search?q=NOT%20%22alone").await;
    assert_eq!(titles(&found["songs"]), ["NOT \"Alone\""]);

    // One song is also on a second album, so it survives the first.
    let again = server.upload(&root, "tone.flac").await;
    let (_, second) = server.publish(&root, "Best Of", &[(&again, "x")]).await;
    assert_eq!(second["tracks"][0]["recording_id"], songs[0].as_str());
    let found = server.get(&root, "/search?q=best%20vu").await;
    assert_eq!(titles(&found["songs"]), ["Déjà Vu"]);
    assert_eq!(server.delete(&root, &album).await, 204);
    let found = server.get(&root, "/search?q=light").await;
    assert_eq!(found["songs"], json!([]));
    assert_eq!(found["releases"], json!([]));
    let found = server.get(&root, "/search?q=deja").await;
    assert_eq!(found["songs"][0]["album"]["title"], "Best Of");
}

#[tokio::test]
async fn artist_pages_list_albums_and_songs() {
    let (server, root) = Server::new().await;
    server.album(&root).await;
    let page = server.get(&root, "/artists").await;
    assert_eq!(page["total"], 1);
    let id = page["items"][0]["id"].as_str().unwrap();
    let artist = server.get(&root, &format!("/artists/{id}")).await;
    assert_eq!(titles(&artist["releases"]), ["First Light"]);
    assert_eq!(artist["appears_on"], json!([]));
    let songs = ["Back in Time", "Déjà Vu", "NOT \"Alone\""];
    assert_eq!(titles(&artist["songs"]), songs);
    let path = "/artists/nobody";
    server
        .fails("GET", path, &root.access, Value::Null, "not_found")
        .await;
}

#[tokio::test]
async fn playlists_keep_their_order_without_repeats() {
    let (server, root) = Server::new().await;
    let (album, songs) = server.album(&root).await;
    let input = json!({"name": " Road  trip "});
    let (_, list) = server.call("POST", "/playlists", &root.access, input).await;
    assert_eq!(list["name"], "Road trip");
    assert_eq!(list["access"], "owner");
    let path = format!("/playlists/{}", list["id"].as_str().unwrap());

    let add = async |ids: Value| {
        let input = json!({"recording_ids": ids});
        let path = format!("{path}/songs");
        let (status, reply) = server.call("POST", &path, &root.access, input).await;
        assert_eq!(status, 200, "{reply}");
        reply["added"].clone()
    };
    assert_eq!(add(json!([songs[2], songs[0], songs[2], "gone"])).await, 2);
    assert_eq!(add(json!([songs[0], songs[1]])).await, 1);
    let order = async || {
        let details = server.get(&root, &path).await;
        let songs = details["songs"].as_array().unwrap().iter();
        songs
            .map(|song| song["recording_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let [a, b, c] = [songs[0].clone(), songs[1].clone(), songs[2].clone()];
    assert_eq!(order().await, [c.clone(), a.clone(), b.clone()]);

    let put = async |song: &str, after: Value| {
        let path = format!("{path}/songs/{song}/position");
        let input = json!({"after": after});
        server.call("PUT", &path, &root.access, input).await.0
    };
    assert_eq!(put(&b, Value::Null).await, 204);
    assert_eq!(order().await, [b.clone(), c.clone(), a.clone()]);
    assert_eq!(put(&b, json!(c)).await, 204);
    assert_eq!(put(&b, json!(b)).await, 204);
    assert_eq!(order().await, [c.clone(), b.clone(), a.clone()]);
    assert_eq!(put(&b, json!("gone")).await, 404);
    assert_eq!(order().await, [c.clone(), b.clone(), a.clone()]);

    let song = format!("{path}/songs/{b}");
    let (status, _) = server
        .call("DELETE", &song, &root.access, Value::Null)
        .await;
    assert_eq!(status, 204);
    assert_eq!(add(json!([b])).await, 1);
    assert_eq!(order().await, [c, a, b]);

    let change = json!({"accent": "#FF8800", "description": "Loud"});
    let (_, list) = server.call("PATCH", &path, &root.access, change).await;
    assert_eq!(list["accent"], "#ff8800");
    assert_eq!(list["name"], "Road trip");
    assert_eq!(list["track_count"], 3);
    let change = json!({"accent": "red"});
    server
        .fails("PATCH", &path, &root.access, change, "invalid_request")
        .await;

    assert_eq!(server.delete(&root, &album).await, 204);
    assert!(order().await.is_empty());
}

#[tokio::test]
async fn playlists_are_private_until_shared() {
    let (server, root) = Server::new().await;
    let (_, songs) = server.album(&root).await;
    let ana = server.join(&root, "ana", "listener").await;
    let ben = server.join(&root, "ben", "listener").await;
    let input = json!({"name": "Ana's"});
    let (_, list) = server.call("POST", "/playlists", &ana.access, input).await;
    let path = format!("/playlists/{}", list["id"].as_str().unwrap());
    let add = format!("{path}/songs");
    let share = format!("{path}/shares/{}", ben.id);
    let one = || json!({"recording_ids": [songs[0]]});

    // Not even an administrator learns that it exists.
    for outsider in [&root, &ben] {
        let access = &outsider.access;
        assert_eq!(server.get(outsider, "/playlists").await, json!([]));
        server
            .fails("GET", &path, access, Value::Null, "not_found")
            .await;
        server
            .fails("DELETE", &path, access, Value::Null, "not_found")
            .await;
        server.fails("POST", &add, access, one(), "not_found").await;
        let edit = json!({"can_edit": true});
        server.fails("PUT", &share, access, edit, "not_found").await;
    }

    let people = server.get(&ana, "/people").await;
    let names: Vec<_> = people.as_array().unwrap().iter().collect();
    assert_eq!(names.len(), 2);
    assert_eq!(names[0], &json!({"id": ben.id, "username": "ben"}));

    // Viewing
    let view = json!({"can_edit": false});
    let (status, shared) = server.call("PUT", &share, &ana.access, view).await;
    assert_eq!(status, 200);
    assert_eq!(shared["shares"][0]["user"]["username"], "ben");
    assert_eq!(shared["shares"][0]["can_edit"], false);
    let seen = server.get(&ben, &path).await;
    assert_eq!(seen["playlist"]["access"], "view");
    assert_eq!(seen["playlist"]["owner"]["username"], "ana");
    server
        .fails("POST", &add, &ben.access, one(), "forbidden")
        .await;

    // Editing songs, but not the playlist itself
    let edit = json!({"can_edit": true});
    server.call("PUT", &share, &ana.access, edit.clone()).await;
    assert_eq!(server.call("POST", &add, &ben.access, one()).await.0, 200);
    assert_eq!(server.get(&ana, &path).await["playlist"]["track_count"], 1);
    let rename = json!({"name": "Ben's"});
    server
        .fails("PATCH", &path, &ben.access, rename, "forbidden")
        .await;
    server
        .fails("DELETE", &path, &ben.access, Value::Null, "forbidden")
        .await;
    let root_share = format!("{path}/shares/{}", root.id);
    server
        .fails("PUT", &root_share, &ben.access, edit.clone(), "forbidden")
        .await;
    server
        .fails("DELETE", &root_share, &ben.access, Value::Null, "forbidden")
        .await;
    let own = format!("{path}/shares/{}", ana.id);
    server
        .fails("PUT", &own, &ana.access, edit, "not_found")
        .await;

    // Leaving
    let (status, _) = server
        .call("DELETE", &share, &ben.access, Value::Null)
        .await;
    assert_eq!(status, 204);
    server
        .fails("GET", &path, &ben.access, Value::Null, "not_found")
        .await;
    assert_eq!(
        server.get(&ana, &path).await["songs"][0]["title"],
        "Déjà Vu"
    );
}

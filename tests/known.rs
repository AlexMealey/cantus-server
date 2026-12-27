//! Songs and albums that are in the library before someone uploads them again.

mod common;

use base64ct::{Base64, Encoding};
use common::{Device, Server};
use serde_json::{Value, json};
use tempfile::TempDir;

/// A made-up fingerprint; the same seed gives the same one.
fn fingerprint(seed: u32) -> String {
    let mut state = seed;
    let frames = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state.to_le_bytes()
    });
    Base64::encode_string(&frames.take(100).flatten().collect::<Vec<_>>())
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_else(|| panic!("no text: {value}"))
}

async fn count(server: &Server, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&server.db).await.unwrap()
}

impl Server {
    async fn matched(&self, device: &Device, input: Value) -> Value {
        let (status, found) = self
            .call("POST", "/library/match", &device.access, input)
            .await;
        assert_eq!(status, 200, "{found}");
        found
    }

    async fn add(&self, device: &Device, input: Value) -> Value {
        let (status, album) = self.call("POST", "/releases", &device.access, input).await;
        assert_eq!(status, 200, "{album}");
        album
    }

    async fn undo_last(&self, device: &Device) {
        let changes = self.get(device, "/changes").await;
        let list = changes.as_array().or(changes["items"].as_array()).unwrap();
        let path = format!("/changes/{}/undo", list[0]["id"]);
        let (status, body) = self.call("POST", &path, &device.access, Value::Null).await;
        assert_eq!(status, 204, "{body}");
    }
}

/// A server that believes that it can make smaller files. Nothing here makes one.
async fn converting() -> (Server, Device) {
    use std::os::unix::fs::PermissionsExt;
    let data = TempDir::new().unwrap();
    let program = data.path().join("converter");
    std::fs::write(&program, "#!/bin/sh\necho libopus\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = program.to_str().unwrap().to_owned();
    let server = Server::open_with(data, &[("CANTUS_FFMPEG", &path)]).await;
    assert!(server.state.small.available);
    let input = json!({"setup_token": server.setup_token, "username": "root",
        "password": common::PASSWORD, "device_name": "Test"});
    let (_, body) = server.call("POST", "/setup", "", input).await;
    (server, common::device(&body))
}

/// As if songs were large enough to make smaller copies of them.
async fn enlarge(server: &Server) {
    sqlx::query("UPDATE audio_files SET size = 20000000, bitrate = 320")
        .execute(&server.db)
        .await
        .unwrap();
}

async fn originals(server: &Server) -> Vec<(String, String)> {
    sqlx::query_as("SELECT format, original FROM audio_files ORDER BY format")
        .fetch_all(&server.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn known_songs_and_albums_are_found() {
    let (server, root) = Server::new().await;
    let (album, songs) = server.album(&root).await;
    let ben = server.join(&root, "ben", "contributor").await;
    let length = album["tracks"][0]["audio"]["duration_ms"].as_i64().unwrap();
    let file = text(&album["tracks"][0]["audio"]["id"]).to_owned();
    let song = |title: &str, artist: &str, length: Value| json!({"title": title, "artists": ["Someone", artist], "duration_ms": length});

    let input = json!({"title": "first light", "artists": ["TEST ARTIST"], "kind": "album", "tracks": [
        song("DEJA VU", "Test Artist", json!(length + 2000)),
        song("Déjà Vu", "Test Artist", json!(length)),
        song("Back in Time", "Nobody", json!(length)),
        song("Back in Time", "test artist", json!(length + 60_000)),
        song("Back in Time", "test artist", Value::Null),
        song("Back in Time (Live)", "test artist", json!(length)),
    ]});
    let found = server.matched(&root, input.clone()).await;
    assert_eq!(found["album"]["id"], album["release"]["id"]);
    assert_eq!(found["album"]["can_edit"], true);
    let first = &found["tracks"][0];
    assert_eq!(first["song"]["recording_id"], songs[0].as_str());
    assert_eq!(first["song"]["audio"]["format"], "flac");
    assert_eq!(
        (&first["on_album"], &first["can_replace"]),
        (&json!(true), &json!(true))
    );
    // Each song is found once, and only with artist, length and full title.
    assert_eq!(
        found["tracks"].as_array().unwrap()[1..],
        vec![Value::Null; 5]
    );

    let theirs = server.matched(&ben, input.clone()).await;
    assert_eq!(theirs["album"]["can_edit"], false);
    assert_eq!(theirs["tracks"][0]["can_replace"], false);

    // A single with the name of the album is something else, but has its song.
    let mut single = input.clone();
    single["kind"] = "single".into();
    let found = server.matched(&root, single.clone()).await;
    assert_eq!(
        found["album"]["id"], album["release"]["id"],
        "one of its songs"
    );
    single["tracks"][5]["title"] = "First Light".into();
    let found = server.matched(&root, single).await;
    assert_eq!(found["album"], Value::Null);
    assert_eq!(found["tracks"][0]["on_album"], false);
    assert_eq!(
        found["tracks"][0]["song"]["recording_id"],
        songs[0].as_str()
    );
    // By other people, the title alone does not make it the same album.
    let other =
        json!({"title": "First Light", "artists": ["Nobody"], "kind": "album", "tracks": []});
    assert_eq!(server.matched(&root, other).await["album"], Value::Null);

    // Former names still count.
    let artist = text(&album["release"]["artists"][0]["id"]);
    let path = format!("/artists/{artist}");
    let (status, _) = server
        .call("PATCH", &path, &root.access, json!({"name": "New Name"}))
        .await;
    assert_eq!(status, 204);
    let found = server.matched(&root, input.clone()).await;
    assert_eq!(
        found["tracks"][0]["song"]["recording_id"],
        songs[0].as_str()
    );

    // What sounds different is different.
    let path = format!("/audio/{file}/fingerprint");
    let data = json!({"data": fingerprint(5)});
    assert_eq!(server.call("PUT", &path, &root.access, data).await.0, 204);
    for (seed, same) in [(5, true), (6, false)] {
        let mut heard = input.clone();
        heard["tracks"][0]["fingerprint"] = fingerprint(seed).into();
        heard["tracks"][1] = heard["tracks"][0].clone();
        let found = server.matched(&root, heard).await;
        assert_eq!(found["tracks"][0].is_object(), same, "{found}");
    }

    let ana = server.join(&root, "ana", "listener").await;
    server
        .fails("POST", "/library/match", &ana.access, input, "forbidden")
        .await;
}

#[tokio::test]
async fn a_single_shares_the_song_of_an_album() {
    let (server, root) = Server::new().await;
    let (album, songs) = server.album(&root).await;
    let single = json!({"title": "Back in Time", "kind": "single", "year": 2023, "artists": ["Test Artist"],
        "tracks": [{"recording_id": songs[1], "disc": 1, "number": 1, "title": "Back in Time (Single Edit)",
            "artists": ["Test Artist"]}]});
    let made = server.add(&root, single).await;
    assert_ne!(made["release"]["id"], album["release"]["id"]);
    assert_eq!(made["release"]["year"], 2023);
    assert_eq!(made["tracks"][0]["recording_id"], songs[1].as_str());
    assert_eq!(made["tracks"][0]["title"], "Back in Time (Single Edit)");
    assert_eq!(server.files("music").len(), 3);
    assert_eq!(count(&server, "SELECT count(*) FROM recordings").await, 3);

    // On its own, there is nothing to add.
    let loose = json!({"title": "", "kind": "single", "artists": [], "loose": true,
        "tracks": [{"recording_id": songs[0], "disc": 1, "number": 1, "title": "Déjà Vu", "artists": ["Test Artist"]}]});
    let (status, _) = server
        .call("POST", "/releases", &root.access, loose.clone())
        .await;
    assert_eq!(status, 422, "a title is needed");
    let mut loose = loose;
    loose["title"] = "Déjà Vu".into();
    let found = server.add(&root, loose).await;
    assert_eq!(found["release"]["id"], album["release"]["id"]);
    assert_eq!(count(&server, "SELECT count(*) FROM releases").await, 2);

    for track in [json!({}), json!({"recording_id": "gone"})] {
        let mut wrong = json!({"disc": 1, "number": 1, "title": "X", "artists": ["Y"]});
        for (name, value) in track.as_object().unwrap() {
            wrong[name] = value.clone();
        }
        let input = json!({"title": "X", "kind": "single", "artists": ["Y"], "tracks": [wrong]});
        server
            .fails("POST", "/releases", &root.access, input, "invalid_request")
            .await;
    }
}

#[tokio::test]
async fn missing_songs_are_added_to_an_album() {
    let (server, root) = converting().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let first = server.upload(&root, "tone.flac").await;
    let (_, album) = server.publish(&root, "Tones", &[(&first, "One")]).await;
    let id = text(&album["release"]["id"]).to_owned();
    enlarge(&server).await;

    let second = server.upload(&root, "tone.mp3").await;
    let third = server.upload(&root, "tone.m4a").await;
    enlarge(&server).await;
    let track = |number: i64, title: &str| json!({"disc": 1, "number": number, "title": title, "artists": ["Test Artist"]});
    let mut tracks = [track(5, "One"), track(1, "Two"), track(3, "Three")];
    tracks[0]["recording_id"] = album["tracks"][0]["recording_id"].clone();
    tracks[1]["upload_id"] = second["id"].clone();
    tracks[2]["upload_id"] = third["id"].clone();
    let input = json!({"title": "Tones again", "kind": "ep", "artists": ["Someone"], "release_id": id,
        "make_smaller": true, "keep_lossless": false, "keep_lossy": false, "tracks": tracks});
    server
        .fails("POST", "/releases", &ben.access, input.clone(), "forbidden")
        .await;
    let made = server.add(&root, input).await;
    assert_eq!(made["release"]["id"], id);
    assert_eq!(made["release"]["title"], "Tones");
    let places: Vec<_> = made["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|track| (track["number"].as_i64().unwrap(), text(&track["title"])))
        .collect();
    assert_eq!(places, [(1, "One"), (2, "Two"), (3, "Three")]);
    // What was there before keeps its original.
    let expected = [("flac", "keep"), ("m4a", "drop"), ("mp3", "drop")];
    let expected = expected.map(|(a, b)| (a.to_owned(), b.to_owned()));
    assert_eq!(originals(&server).await, expected);
}

#[tokio::test]
async fn better_files_replace_worse_ones_everywhere() {
    let (server, root) = converting().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let worse = server.upload(&root, "tone.mp3").await;
    let (_, album) = server.publish(&root, "Tones", &[(&worse, "One")]).await;
    let song = album["tracks"][0]["recording_id"].clone();
    let single = |upload: &Value, lossless: bool| {
        json!({"title": "One", "kind": "single", "artists": ["Test Artist"],
            "make_smaller": true, "keep_lossless": lossless, "tracks": [{"upload_id": upload["id"],
                "recording_id": song, "disc": 1, "number": 1, "title": "One", "artists": ["Test Artist"]}]})
    };
    let path = format!("/releases/{}", text(&album["release"]["id"]));
    let format = async || server.get(&root, &path).await["tracks"][0]["audio"]["format"].clone();

    let upload = server.upload(&ben, "tone.flac").await;
    server
        .fails(
            "POST",
            "/releases",
            &ben.access,
            single(&upload, true),
            "forbidden",
        )
        .await;
    assert_eq!(format().await, "mp3");

    // An original that is not kept would only leave a smaller copy again.
    let upload = server.upload(&root, "tone.flac").await;
    enlarge(&server).await;
    server.add(&root, single(&upload, false)).await;
    assert_eq!(format().await, "mp3");

    let upload = server.upload(&root, "tone.flac").await;
    enlarge(&server).await;
    let made = server.add(&root, single(&upload, true)).await;
    assert_eq!(made["tracks"][0]["recording_id"], song);
    assert_eq!(made["tracks"][0]["audio"]["format"], "flac");
    assert_eq!(format().await, "flac");
    let kept = "SELECT count(*) FROM audio_files JOIN small_files ON id = audio_file_id
        WHERE format = 'flac' AND original = 'keep'";
    assert_eq!(count(&server, kept).await, 1);
    server.state.clean_up().await;
    assert_eq!(
        server.files("music").len(),
        2,
        "the old one is in the trash"
    );

    server.undo_last(&root).await;
    assert_eq!(format().await, "mp3");
}

#[tokio::test]
async fn an_original_can_come_back() {
    let (server, root) = converting().await;
    let upload = server.upload(&root, "tone.flac").await;
    let (_, album) = server.publish(&root, "Tones", &[(&upload, "One")]).await;
    enlarge(&server).await;
    // As if only the smaller copy had been kept
    let original = server.files("music").remove(0);
    let bytes = std::fs::read(&original).unwrap();
    std::fs::remove_file(&original).unwrap();
    for sql in [
        "INSERT INTO small_files (audio_file_id, state, size) SELECT id, 'ready', 5 FROM audio_files",
        "UPDATE audio_files SET original = 'gone'",
    ] {
        sqlx::query(sql).execute(&server.db).await.unwrap();
    }
    let path = format!("/releases/{}", text(&album["release"]["id"]));
    let audio = async || server.get(&root, &path).await["tracks"][0]["audio"].clone();
    assert_eq!(audio().await["format"], "opus");

    for (lossless, format) in [(false, "opus"), (true, "flac")] {
        let upload = server.upload(&root, "tone.flac").await;
        assert_eq!(server.files("uploads").len(), 1);
        let track = json!({"upload_id": upload["id"], "disc": 1, "number": 1, "title": "One",
            "artists": ["Test Artist"], "recording_id": album["tracks"][0]["recording_id"]});
        let input = json!({"title": "Tones", "kind": "album", "artists": ["Test Artist"],
            "release_id": album["release"]["id"], "make_smaller": true, "keep_lossless": lossless,
            "tracks": [track]});
        server.add(&root, input).await;
        assert_eq!(audio().await["format"], format);
        assert!(server.files("uploads").is_empty());
    }
    assert_eq!(std::fs::read(&original).unwrap(), bytes);
    assert_eq!(audio().await["small_size"], 5);
}

#[tokio::test]
async fn two_copies_can_become_one_song_with_both_sizes() {
    let (server, root) = converting().await;
    let (_, songs) = server.album(&root).await;
    let merge = |from: &str| json!({"from": from, "keep_small": true});
    let path = format!("/recordings/{}/merge", songs[0]);
    // There is nothing to gain from a small file.
    server
        .fails(
            "POST",
            &path,
            &root.access,
            merge(&songs[1]),
            "invalid_request",
        )
        .await;
    assert_eq!(count(&server, "SELECT count(*) FROM recordings").await, 3);

    enlarge(&server).await;
    for sql in [
        "INSERT INTO small_files (audio_file_id, state, error)
         SELECT id, 'failed', 'no' FROM audio_files WHERE format = 'flac'",
        "UPDATE audio_files SET original = 'drop' WHERE format = 'flac'",
    ] {
        sqlx::query(sql).execute(&server.db).await.unwrap();
    }
    let (status, body) = server
        .call("POST", &path, &root.access, merge(&songs[1]))
        .await;
    assert_eq!(status, 204, "{body}");
    let waiting = "SELECT count(*) FROM small_files JOIN audio_files ON id = audio_file_id
        WHERE state = 'waiting' AND format = 'flac' AND original = 'keep'";
    assert_eq!(count(&server, waiting).await, 1);
    assert_eq!(count(&server, "SELECT count(*) FROM recordings").await, 2);
    server.undo_last(&root).await;
    assert_eq!(count(&server, "SELECT count(*) FROM recordings").await, 3);
    assert_eq!(server.get(&root, "/duplicates").await["can_shrink"], true);

    // Without a converter, only a copy that is there already will do.
    let (server, root) = Server::new().await;
    let (_, songs) = server.album(&root).await;
    if server.state.small.available {
        return;
    }
    enlarge(&server).await;
    let path = format!("/recordings/{}/merge", songs[0]);
    server
        .fails(
            "POST",
            &path,
            &root.access,
            merge(&songs[1]),
            "invalid_request",
        )
        .await;
    sqlx::query(
        "INSERT INTO small_files (audio_file_id, state, size)
         SELECT id, 'ready', 5 FROM audio_files WHERE format = 'flac'",
    )
    .execute(&server.db)
    .await
    .unwrap();
    let (status, body) = server
        .call("POST", &path, &root.access, merge(&songs[1]))
        .await;
    assert_eq!(status, 204, "{body}");
}

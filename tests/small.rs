//! Smaller copies of large files. Needs ffmpeg with libopus, or its path in
//! `CANTUS_TEST_FFMPEG`; without it, most of this is skipped. That one also makes
//! the test music. `CANTUS_FFMPEG` can name another one to convert it, such as
//! the image's, which cannot do more than that.

mod common;

use std::{process::Command, time::Duration};

use axum::body::Body;
use common::{Device, Server, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;

fn ffmpeg() -> Option<String> {
    let program = std::env::var("CANTUS_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
    let works = Command::new(&program).arg("-version").output();
    if works.is_ok_and(|output| output.status.success()) {
        return Some(program);
    }
    eprintln!("SKIPPED: no ffmpeg. Set CANTUS_TEST_FFMPEG to its path.");
    None
}

/// Three seconds of stereo noise, which no format makes small by itself.
fn noise(ffmpeg: &str, name: &str, options: &[&str]) -> Vec<u8> {
    let folder = TempDir::new().unwrap();
    let path = folder.path().join(name);
    let output = Command::new(ffmpeg)
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg("anoisesrc=d=3:r=44100:a=0.3")
        .args(["-ac", "2"])
        .args(options)
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    std::fs::read(path).unwrap()
}

async fn start(data: TempDir, ffmpeg: &str) -> Server {
    Server::open_with(data, &[("CANTUS_FFMPEG", ffmpeg)]).await
}

fn converter(ffmpeg: &str) -> String {
    std::env::var("CANTUS_FFMPEG").unwrap_or_else(|_| ffmpeg.into())
}

async fn set_up(ffmpeg: &str) -> (Server, Device) {
    let server = start(TempDir::new().unwrap(), ffmpeg).await;
    let input = json!({"setup_token": server.setup_token, "username": "root",
        "password": common::PASSWORD, "device_name": "Test"});
    let (_, body) = server.call("POST", "/setup", "", input).await;
    (server, common::device(&body))
}

async fn upload(server: &Server, root: &Device, name: &str, bytes: &[u8]) -> Value {
    let (_, location) = server.create_upload(root, name, bytes.len()).await;
    server.send(root, &location, 0, bytes.to_vec().into()).await;
    server.info(root, &location).await.1
}

async fn publish(server: &Server, root: &Device, uploads: &[Value], smaller: bool) -> Value {
    let tracks: Vec<_> = uploads
        .iter()
        .enumerate()
        .map(|(index, upload)| {
            json!({"upload_id": upload["id"], "disc": 1, "number": index + 1,
                "title": format!("Song {index}"), "artists": ["Noise"]})
        })
        .collect();
    let release = json!({"title": "Loud", "kind": "album", "artists": ["Noise"],
        "tracks": tracks, "make_smaller": smaller,
        // Only counts with a bucket
        "keep_originals": false});
    let (status, album) = server
        .call("POST", "/releases", &root.access, release)
        .await;
    assert_eq!(status, 200, "{album}");
    album
}

/// Lets the worker run until nothing is waiting.
async fn work(server: &Server, root: &Device) -> Value {
    let state = &server.state;
    let waiting = async {
        loop {
            let status = server.get(root, "/small-files").await;
            if status["waiting"] == 0 {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        () = state.small.work(&state.library, &server.db) => panic!("the worker stopped"),
        status = waiting => status,
        () = tokio::time::sleep(Duration::from_secs(30)) => panic!("too slow"),
    }
}

async fn album(server: &Server, root: &Device, album: &Value) -> Value {
    let id = album["release"]["id"].as_str().unwrap();
    server.get(root, &format!("/releases/{id}")).await
}

#[tokio::test]
async fn copies_are_made_of_every_format_and_streamed() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let (server, root) = set_up(&converter(&ffmpeg)).await;
    let mut uploads = Vec::new();
    for (name, options) in [
        ("a.flac", &[][..]),
        ("b.mp3", &["-b:a", "320k"]),
        ("c.m4a", &[]),
        // Six channels become two.
        ("d.flac", &["-ac", "6"]),
        // Too small to gain anything
        ("e.mp3", &["-b:a", "128k"]),
    ] {
        let bytes = noise(&ffmpeg, name, options);
        uploads.push(upload(&server, &root, name, &bytes).await);
    }
    for (upload, offered) in uploads.iter().zip([true, true, false, true, false]) {
        assert_eq!(upload["smaller_size"].is_i64(), offered, "{upload}");
        assert_eq!(upload["original_optional"], false, "{upload}");
    }
    let originals = server.files("music");
    let before: Vec<_> = originals
        .iter()
        .map(std::fs::read)
        .map(Result::unwrap)
        .collect();

    // As if its bitrate were high, which ffmpeg's encoder does not reach with noise.
    sqlx::query("UPDATE audio_files SET bitrate = 320, size = size * 2 WHERE format = 'm4a'")
        .execute(&server.db)
        .await
        .unwrap();
    let made = publish(&server, &root, &uploads, true).await;
    assert_eq!(made["tracks"][0]["audio"]["small_size"], Value::Null);
    let id = made["tracks"][0]["audio"]["id"].as_str().unwrap();
    let token = server.media_token(&root).await;
    let address = format!("/api/v1/media/small/{id}?token={token}");
    let early = server.raw("GET", &address, &[], Body::empty()).await;
    assert_eq!(early.status(), 404);

    let status = work(&server, &root).await;
    let errors: Vec<String> =
        sqlx::query_scalar("SELECT error FROM small_files WHERE error IS NOT NULL")
            .fetch_all(&server.db)
            .await
            .unwrap();
    assert_eq!(status["ready"], 4, "{status} {errors:?}");
    assert_eq!(status["failed"], 0, "{status}");
    assert_eq!(server.files("small").len(), 4);
    let after: Vec<_> = originals
        .iter()
        .map(std::fs::read)
        .map(Result::unwrap)
        .collect();
    assert!(before == after, "originals never change");

    let found = album(&server, &root, &made).await;
    for track in &found["tracks"].as_array().unwrap()[..4] {
        let audio = &track["audio"];
        let (small, large) = (audio["small_size"].as_u64(), audio["size"].as_u64());
        assert!(small.unwrap() < large.unwrap(), "{audio}");
    }
    assert_eq!(found["tracks"][4]["audio"]["small_size"], Value::Null);
    let songs = server.get(&root, "/search?q=Song%200").await;
    let size = found["tracks"][0]["audio"]["small_size"].as_u64().unwrap() as usize;
    assert_eq!(songs["songs"][0]["audio"]["small_size"], size, "{songs}");

    let whole = server.raw("GET", &address, &[], Body::empty()).await;
    assert_eq!(whole.headers()["content-type"], "audio/ogg");
    assert_eq!(header(&whole, "content-length"), size);
    let bytes = whole.into_body().collect().await.unwrap().to_bytes();
    assert!(bytes.starts_with(b"OggS"));
    let range = [("range", "bytes=100-199")];
    let part = server.raw("GET", &address, &range, Body::empty()).await;
    assert_eq!(part.status(), 206);
    let part = part.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(part, bytes.slice(100..200));
    let stranger = format!("/api/v1/media/small/{id}?token=x");
    let refused = server.raw("GET", &stranger, &[], Body::empty()).await;
    assert_eq!(refused.status(), 401);
}

#[tokio::test]
async fn administrators_can_catch_up_and_stop() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let (server, root) = set_up(&converter(&ffmpeg)).await;
    let ana = server.join(&root, "ana", "contributor").await;
    for method in ["GET", "POST", "DELETE"] {
        let reply = server.call(method, "/small-files", &ana.access, Value::Null);
        assert_eq!(reply.await.0, 403, "{method}");
    }
    let song = upload(&server, &root, "a.flac", &noise(&ffmpeg, "a.flac", &[])).await;
    publish(&server, &root, &[song], false).await;
    let status = server.get(&root, "/small-files").await;
    assert_eq!(
        (&status["missing"], &status["waiting"]),
        (&json!(1), &json!(0))
    );

    let all = || server.call("POST", "/small-files", &root.access, Value::Null);
    assert_eq!(all().await.1["waiting"], 1);
    let stop = server.call("DELETE", "/small-files", &root.access, Value::Null);
    assert_eq!(stop.await.0, 204);
    assert_eq!(server.get(&root, "/small-files").await["missing"], 1);

    // A file that cannot be converted is given up, until someone asks again.
    all().await;
    let original = server.files("music").remove(0);
    let bytes = std::fs::read(&original).unwrap();
    std::fs::write(&original, "broken").unwrap();
    assert_eq!(work(&server, &root).await["failed"], 1);
    assert!(server.files("small").is_empty());
    std::fs::write(&original, &bytes[..bytes.len() / 2]).unwrap();
    all().await;
    assert_eq!(work(&server, &root).await["failed"], 1, "half a song");
    std::fs::write(&original, bytes).unwrap();
    all().await;
    assert_eq!(work(&server, &root).await["ready"], 1);
}

#[tokio::test]
async fn copies_survive_restarts_and_go_with_their_song() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let (server, root) = set_up(&converter(&ffmpeg)).await;
    let song = upload(&server, &root, "a.flac", &noise(&ffmpeg, "a.flac", &[])).await;
    let made = publish(&server, &root, &[song], true).await;

    // Stopped in the middle
    let state = &server.state;
    let _ = tokio::time::timeout(
        Duration::from_millis(150),
        state.small.work(&state.library, &server.db),
    )
    .await;
    assert_eq!(server.get(&root, "/small-files").await["waiting"], 1);
    std::fs::write(server.data.path().join("small/old.partial"), "x").unwrap();
    server.db.close().await;
    let server = start(server.data, &converter(&ffmpeg)).await;
    assert_eq!(work(&server, &root).await["ready"], 1);
    let files = server.files("small");
    assert_eq!(files.len(), 1, "{files:?}");

    // Lost, for example because the backup left it out
    std::fs::remove_file(&files[0]).unwrap();
    server.db.close().await;
    let server = start(server.data, &converter(&ffmpeg)).await;
    let state = &server.state;
    tokio::select! {
        () = state.small.work(&state.library, &server.db) => {}
        () = async {
            while !files[0].exists() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        } => {}
        () = tokio::time::sleep(Duration::from_secs(30)) => panic!("too slow"),
    }
    work(&server, &root).await;

    assert_eq!(server.delete(&root, &made).await, 204);
    assert_eq!(server.files("small").len(), 1, "needed to undo this");
    let changes = server.get(&root, "/changes").await;
    let change = changes[0]["id"].as_i64().unwrap();
    let path = format!("/changes/{change}/undo");
    let (status, reply) = server.call("POST", &path, &root.access, Value::Null).await;
    assert!(status < 300, "{path}: {status} {reply}");
    let found = album(&server, &root, &made).await;
    assert!(found["tracks"][0]["audio"]["small_size"].is_i64());

    server.delete(&root, &made).await;
    server.empty_trash().await;
    assert!(server.files("small").is_empty());
    assert!(server.files("music").is_empty());
}

#[tokio::test]
async fn without_ffmpeg_nothing_is_offered() {
    let (server, root) = set_up("/nowhere/ffmpeg").await;
    let song = server.upload(&root, "tone.flac").await;
    // As if it were large
    sqlx::query("UPDATE audio_files SET size = 20000000")
        .execute(&server.db)
        .await
        .unwrap();
    assert_eq!(song["smaller_size"], Value::Null);
    publish(&server, &root, &[song], true).await;
    let status = server.get(&root, "/small-files").await;
    assert_eq!(status["available"], false);
    assert_eq!(status["waiting"], 0);
    assert_eq!(status["missing"], 1);
    let (reply, body) = server
        .call("POST", "/small-files", &root.access, Value::Null)
        .await;
    assert_eq!(reply, 422, "{body}");
}

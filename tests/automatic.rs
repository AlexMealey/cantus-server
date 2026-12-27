//! What happens online by itself: matching uploads, covers and lyrics.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::Request,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use common::{Device, PNG, Server};
use http_body_util::BodyExt;
use serde_json::{Value, json};

const ALBUM: &str = "e32a3f0b-1c19-3170-bb1c-650893774744";
const GROUP: &str = "aaaa3f0b-1c19-3170-bb1c-650893774744";

type Seen = Arc<Mutex<Vec<String>>>;

/// Imitates all services, and writes down what they are asked.
async fn services(seen: Seen) -> String {
    let app = Router::new().fallback(move |request: Request| {
        let seen = seen.clone();
        async move {
            let uri = request.uri().to_string();
            seen.lock().unwrap().push(uri.clone());
            let by = json!([{"name": "Tristam", "joinphrase": " feat. "}, {"name": "Braken"}]);
            let group =
                json!({"id": GROUP, "primary-type": "Album", "first-release-date": "2013-02-01"});
            let single = json!({"id": "x", "primary-type": "Single"});
            let ok = |value: Value| axum::Json(value).into_response();
            match request.uri().path() {
                "/mb/release/" => ok(json!({"releases": [
                    {"id": ALBUM, "title": "Flight!", "score": 100, "track-count": 2,
                        "artist-credit": [{"name": "Tristam"}]}]})),
                path if path.starts_with("/mb/release/") => ok(json!({
                    "id": ALBUM, "title": "Flight!", "release-group": group,
                    "artist-credit": [{"name": "Tristam"}], "media": [{"position": 1, "tracks": [
                        {"title": "Flight", "position": 1, "length": 200000, "artist-credit": by},
                        {"title": "Back", "position": 2, "length": 100000,
                            "artist-credit": [{"name": "Tristam"}]}]}]})),
                "/mb/recording/" => ok(json!({"recordings": [
                    {"title": "Flight (Live)", "score": 100, "length": 300000, "artist-credit": by},
                    {"title": "Flight", "score": 95, "length": 200000, "artist-credit": by,
                        "first-release-date": "2013-01-01", "releases": [
                            {"id": "s", "title": "Flight", "release-group": single},
                            {"id": ALBUM, "title": "Flight!", "release-group": group, "media":
                                [{"position": 1, "track": [{"number": "1"}]}]}]}]})),
                path if path == format!("/art/release-group/{GROUP}/front-250")
                    || path == format!("/art/release-group/{GROUP}/front-500") =>
                {
                    PNG.into_response()
                }
                "/lrc/get" if uri.contains("track_name=Found") => {
                    ok(json!({"trackName": "Found", "artistName": "Test Artist",
                        "syncedLyrics": "[00:00.10]found", "plainLyrics": "found"}))
                }
                "/lrc/get" if uri.contains("track_name=Busy") => {
                    (StatusCode::TOO_MANY_REQUESTS, HeaderMap::new()).into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

/// A server that may ask these services.
async fn online() -> (Server, Device, Seen, String) {
    let seen = Seen::default();
    let base = services(seen.clone()).await;
    let (server, root) = Server::new().await;
    let server = restart(server, &base).await;
    let contact = json!({"enabled": true, "contact": "https://music.example"});
    let (status, _) = server
        .call("PUT", "/settings/lookup", &root.access, contact)
        .await;
    assert_eq!(status, 200);
    (server, root, seen, base)
}

async fn restart(server: Server, base: &str) -> Server {
    server.db.close().await;
    let url = |path: &str| format!("{base}/{path}");
    let (mb, art, lrc) = (url("mb"), url("art"), url("lrc"));
    let settings = [
        ("CANTUS_MUSICBRAINZ_URL", mb.as_str()),
        ("CANTUS_COVER_ART_URL", &art),
        ("CANTUS_LRCLIB_URL", &lrc),
    ];
    Server::open_with(server.data, &settings).await
}

#[tokio::test]
async fn uploads_are_matched_only_when_close() {
    let (server, root, seen, _) = online().await;
    let ask = async |title: &str, artist: &str, durations: Value| {
        let mine = json!({"title": title, "artist": artist, "durations_ms": durations});
        let (status, found) = server
            .call("POST", "/lookup/match-release", &root.access, mine)
            .await;
        assert_eq!(status, 200, "{found}");
        found
    };
    let found = ask("flight", "Tristam,", json!([201000, null])).await;
    assert_eq!(found["confident"], true, "{found}");
    assert_eq!(found["release"]["year"], 2013);
    assert_eq!(found["release"]["group_id"], GROUP);
    let track = &found["release"]["tracks"][0];
    assert_eq!(track["artists"], json!(["Tristam"]));
    assert_eq!(track["guests"], json!(["Braken"]));
    // Another version, a similar title, another number of songs, another album
    let other = ask("flight", "Tristam", json!([240000, 100000])).await;
    assert_eq!(other["confident"], false);
    assert!(other["release"].is_object());
    let similar = ask("Flights", "Tristam", json!([null, null])).await;
    assert_eq!(similar["confident"], false);
    assert!(similar["release"].is_object());
    for (title, artist, songs) in [
        ("Flight", "Tristam", json!([null])),
        ("Something", "Tristam", json!([null, null])),
        ("Flight", "Somebody", json!([null, null])),
        ("???", "Tristam", json!([null, null])),
    ] {
        let found = ask(title, artist, songs).await;
        assert!(found["release"].is_null(), "{title} {artist}: {found}");
    }

    let song = "/lookup/match-song?title=Flight&artist=Tristam&duration_ms=";
    let found = server.get(&root, &format!("{song}201000")).await;
    assert_eq!(found["confident"], true);
    assert_eq!(found["song"]["guests"], json!(["Braken"]));
    assert_eq!(found["song"]["year"], 2013);
    assert_eq!(found["song"]["cover"]["id"], ALBUM);
    assert_eq!(found["song"]["album"]["title"], "Flight!");
    assert_eq!(found["song"]["album"]["number"], 1);
    let found = server.get(&root, &format!("{song}250000")).await;
    assert_eq!(found["confident"], false);

    // A preview, with nothing asked twice and nothing stored as a cover yet
    seen.lock().unwrap().clear();
    let path = format!("/lookup/releases/{ALBUM}/cover?group={GROUP}");
    let token = format!("Bearer {}", root.access);
    for _ in 0..2 {
        let headers = [("authorization", token.as_str())];
        let reply = server
            .raw("GET", &format!("/api/v1{path}"), &headers, "".into())
            .await;
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.headers()["content-type"], "image/png");
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, PNG);
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(server.files("images").len(), 0);
    let (status, _) = server.call("POST", &path, &root.access, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(server.files("images").len(), 1);
    assert!(!seen.lock().unwrap().iter().any(|uri| uri.contains("1200")));
}

async fn lyrics(server: &Server, device: &Device, song: &Value) -> String {
    let path = format!(
        "/recordings/{}/lyrics",
        song["recording_id"].as_str().unwrap()
    );
    let found = server.get(device, &path).await;
    found["text"].as_str().unwrap().to_owned()
}

/// Waits until nothing is left to look for.
async fn finished(server: &Server) {
    for _ in 0..200 {
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM lyrics_queue")
            .fetch_one(&server.db)
            .await
            .unwrap();
        if left == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("still looking for lyrics");
}

#[tokio::test]
async fn lyrics_come_by_themselves() {
    let (server, root, seen, base) = online().await;
    let [flac, mp3, m4a] = [
        server.upload(&root, "tone.flac").await,
        server.upload(&root, "tone.mp3").await,
        server.upload(&root, "tone.m4a").await,
    ];
    let titles = [(&flac, "Found one"), (&mp3, "Found two"), (&m4a, "Nothing")];
    let (_, album) = server.publish(&root, "Album", &titles).await;
    let songs = album["tracks"].as_array().unwrap().clone();
    // Written by hand before the server gets to it
    let path = format!(
        "/recordings/{}/lyrics",
        songs[1]["recording_id"].as_str().unwrap()
    );
    let mine = json!({"text": "mine"});
    assert_eq!(server.call("PUT", &path, &root.access, mine).await.0, 204);

    // The list survives a restart.
    let server = restart(server, &base).await;
    let state = server.state.clone();
    let working = tokio::spawn(async move { state.find_lyrics().await });
    finished(&server).await;
    assert_eq!(lyrics(&server, &root, &songs[0]).await, "[00:00.10]found");
    assert_eq!(lyrics(&server, &root, &songs[1]).await, "mine");
    assert_eq!(lyrics(&server, &root, &songs[2]).await, "");
    let asked = |seen: &Seen| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|uri| uri.contains("/lrc/"))
            .count()
    };
    assert_eq!(asked(&seen), 3);
    let kinds = async || {
        let changes = server.get(&root, "/changes").await;
        let changes = changes.as_array().unwrap().iter();
        changes.map(|c| c["kind"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(kinds().await, ["edit_lyrics"]);

    // Removed lyrics only come back if an administrator asks for them.
    for song in &songs[..2] {
        let path = format!(
            "/recordings/{}/lyrics",
            song["recording_id"].as_str().unwrap()
        );
        let none = json!({"text": ""});
        assert_eq!(server.call("PUT", &path, &root.access, none).await.0, 204);
    }
    let ben = server.join(&root, "ben", "contributor").await;
    server
        .fails(
            "POST",
            "/lyrics-search",
            &ben.access,
            Value::Null,
            "forbidden",
        )
        .await;
    let (status, search) = server
        .call("POST", "/lyrics-search", &root.access, Value::Null)
        .await;
    assert_eq!((status, &search["total"]), (200, &json!(3)), "{search}");
    finished(&server).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let search = server.get(&root, "/lyrics-search").await;
    assert_eq!(search["running"], false);
    assert_eq!((&search["done"], &search["found"]), (&json!(3), &json!(2)));
    // One entry for both, and nothing had to be asked again.
    assert_eq!(kinds().await[0], "find_lyrics");
    assert_eq!(kinds().await[1], "edit_lyrics");
    assert_eq!(asked(&seen), 3);
    let changes = server.get(&root, "/changes").await;
    let undo = format!("/changes/{}/undo", changes[0]["id"]);
    let undone = server.call("POST", &undo, &root.access, Value::Null).await;
    assert_eq!(undone.0, 204);
    assert_eq!(lyrics(&server, &root, &songs[0]).await, "");
    assert_eq!(lyrics(&server, &root, &songs[1]).await, "");
    working.abort();
}

#[tokio::test]
async fn the_search_for_lyrics_waits_and_stops() {
    let (server, root, _, _) = online().await;
    let upload = server.upload(&root, "tone.flac").await;
    server.publish(&root, "Album", &[(&upload, "Busy")]).await;
    sqlx::query("DELETE FROM lyrics_queue")
        .execute(&server.db)
        .await
        .unwrap();
    let state = server.state.clone();
    let working = tokio::spawn(async move { state.find_lyrics().await });
    server
        .call("POST", "/lyrics-search", &root.access, Value::Null)
        .await;
    let mut search = Value::Null;
    for _ in 0..300 {
        search = server.get(&root, "/lyrics-search").await;
        if !search["problem"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(search["running"], true);
    assert!(search["problem"].as_str().unwrap().contains("LRCLIB"));
    let stop = server.call("DELETE", "/lyrics-search", &root.access, Value::Null);
    assert_eq!(stop.await.0, 204);
    assert_eq!(server.get(&root, "/lyrics-search").await["running"], false);
    working.abort();

    // Nothing is looked for while lookups are off.
    let off = json!({"enabled": false, "contact": null});
    server
        .call("PUT", "/settings/lookup", &root.access, off)
        .await;
    let upload = server.upload(&root, "tone.mp3").await;
    server.publish(&root, "Other", &[(&upload, "Found")]).await;
    finished(&server).await;
}

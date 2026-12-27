//! Taking joint artist names in the library apart.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Router, extract::Request, http::StatusCode, response::IntoResponse};
use common::{Device, Server};
use serde_json::{Value, json};

type Seen = Arc<Mutex<Vec<String>>>;

/// Imitates MusicBrainz, and writes down what it is asked.
async fn musicbrainz(seen: Seen) -> String {
    let app = Router::new().fallback(move |request: Request| {
        let uri = request.uri().to_string();
        seen.lock().unwrap().push(uri.clone());
        async move {
            let song = |title: &str, names: &[&str]| {
                let credits: Vec<_> = names.iter().map(|name| json!({"name": name})).collect();
                json!({"title": title, "score": 100, "artist-credit": credits})
            };
            let songs = if uri.contains("busy") {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            } else if uri.contains("duet") {
                // Another song proves nothing.
                vec![
                    song("Unrelated", &["Anevo & Laura Brehm"]),
                    song("Duet", &["Anevo", "Laura Brehm"]),
                ]
            } else if uri.contains("band") {
                vec![
                    song("Band", &["Earth", "Fire"]),
                    song("Band", &["Earth & Fire"]),
                ]
            } else {
                vec![]
            };
            axum::Json(json!({"recordings": songs})).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

async fn restart(server: Server, base: &str) -> Server {
    server.db.close().await;
    Server::open_with(server.data, &[("CANTUS_MUSICBRAINZ_URL", base)]).await
}

async fn online() -> (Server, Device, Seen, String) {
    let seen = Seen::default();
    let base = musicbrainz(seen.clone()).await;
    let (server, root) = Server::new().await;
    let server = restart(server, &base).await;
    contact(&server, &root, "https://music.example").await;
    (server, root, seen, base)
}

async fn contact(server: &Server, root: &Device, contact: &str) {
    let body = json!({"enabled": !contact.is_empty(), "contact": contact});
    let set = server.call("PUT", "/settings/lookup", &root.access, body);
    assert_eq!(set.await.0, 200);
}

/// Publishes an album with one song for each title and its artists.
async fn publish(server: &Server, root: &Device, songs: &[(&str, &str, &[&str])]) -> Value {
    let mut tracks = vec![];
    for (index, (title, artist, guests)) in songs.iter().enumerate() {
        let file = ["tone.flac", "tone.mp3", "tone.m4a"][index];
        let upload = server.upload(root, file).await;
        tracks.push(
            json!({"upload_id": upload["id"], "disc": 1, "number": index + 1,
            "title": title, "artists": [artist], "guests": guests}),
        );
    }
    let release = json!({"title": "Album", "kind": "album", "artists": [songs[0].1],
        "tracks": tracks});
    let (status, album) = server
        .call("POST", "/releases", &root.access, release)
        .await;
    assert_eq!(status, 200, "{album}");
    album
}

async fn artists(server: &Server, root: &Device) -> Vec<String> {
    let found = server.get(root, "/artists").await;
    let items = found["items"].as_array().unwrap().iter();
    items
        .map(|artist| artist["name"].as_str().unwrap().to_owned())
        .collect()
}

fn credits(list: &Value) -> Vec<(&str, bool)> {
    let list = list.as_array().unwrap().iter();
    list.map(|artist| {
        let guest = artist["guest"].as_bool().unwrap_or_default();
        (artist["name"].as_str().unwrap(), guest)
    })
    .collect()
}

async fn wait(server: &Server, root: &Device, until: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..300 {
        let fix = server.get(root, "/artist-fix").await;
        if until(&fix) {
            return fix;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("still fixing names");
}

#[tokio::test]
async fn joint_names_are_taken_apart_and_put_back() {
    let (server, root, seen, base) = online().await;
    let songs: [(&str, &str, &[&str]); 3] = [
        ("Duet", "ANEVO & Laura Brehm", &["Laura Brehm"]),
        ("Band", "Earth & Fire", &[]),
        ("Guest", "Solo feat. Laura Brehm", &[]),
    ];
    let album = publish(&server, &root, &songs).await;
    let before = artists(&server, &root).await;

    let ben = server.join(&root, "ben", "contributor").await;
    server
        .fails("POST", "/artist-fix", &ben.access, Value::Null, "forbidden")
        .await;
    let start = server.call("POST", "/artist-fix", &root.access, Value::Null);
    let (status, fix) = start.await;
    assert_eq!((status, &fix["total"]), (200, &json!(3)), "{fix}");
    assert_eq!(fix["running"], true);

    // The list survives a restart.
    let server = restart(server, &base).await;
    let state = server.state.clone();
    let working = tokio::spawn(async move { state.fix_artists().await });
    let fix = wait(&server, &root, |fix| fix["running"] == false).await;
    assert_eq!((&fix["done"], &fix["fixed"]), (&json!(3), &json!(2)));
    assert_eq!(
        artists(&server, &root).await,
        ["Anevo", "Earth & Fire", "Laura Brehm", "Solo"]
    );
    // "feat." says enough without asking.
    assert_eq!(seen.lock().unwrap().len(), 2);
    let path = format!("/releases/{}", album["release"]["id"].as_str().unwrap());
    let now = server.get(&root, &path).await;
    let both = [("Anevo", false), ("Laura Brehm", false)];
    assert_eq!(credits(&now["release"]["artists"]), both);
    assert_eq!(credits(&now["tracks"][0]["artists"]), both);
    let guest = [("Solo", false), ("Laura Brehm", true)];
    assert_eq!(credits(&now["tracks"][2]["artists"]), guest);
    let found = server.get(&root, "/search?q=anevo").await;
    assert_eq!(found["artists"].as_array().unwrap().len(), 1);
    assert_eq!(found["artists"][0]["name"], "Anevo");
    assert_eq!(found["songs"][0]["title"], "Duet");

    // One entry for all of them
    let changes = server.get(&root, "/changes").await;
    assert_eq!(changes.as_array().unwrap().len(), 1, "{changes}");
    assert_eq!(changes[0]["kind"], "fix_artists");
    let undo = format!("/changes/{}/undo", changes[0]["id"]);
    let undone = server.call("POST", &undo, &root.access, Value::Null).await;
    assert_eq!(undone.0, 204);
    assert_eq!(artists(&server, &root).await, before);
    let now = server.get(&root, &path).await;
    assert_eq!(now["tracks"], album["tracks"]);
    working.abort();
}

#[tokio::test]
async fn unknown_songs_are_split_only_among_known_artists() {
    let (server, root, _, _) = online().await;
    let songs: [(&str, &str, &[&str]); 3] = [
        ("One", "Dokho", &["Ra5im"]),
        ("Three", "dokho x RA5IM", &[]),
        ("Four", "Dokho & Stranger feat. Ra5im", &[]),
    ];
    publish(&server, &root, &songs).await;
    let state = server.state.clone();
    let working = tokio::spawn(async move { state.fix_artists().await });
    let start = server.call("POST", "/artist-fix", &root.access, Value::Null);
    assert_eq!(start.await.0, 200);
    wait(&server, &root, |fix| fix["running"] == false).await;
    assert_eq!(
        artists(&server, &root).await,
        ["Dokho", "Dokho & Stranger", "Ra5im"]
    );
    working.abort();
}

#[tokio::test]
async fn fixing_waits_and_stops() {
    let (server, root, _, _) = online().await;
    publish(&server, &root, &[("Busy", "Ana & Ben", &[])]).await;
    let state = server.state.clone();
    let working = tokio::spawn(async move { state.fix_artists().await });
    let start = async || {
        let start = server.call("POST", "/artist-fix", &root.access, Value::Null);
        start.await
    };
    assert_eq!(start().await.0, 200);
    let fix = wait(&server, &root, |fix| !fix["problem"].is_null()).await;
    assert_eq!((&fix["running"], &fix["done"]), (&json!(true), &json!(0)));
    let stop = server.call("DELETE", "/artist-fix", &root.access, Value::Null);
    assert_eq!(stop.await.0, 204);
    let fix = server.get(&root, "/artist-fix").await;
    assert_eq!(fix["running"], false);
    assert_eq!(artists(&server, &root).await, ["Ana & Ben"]);
    working.abort();

    contact(&server, &root, "").await;
    let (status, error) = start().await;
    assert_eq!(status, 409, "{error}");
}

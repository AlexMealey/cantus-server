//! Correcting, combining, undoing, lyrics, duplicates and online lookups.

mod common;

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use base64ct::{Base64, Encoding};
use common::{Device, PNG, Server};
use serde_json::{Value, json};

fn id(album: &Value) -> &str {
    album["release"]["id"].as_str().unwrap()
}

/// An album as the edit form would send it back unchanged.
fn form(album: &Value) -> Value {
    let names = |artists: &Value| -> Vec<Value> {
        let artists = artists.as_array().unwrap().iter();
        artists.map(|artist| artist["name"].clone()).collect()
    };
    let release = &album["release"];
    let tracks = album["tracks"].as_array().unwrap().iter();
    let tracks: Vec<_> = tracks
        .map(|t| {
            json!({"id": t["id"], "disc": t["disc"], "number": t["number"],
                "title": t["title"], "artists": names(&t["artists"])})
        })
        .collect();
    json!({"title": release["title"], "kind": release["kind"], "year": release["year"],
        "cover_id": release["cover_id"], "artists": names(&release["artists"]), "tracks": tracks})
}

impl Server {
    async fn edit(&self, device: &Device, album: &Value, form: Value) -> (u16, Value) {
        let path = format!("/releases/{}", id(album));
        self.call("PUT", &path, &device.access, form).await
    }

    async fn reload(&self, device: &Device, album: &Value) -> Value {
        self.get(device, &format!("/releases/{}", id(album))).await
    }

    async fn undo(&self, device: &Device) -> u16 {
        let changes = self.get(device, "/changes").await;
        let path = format!("/changes/{}/undo", changes[0]["id"]);
        self.call("POST", &path, &device.access, Value::Null)
            .await
            .0
    }

    async fn ok(&self, device: &Device, method: &str, path: &str, body: Value) {
        let (status, reply) = self.call(method, path, &device.access, body).await;
        assert!(status < 300, "{method} {path}: {status} {reply}");
    }

    async fn found(&self, device: &Device, text: &str) -> (usize, usize, usize) {
        let found = self.get(device, &format!("/search?q={text}")).await;
        let count = |kind: &str| found[kind].as_array().unwrap().len();
        (count("songs"), count("releases"), count("artists"))
    }
}

#[tokio::test]
async fn albums_can_be_corrected_and_restored() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let eve = server.join(&root, "eve", "contributor").await;
    let (album, songs) = server.album(&ben).await;
    assert_eq!(server.edit(&ben, &album, form(&album)).await.1, album);
    assert_eq!(server.get(&ben, "/changes").await, json!([]));

    let mut change = form(&album);
    change["title"] = "Second Light".into();
    change["artists"] = json!(["Somebody Else"]);
    // The first two songs swap places and the third one goes.
    change["tracks"].as_array_mut().unwrap().pop();
    change["tracks"][0]["number"] = 2.into();
    change["tracks"][1]["number"] = 1.into();
    change["tracks"][1]["title"] = "Forward".into();
    assert_eq!(server.edit(&eve, &album, change.clone()).await.0, 403);
    let (status, edited) = server.edit(&ben, &album, change.clone()).await;
    assert_eq!(status, 200, "{edited}");
    assert_eq!(edited["release"]["artists"][0]["name"], "Somebody Else");
    assert_eq!(edited["tracks"][0]["title"], "Forward");
    assert_eq!(edited["tracks"][1]["recording_id"], songs[0].as_str());
    assert_eq!(server.found(&ben, "forward").await.0, 1);
    assert_eq!(server.found(&ben, "alone").await.0, 0);
    // The removed song can still come back.
    assert_eq!(server.files("music").len(), 3);
    // The form is out of date now.
    let (status, _) = server.edit(&ben, &album, form(&album)).await;
    assert_eq!(status, 422);

    assert_eq!(server.get(&eve, "/changes").await, json!([]));
    let changes = server.get(&root, "/changes").await;
    assert_eq!(changes[0]["summary"], "First Light");
    assert!(changes[0]["kept_bytes"].as_i64().unwrap() > 0);
    let path = format!("/changes/{}/undo", changes[0]["id"]);
    server
        .fails("POST", &path, &eve.access, Value::Null, "not_found")
        .await;
    assert_eq!(server.undo(&ben).await, 204);
    assert_eq!(server.reload(&ben, &album).await, album);
    assert_eq!(server.found(&ben, "alone").await.0, 1);
    assert_eq!(server.found(&ben, "somebody").await, (0, 0, 0));
    assert_eq!(server.get(&ben, "/changes").await, json!([]));

    for (field, value) in [
        ("title", json!(" ")),
        ("year", json!(5)),
        ("tracks", json!([])),
        ("artists", json!([])),
        ("cover_id", json!("missing")),
    ] {
        let mut bad = form(&album);
        bad[field] = value;
        assert_eq!(server.edit(&ben, &album, bad).await.0, 422, "{field}");
    }
    assert_eq!(server.reload(&ben, &album).await, album);
}

#[tokio::test]
async fn shared_songs_keep_their_title_and_artists() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let upload = server.upload(&root, "tone.flac").await;
    let (_, first) = server.publish(&root, "One", &[(&upload, "Tone")]).await;
    let copy = server.upload(&ben, "tone-retagged.flac").await;
    let (_, second) = server.publish(&ben, "Two", &[(&copy, "Tone")]).await;

    let mut change = form(&second);
    change["tracks"][0]["title"] = "Tone (Remastered)".into();
    let (status, edited) = server.edit(&ben, &second, change.clone()).await;
    assert_eq!(status, 200, "{edited}");
    assert_eq!(edited["tracks"][0]["title"], "Tone (Remastered)");
    assert_eq!(server.reload(&ben, &first).await, first);

    change["tracks"][0]["artists"] = json!(["Ben"]);
    assert_eq!(server.edit(&ben, &second, change.clone()).await.0, 422);
    let (status, _) = server.edit(&root, &second, change).await;
    assert_eq!(status, 200);
    let first = server.reload(&ben, &first).await;
    assert_eq!(first["tracks"][0]["artists"][0]["name"], "Ben");
}

#[tokio::test]
async fn deleted_albums_wait_in_the_trash() {
    let (server, root) = Server::new().await;
    let (album, songs) = server.album(&root).await;
    let (_, list) = server
        .call("POST", "/playlists", &root.access, json!({"name": "Mine"}))
        .await;
    let playlist = format!("/playlists/{}", list["id"].as_str().unwrap());
    let songs_path = format!("{playlist}/songs");
    let add = json!({"recording_ids": songs});
    server.ok(&root, "POST", &songs_path, add).await;
    let before = server.get(&root, &playlist).await;

    assert_eq!(server.delete(&root, &album).await, 204);
    assert_eq!(server.get(&root, "/artists").await["total"], 0);
    assert_eq!(server.found(&root, "light").await, (0, 0, 0));
    assert_eq!(server.files("music").len(), 3);
    server.state.clean_up().await;
    assert_eq!(server.files("music").len(), 3);
    assert_eq!(server.undo(&root).await, 204);
    assert_eq!(server.reload(&root, &album).await, album);
    let after = server.get(&root, &playlist).await;
    assert_eq!(after["songs"], before["songs"]);

    // Publishing the same music again takes its place.
    assert_eq!(server.delete(&root, &album).await, 204);
    let again = server.upload(&root, "tone.flac").await;
    let (_, new) = server.publish(&root, "New", &[(&again, "New")]).await;
    assert_eq!(server.undo(&root).await, 422);
    assert_eq!(server.get(&root, "/releases").await["total"], 1);
    assert_eq!(server.reload(&root, &new).await, new);

    // Emptying it keeps what is in use.
    let change = server.get(&root, "/changes").await[0]["id"].to_string();
    let path = format!("/changes/{change}");
    server.ok(&root, "DELETE", &path, Value::Null).await;
    assert_eq!(server.files("music").len(), 1);

    assert_eq!(server.delete(&root, &new).await, 204);
    server.empty_trash().await;
    assert!(server.files("music").is_empty());
    assert_eq!(server.get(&root, "/changes").await, json!([]));
}

#[tokio::test]
async fn changes_are_undone_in_order() {
    let (server, root) = Server::new().await;
    let (album, _) = server.album(&root).await;
    for title in ["Two", "Three"] {
        let mut change = form(&album);
        change["title"] = title.into();
        assert_eq!(server.edit(&root, &album, change).await.0, 200);
    }
    let changes = server.get(&root, "/changes").await;
    assert_eq!(changes[0]["blockers"], 0);
    assert_eq!(changes[1]["blockers"], 1);
    let path = format!("/changes/{}/undo", changes[1]["id"]);
    let refused = server.call("POST", &path, &root.access, Value::Null).await;
    assert_eq!(refused.0, 422);
    assert_eq!(server.undo(&root).await, 204);
    assert_eq!(server.undo(&root).await, 204);
    assert_eq!(server.reload(&root, &album).await, album);
}

#[tokio::test]
async fn artists_can_be_renamed_and_combined() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let (album, _) = server.album(&root).await;
    let mut change = form(&album);
    change["tracks"][0]["artists"] = json!(["Test Artist", "T. Artist"]);
    change["tracks"][1]["artists"] = json!(["T. Artist"]);
    let (_, album) = server.edit(&root, &album, change).await;
    let artists = &album["tracks"][0]["artists"];
    let keep = format!("/artists/{}", artists[0]["id"].as_str().unwrap());
    let other = artists[1]["id"].as_str().unwrap();

    let name = json!({"name": "t. ARTIST"});
    server
        .fails("PATCH", &keep, &ben.access, name.clone(), "forbidden")
        .await;
    server
        .fails("PATCH", &keep, &root.access, name, "invalid_request")
        .await;

    let merge = format!("{keep}/merge");
    server
        .ok(&root, "POST", &merge, json!({"from": [other]}))
        .await;
    let merged = server.reload(&root, &album).await;
    for track in merged["tracks"].as_array().unwrap() {
        assert_eq!(track["artists"].as_array().unwrap().len(), 1, "{track}");
        assert_eq!(track["artists"][0], artists[0]);
    }
    assert_eq!(server.get(&root, "/artists").await["total"], 1);
    assert_eq!(
        server.get(&root, &keep).await["artist"]["name"],
        "test artist"
    );
    let gone = format!("/artists/{other}");
    server
        .fails("GET", &gone, &root.access, Value::Null, "not_found")
        .await;

    // Old names still lead to the same artist.
    let name = json!({"name": "The Tester"});
    server.ok(&root, "PATCH", &keep, name).await;
    let mut change = form(&merged);
    change["artists"] = json!(["T. Artist", "test artist"]);
    let (_, album) = server.edit(&root, &album, change).await;
    assert_eq!(album["release"]["artists"].as_array().unwrap().len(), 1);
    assert_eq!(album["release"]["artists"][0]["name"], "The Tester");
    assert_eq!(server.found(&root, "tester").await.2, 1);

    assert_eq!(server.undo(&root).await, 204);
    assert_eq!(server.undo(&root).await, 204);
    assert_eq!(server.get(&root, "/artists").await["total"], 2);
}

#[tokio::test]
async fn albums_can_be_combined() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let (album, songs) = server.album(&root).await;
    let copy = server.upload(&root, "tone-retagged.flac").await;
    let extra = server.upload(&root, "tone.m4a").await;
    let (status, other) = server
        .publish(&root, "Bonus", &[(&copy, "Déjà Vu"), (&extra, "Encore")])
        .await;
    assert_eq!(status, 200, "{other}");
    let path = format!("/releases/{}/merge", id(&album));
    let body = json!({"from": [id(&other)]});
    server
        .fails("POST", &path, &ben.access, body.clone(), "forbidden")
        .await;
    let itself = json!({"from": [id(&album)]});
    server
        .fails("POST", &path, &root.access, itself, "invalid_request")
        .await;
    server.ok(&root, "POST", &path, body).await;
    let merged = server.reload(&root, &album).await;
    // Both of its songs were on this album already.
    assert_eq!(merged["tracks"].as_array().unwrap().len(), songs.len());
    assert_eq!(server.get(&root, "/releases").await["total"], 1);
    assert_eq!(server.undo(&root).await, 204);
    assert_eq!(server.reload(&root, &other).await, other);

    // Different songs in the same places become another disc.
    let mut change = form(&album);
    change["tracks"].as_array_mut().unwrap().truncate(1);
    let (_, album) = server.edit(&root, &album, change).await;
    let mut change = form(&other);
    change["tracks"].as_array_mut().unwrap().remove(0);
    change["tracks"][0]["number"] = 1.into();
    let (_, other) = server.edit(&root, &other, change).await;
    let body = json!({"from": [id(&other)]});
    server.ok(&root, "POST", &path, body).await;
    let merged = server.reload(&root, &album).await;
    let places = merged["tracks"].as_array().unwrap().iter();
    let places = places.map(|t| (t["disc"].as_i64(), t["number"].as_i64()));
    let places: Vec<_> = places.collect();
    assert_eq!(places, [(Some(1), Some(1)), (Some(2), Some(1))]);
}

#[tokio::test]
async fn lyrics_belong_to_the_song() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let eve = server.join(&root, "eve", "contributor").await;
    let upload = server.upload(&ben, "tone.flac").await;
    let release = json!({"title": "Tones", "kind": "single", "artists": ["Ben"], "tracks": [
        {"upload_id": upload["id"], "disc": 1, "number": 1, "title": "Tone", "artists": ["Ben"],
            "lyrics": "[00:01.00]Beep\r\n[00:02.00]Boop\n"}]});
    let (status, album) = server.call("POST", "/releases", &ben.access, release).await;
    assert_eq!(status, 200, "{album}");
    let song = album["tracks"][0]["recording_id"].as_str().unwrap();
    let path = format!("/recordings/{song}/lyrics");
    let first = json!({"text": "[00:01.00]Beep\n[00:02.00]Boop", "can_edit": true});
    assert_eq!(server.get(&ben, &path).await, first);
    assert_eq!(server.get(&eve, &path).await["can_edit"], false);

    let new = json!({"text": "Hum"});
    server
        .fails("PUT", &path, &eve.access, new.clone(), "forbidden")
        .await;
    server.ok(&ben, "PUT", &path, new.clone()).await;
    server.ok(&ben, "PUT", &path, new).await;
    assert_eq!(server.get(&ben, &path).await["text"], "Hum");
    // Saving the same text again is not a change.
    assert_eq!(
        server.get(&ben, "/changes").await.as_array().unwrap().len(),
        1
    );
    server.ok(&ben, "PUT", &path, json!({"text": " \n"})).await;
    assert_eq!(server.get(&ben, &path).await["text"], "");
    assert_eq!(server.undo(&ben).await, 204);
    assert_eq!(server.undo(&ben).await, 204);
    assert_eq!(server.get(&ben, &path).await, first);
    let long = json!({"text": "x".repeat(100_001)});
    server
        .fails("PUT", &path, &ben.access, long, "invalid_request")
        .await;
}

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

#[tokio::test]
async fn songs_that_sound_alike_can_be_combined() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let (album, songs) = server.album(&root).await;
    let files = album["tracks"].as_array().unwrap().iter();
    let files: Vec<_> = files.map(|t| t["audio"]["id"].as_str().unwrap()).collect();
    for (file, seed) in files.iter().zip([5, 5, 6]) {
        let path = format!("/audio/{file}/fingerprint");
        let data = json!({"data": fingerprint(seed)});
        server
            .fails("PUT", &path, &ben.access, data.clone(), "forbidden")
            .await;
        server.ok(&root, "PUT", &path, data).await;
    }
    server
        .fails("GET", "/duplicates", &ben.access, Value::Null, "forbidden")
        .await;
    let found = server.get(&root, "/duplicates").await;
    let pairs = found["pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 1, "{found}");
    assert_eq!(pairs[0]["similarity"], 1.0);
    let details = server.reload(&root, &album).await;
    assert_eq!(details["possible_duplicates"], 2);

    let pair = json!({"first": songs[1], "second": songs[0]});
    let lyrics = format!("/recordings/{}/lyrics", songs[1]);
    server
        .ok(&root, "PUT", &lyrics, json!({"text": "La"}))
        .await;
    let (_, list) = server
        .call("POST", "/playlists", &root.access, json!({"name": "Mine"}))
        .await;
    let playlist = format!("/playlists/{}", list["id"].as_str().unwrap());
    let add = json!({"recording_ids": [songs[1], songs[2]]});
    let path = format!("{playlist}/songs");
    server.ok(&root, "POST", &path, add).await;

    let path = format!("/recordings/{}/merge", songs[0]);
    server
        .ok(&root, "POST", &path, json!({"from": songs[1]}))
        .await;
    let merged = server.reload(&root, &album).await;
    assert_eq!(merged["tracks"][1]["recording_id"], songs[0].as_str());
    assert_eq!(merged["tracks"][1]["title"], "Back in Time");
    assert_eq!(merged["possible_duplicates"], 0);
    let list = server.get(&root, &playlist).await;
    assert_eq!(
        list["songs"][0]["recording_id"],
        songs[0].as_str(),
        "{list}"
    );
    let kept = format!("/recordings/{}/lyrics", songs[0]);
    assert_eq!(server.get(&root, &kept).await["text"], "La");
    assert_eq!(server.files("music").len(), 3);

    assert_eq!(server.undo(&root).await, 204);
    assert_eq!(server.reload(&root, &album).await, details);
    assert_eq!(server.get(&root, &lyrics).await["text"], "La");
    server.ok(&root, "POST", "/duplicates/dismiss", pair).await;
    let found = server.get(&root, "/duplicates").await;
    assert_eq!(found["pairs"], json!([]));
}

type Seen = Arc<Mutex<Vec<(String, HeaderMap)>>>;

/// Stands in for all three services, and is busy the first time.
async fn services(seen: Seen) -> String {
    let app = Router::new().fallback(move |request: Request| {
        let seen = seen.clone();
        async move {
            let uri = request.uri().to_string();
            let mut seen = seen.lock().unwrap();
            seen.push((uri.clone(), request.headers().clone()));
            if seen.len() == 1 {
                return (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "1")]).into_response();
            }
            let credit = json!([{"name": "Miles", "joinphrase": " & "}, {"name": "Bill"}]);
            let group = json!({"id": "group", "primary-type": "Album",
                "secondary-types": ["Compilation"], "first-release-date": "1959-08-17"});
            let mbid = "e32a3f0b-1c19-3170-bb1c-650893774744";
            let path = request.uri().path();
            if path == "/mb/release/" {
                axum::Json(json!({"releases": [{"id": mbid, "title": "Blue", "score": 100,
                    "artist-credit": credit, "release-group": {"id": "group", "primary-type": "EP"},
                    "date": "1987", "track-count": 5, "media": [{"format": "CD"}]}]}))
                .into_response()
            } else if path.starts_with("/mb/release/") {
                axum::Json(json!({"id": mbid, "title": "Blue", "artist-credit": credit,
                    "release-group": group, "date": "1987", "media": [{"position": 2, "tracks": [
                        {"title": "So What", "position": 3, "length": 545426, "artist-credit": credit}
                    ]}]}))
                .into_response()
            } else if path == "/art/release-group/group/front-500" {
                Body::from(PNG).into_response()
            } else if path == "/lrc/search" {
                axum::Json(json!([
                    {"trackName": "A", "artistName": "B", "duration": 100.0, "syncedLyrics": "[00:01.00]x"},
                    {"trackName": "A", "artistName": "B", "duration": 201.0, "plainLyrics": "plain"},
                    {"trackName": "A", "artistName": "B", "duration": 200.0, "instrumental": true},
                ]))
                .into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

#[tokio::test]
async fn music_is_looked_up_online_once_allowed() {
    let seen = Seen::default();
    let base = services(seen.clone()).await;
    let (server, root) = Server::new().await;
    server.db.close().await;
    let (mb, art, lrc) = (
        format!("{base}/mb"),
        format!("{base}/art"),
        format!("{base}/lrc"),
    );
    let settings = [
        ("CANTUS_MUSICBRAINZ_URL", mb.as_str()),
        ("CANTUS_COVER_ART_URL", &art),
        ("CANTUS_LRCLIB_URL", &lrc),
    ];
    let server = Server::open_with(server.data, &settings).await;
    let ben = server.join(&root, "ben", "contributor").await;
    let eve = server.join(&root, "eve", "listener").await;

    let find = "/lookup/releases?title=Kind%20of%20Blue%20(OR)&artist=Miles&tracks=5";
    server
        .fails("GET", find, &ben.access, Value::Null, "lookup_disabled")
        .await;
    assert_eq!(server.get(&ben, "/lookup").await["enabled"], false);
    let contact = json!({"enabled": true, "contact": "https://music.example"});
    let path = "/settings/lookup";
    server
        .fails("PUT", path, &ben.access, contact.clone(), "forbidden")
        .await;
    for bad in ["", "nobody", "a@b.c\r\nx: y", "http://a (b)"] {
        let bad = json!({"enabled": true, "contact": bad});
        server
            .fails("PUT", path, &root.access, bad, "invalid_request")
            .await;
    }
    server.ok(&root, "PUT", path, contact.clone()).await;
    assert_eq!(server.get(&root, path).await, contact);
    assert!(seen.lock().unwrap().is_empty());
    server
        .fails("GET", find, &eve.access, Value::Null, "forbidden")
        .await;

    // Busy at first, and asked only once for the same thing.
    let found = server.get(&ben, find).await;
    assert_eq!(server.get(&ben, find).await, found);
    assert_eq!(found[0]["kind"], "ep");
    assert_eq!(found[0]["artists"], json!(["Miles", "Bill"]));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let agent = seen[0].1["user-agent"].to_str().unwrap();
        assert!(agent.ends_with("( https://music.example )"), "{agent}");
        let query = "query=release%3A%28kind+of+blue+or%29+AND+artist%3A%28miles%29";
        assert!(seen[0].0.contains(query), "{}", seen[0].0);
    }

    let path = format!("/lookup/releases/{}", found[0]["id"].as_str().unwrap());
    let details = server.get(&ben, &path).await;
    assert_eq!(details["year"], 1959);
    assert_eq!(details["kind"], "compilation");
    assert_eq!(details["tracks"][0]["disc"], 2);
    assert_eq!(details["tracks"][0]["number"], 3);
    let (status, cover) = server
        .call("POST", &format!("{path}/cover"), &ben.access, Value::Null)
        .await;
    assert_eq!(status, 200, "{cover}");
    assert_eq!(server.files("images").len(), 1);

    let lyrics = server
        .get(&ben, "/lookup/lyrics?title=A&artist=B&duration_ms=200000")
        .await;
    assert_eq!(lyrics.as_array().unwrap().len(), 2);
    assert_eq!(lyrics[0]["text"], "plain");
    assert_eq!(lyrics[1]["synced"], true);

    // Off keeps the address for the next time.
    let off = json!({"enabled": false, "contact": "https://music.example"});
    let path = "/settings/lookup";
    server.ok(&root, "PUT", path, off.clone()).await;
    assert_eq!(server.get(&root, path).await, off);
    assert_eq!(server.get(&ben, "/lookup").await["enabled"], false);
    server
        .fails("GET", find, &ben.access, Value::Null, "lookup_disabled")
        .await;
    let none = json!({"enabled": false, "contact": null});
    server.ok(&root, "PUT", path, none.clone()).await;
    assert_eq!(server.get(&root, path).await, none);
}

#[tokio::test]
async fn one_song_can_be_corrected() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let eve = server.join(&root, "eve", "contributor").await;
    let (album, songs) = server.album(&ben).await;
    let path = format!("/recordings/{}", songs[0]);
    let before = server.get(&eve, &path).await;
    assert_eq!(before["added_by"], album["release"]["added_by"]);
    let change = json!({"title": " Other  name ", "artists": ["New", "Newer"]});
    server
        .fails("PUT", &path, &eve.access, change.clone(), "forbidden")
        .await;
    server.ok(&ben, "PUT", &path, change).await;
    let after = server.get(&eve, &path).await;
    assert_eq!(after["title"], "Other name");
    assert_eq!(after["artists"][1]["name"], "Newer");
    assert_eq!(
        server.reload(&ben, &album).await["tracks"][0]["title"],
        "Other name"
    );
    assert_eq!(server.found(&ben, "other").await.0, 1);
    assert_eq!(server.found(&ben, "newer").await, (1, 0, 1));
    assert_eq!(server.undo(&ben).await, 204);
    assert_eq!(server.get(&eve, &path).await, before);
    assert_eq!(server.found(&ben, "newer").await, (0, 0, 0));
}

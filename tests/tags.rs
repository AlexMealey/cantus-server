//! Tags of songs, and where they come from.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Router, extract::Request, http::StatusCode, response::IntoResponse};
use common::{Device, Server};
use serde_json::{Value, json};

fn names(tags: &Value) -> Vec<&str> {
    let tags = tags.as_array().unwrap().iter();
    tags.map(|tag| tag["name"].as_str().unwrap()).collect()
}

async fn put(server: &Server, device: &Device, path: &str, body: Value) -> Value {
    let (status, reply) = server.call("PUT", path, &device.access, body).await;
    assert_eq!(status, 200, "{path}: {reply}");
    reply
}

fn form(album: &Value, tags: &[Value]) -> Value {
    let tracks = album["tracks"].as_array().unwrap().iter().zip(tags);
    let tracks: Vec<_> = tracks
        .map(|(track, tags)| {
            json!({"id": track["id"], "disc": track["disc"], "number": track["number"],
                "title": track["title"], "artists": ["Test Artist"], "tags": tags})
        })
        .collect();
    json!({"title": "First Light", "kind": "album", "artists": ["Test Artist"], "tracks": tracks})
}

async fn undo(server: &Server, device: &Device) {
    let changes = server.get(device, "/changes").await;
    let path = format!("/changes/{}/undo", changes[0]["id"]);
    assert_eq!(
        server
            .call("POST", &path, &device.access, Value::Null)
            .await
            .0,
        204
    );
}

#[tokio::test]
async fn songs_have_tags_that_can_be_found_and_undone() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let (album, songs) = server.album(&ben).await;
    let path = format!("/releases/{}", album["release"]["id"].as_str().unwrap());
    let rock = json!({"name": "Post-Rock", "kind": "genre"});
    let tags = [
        json!([rock, {"name": "calm", "kind": "mood"}]),
        // The same tag in another spelling keeps its name and kind.
        json!([{"name": "post rock"}, {"name": "live"}]),
        json!([]),
    ];
    let edited = put(&server, &ben, &path, form(&album, &tags)).await;
    assert_eq!(names(&edited["tracks"][0]["tags"]), ["Post-Rock", "calm"]);
    assert_eq!(names(&edited["tracks"][1]["tags"]), ["Post-Rock", "live"]);
    assert_eq!(edited["tracks"][1]["tags"][0]["kind"], "genre");

    let all = server.get(&ben, "/tags").await;
    assert_eq!(names(&all), ["Post-Rock", "calm", "live"]);
    assert_eq!(all[0]["song_count"], 2);
    let tag = server
        .get(&ben, &format!("/tags/{}", all[0]["id"].as_str().unwrap()))
        .await;
    assert_eq!(tag["songs"].as_array().unwrap().len(), 2);
    assert_eq!(tag["releases"][0]["title"], "First Light");
    let calm = server
        .get(&ben, &format!("/tags/{}", all[1]["id"].as_str().unwrap()))
        .await;
    assert_eq!(calm["releases"], json!([]), "only one of three songs");
    let artist = album["release"]["artists"][0]["id"].as_str().unwrap();
    let artist = server.get(&ben, &format!("/artists/{artist}")).await;
    assert_eq!(artist["tags"][0]["name"], "Post-Rock");

    let found = server.get(&ben, "/search?q=post%20rock").await;
    assert_eq!(names(&found["tags"]), ["Post-Rock"]);
    assert_eq!(found["songs"].as_array().unwrap().len(), 2);

    // Leaving tags out keeps them.
    let song = format!("/recordings/{}", songs[0]);
    let body = json!({"title": "Déjà Vu", "artists": ["Test Artist"]});
    assert_eq!(
        names(&put(&server, &ben, &song, body.clone()).await["tags"]).len(),
        2
    );
    let mut without = body.clone();
    without["tags"] = json!([rock]);
    assert_eq!(
        names(&put(&server, &ben, &song, without).await["tags"]),
        ["Post-Rock"]
    );
    assert_eq!(
        names(&server.get(&ben, "/tags").await),
        ["Post-Rock", "live"]
    );
    assert_eq!(server.get(&ben, "/search?q=calm").await["tags"], json!([]));
    undo(&server, &ben).await;
    assert_eq!(
        names(&server.get(&ben, &song).await["tags"]),
        ["Post-Rock", "calm"]
    );

    for bad in [
        json!([{"name": " "}]),
        json!([{"name": "x".repeat(61)}]),
        json!(
            (0..31)
                .map(|n| json!({"name": n.to_string()}))
                .collect::<Vec<_>>()
        ),
    ] {
        let mut body = body.clone();
        body["tags"] = bad;
        server
            .fails("PUT", &song, &ben.access, body, "invalid_request")
            .await;
    }

    // A song that takes the place of another gets its tags too, and gives them back.
    let keep = format!("/recordings/{}/merge", songs[2]);
    let merge = json!({"from": songs[0]});
    assert_eq!(server.call("POST", &keep, &root.access, merge).await.0, 204);
    let kept = format!("/recordings/{}", songs[2]);
    assert_eq!(
        names(&server.get(&ben, &kept).await["tags"]),
        ["Post-Rock", "calm"]
    );
    undo(&server, &root).await;
    assert_eq!(server.get(&ben, &kept).await["tags"], json!([]));
    assert_eq!(names(&server.get(&ben, &song).await["tags"]).len(), 2);

    // So does an album that comes back from the trash.
    assert_eq!(server.delete(&ben, &album).await, 204);
    assert_eq!(server.get(&ben, "/tags").await, json!([]));
    undo(&server, &ben).await;
    assert_eq!(server.get(&ben, &path).await["tracks"], edited["tracks"]);
}

type Seen = Arc<Mutex<Vec<String>>>;

/// Stands in for MusicBrainz and Last.fm.
async fn services(seen: Seen) -> String {
    let app = Router::new().fallback(move |request: Request| {
        let seen = seen.clone();
        async move {
            let uri = request.uri().to_string();
            seen.lock().unwrap().push(uri.clone());
            let mbid = "e32a3f0b-1c19-3170-bb1c-650893774744";
            let credit = json!([{"name": "Test Artist", "artist": {"genres": [{"name": "noise", "count": 1}]}}]);
            let tags = |tags: Value| json!({"toptags": {"tag": tags}});
            let reply = if uri.starts_with("/mb/release/?") {
                json!({"releases": [
                    {"id": mbid, "title": "First Light!", "artist-credit": credit, "track-count": 4},
                    {"id": mbid, "title": "First Light!", "artist-credit": credit, "track-count": 3}]})
            } else if uri.starts_with("/mb/release/") {
                json!({"id": mbid, "title": "First Light", "artist-credit": credit, "release-group":
                    {"id": "g", "genres": [{"name": "ambient", "count": 2}, {"name": "drone", "count": 7}, {"name": "pop", "count": 0}]}})
            } else if uri.contains("track.gettoptags") {
                tags(json!([{"name": "melancholy", "count": 100}, {"name": "seen live", "count": 90}]))
            } else if uri.contains("artist.gettoptags") {
                tags(json!([{"name": "Test Artist", "count": 100}, {"name": "Drone", "count": 80}, {"name": "rare", "count": 2}]))
            } else {
                return StatusCode::NOT_FOUND.into_response();
            };
            axum::Json(reply).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

#[tokio::test]
async fn tags_are_suggested_and_added_to_the_whole_library() {
    let seen = Seen::default();
    let base = services(seen.clone()).await;
    let (server, root) = Server::new().await;
    server.db.close().await;
    let (mb, fm) = (format!("{base}/mb"), format!("{base}/fm/2.0/"));
    let settings = [
        ("CANTUS_MUSICBRAINZ_URL", mb.as_str()),
        ("CANTUS_LASTFM_URL", &fm),
    ];
    let server = Server::open_with(server.data, &settings).await;
    let ben = server.join(&root, "ben", "contributor").await;
    let (album, songs) = server.album(&ben).await;

    server
        .fails("POST", "/tag-search", &ben.access, Value::Null, "forbidden")
        .await;
    server
        .fails(
            "POST",
            "/tag-search",
            &root.access,
            Value::Null,
            "lookup_disabled",
        )
        .await;
    put(
        &server,
        &root,
        "/settings/lookup",
        json!({"contact": "https://music.example"}),
    )
    .await;

    // MusicBrainz alone
    let query = "/lookup/tags?artist=Test%20Artist&album=First%20Light&tracks=3";
    let found = server.get(&ben, query).await;
    assert_eq!(names(&found), ["drone", "ambient"]);
    assert_eq!(
        found[0],
        json!({"name": "drone", "kind": "genre", "source": "musicbrainz"})
    );

    // With Last.fm, whose key stays secret
    let key = "0123456789abcdef0123456789abcdef";
    let path = "/settings/lastfm";
    server
        .fails("PUT", path, &ben.access, json!({"key": key}), "forbidden")
        .await;
    server
        .fails(
            "PUT",
            path,
            &root.access,
            json!({"key": "x&y"}),
            "invalid_request",
        )
        .await;
    assert_eq!(
        put(&server, &root, path, json!({"key": key})).await,
        json!({"enabled": true})
    );
    assert_eq!(server.get(&root, path).await, json!({"enabled": true}));
    let found = server.get(&ben, &format!("{query}&title=Back")).await;
    assert_eq!(names(&found), ["drone", "ambient", "melancholy"]);
    assert_eq!(found[2]["kind"], "mood");
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|uri| uri.starts_with("/fm/2.0/?method=track"))
    );

    // Everything without tags. A song that has some keeps them.
    let song = format!("/recordings/{}", songs[0]);
    let body = json!({"title": "Déjà Vu", "artists": ["Test Artist"], "tags": [{"name": "mine"}]});
    put(&server, &root, &song, body).await;
    let before = seen.lock().unwrap().len();
    let (status, _) = server
        .call("POST", "/tag-search", &root.access, Value::Null)
        .await;
    assert_eq!(status, 200);
    let mut progress = Value::Null;
    for _ in 0..100 {
        progress = server.get(&root, "/tag-search").await;
        if progress["running"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        progress,
        json!({"running": false, "done": 1, "total": 1, "tagged": 1, "error": null})
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        before,
        "it was looked up just now"
    );
    let path = format!("/releases/{}", album["release"]["id"].as_str().unwrap());
    let tracks = server.get(&ben, &path).await["tracks"].clone();
    assert_eq!(names(&tracks[0]["tags"]), ["mine"]);
    assert_eq!(names(&tracks[2]["tags"]), ["ambient", "drone"]);
    assert_eq!(server.get(&root, "/changes").await[0]["kind"], "find_tags");
    undo(&server, &root).await;
    assert_eq!(
        server.get(&ben, &path).await["tracks"][2]["tags"],
        json!([])
    );
    assert_eq!(
        server
            .call("DELETE", "/tag-search", &root.access, Value::Null)
            .await
            .0,
        204
    );
}

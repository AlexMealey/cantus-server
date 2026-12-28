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

/// Stands in for MusicBrainz.
async fn services(seen: Seen) -> String {
    let app = Router::new().fallback(move |request: Request| {
        let seen = seen.clone();
        async move {
            let uri = request.uri().to_string();
            seen.lock().unwrap().push(uri.clone());
            let mbid = "e32a3f0b-1c19-3170-bb1c-650893774744";
            let credit = json!([{"name": "Test Artist", "artist": {"genres": [{"name": "noise", "count": 1}]}}]);
            let reply = if uri.starts_with("/mb/release/?") {
                json!({"releases": [
                    {"id": mbid, "title": "First Light!", "artist-credit": credit, "track-count": 4},
                    {"id": mbid, "title": "First Light!", "artist-credit": credit, "track-count": 3}]})
            } else if uri.starts_with("/mb/release/") {
                json!({"id": mbid, "title": "First Light", "artist-credit": credit, "release-group":
                    {"id": "g", "genres": [{"name": "ambient", "count": 2}, {"name": "drone", "count": 7}, {"name": "pop", "count": 0}]}})
            } else if uri.starts_with("/mb/recording/") {
                let place = |id: &str, kind: &str| json!({"id": id, "title": "First Light", "release-group":
                    {"id": "g", "primary-type": "Album", "secondary-types": if kind.is_empty() { json!([]) } else { json!([kind]) }}});
                let on = match uri.contains("compiled") {
                    true => json!([place(mbid, "Compilation")]),
                    false => json!([place("other", "Compilation"), place(mbid, "")]),
                };
                let title = if uri.contains("compiled") { "Compiled" } else { "Back" };
                json!({"recordings": [{"title": title, "score": 100, "length": 200000, "artist-credit": credit, "releases": on}]})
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
    let mb = format!("{base}/mb");
    let settings = [("CANTUS_MUSICBRAINZ_URL", mb.as_str())];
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
        json!({"enabled": true, "contact": "https://music.example"}),
    )
    .await;

    // An album
    let query = "/lookup/tags?artist=Test%20Artist&album=First%20Light&tracks=3";
    let found = server.get(&ben, query).await;
    assert_eq!(names(&found), ["drone", "ambient"]);
    assert_eq!(found[0], json!({"name": "drone", "kind": "genre"}));

    // One song has those of its album, but not those of a compilation.
    let song = "/lookup/tags?artist=Test%20Artist&title=";
    let found = server.get(&ben, &format!("{song}Back")).await;
    assert_eq!(names(&found), ["drone", "ambient"]);
    for none in ["Compiled", "Back&duration_ms=90000", "Unknown"] {
        let found = server.get(&ben, &format!("{song}{none}")).await;
        assert_eq!(found, json!([]), "{none}");
    }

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

async fn post(server: &Server, device: &Device, path: &str, body: Value) -> Value {
    let (status, reply) = server.call("POST", path, &device.access, body).await;
    assert!(status < 300, "{path}: {reply}");
    reply
}

/// Finds the ID of a tag in use.
async fn id(server: &Server, device: &Device, name: &str) -> String {
    let all = server.get(device, "/tags").await;
    let mut all = all.as_array().unwrap().iter();
    let tag = all.find(|tag| tag["name"] == name).expect(name);
    tag["id"].as_str().unwrap().into()
}

fn titles(matches: &Value) -> Vec<&str> {
    let songs = matches["songs"].as_array().unwrap().iter();
    songs.map(|song| song["title"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn tags_of_many_songs_change_at_once() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let eve = server.join(&root, "eve", "contributor").await;
    let (album, songs) = server.album(&ben).await;
    let path = format!("/releases/{}", album["release"]["id"].as_str().unwrap());
    let tags = [
        json!([{"name": "ambient"}, {"name": "pop"}, {"name": "drone"}]),
        json!([{"name": "ambient"}, {"name": "live"}]),
        json!([{"name": "ambient"}, {"name": "pop"}, {"name": "live"}]),
    ];
    let edited = put(&server, &ben, &path, form(&album, &tags)).await;
    let all: Vec<_> = edited["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|track| track["title"].as_str().unwrap().to_owned())
        .collect();
    let ambient = id(&server, &ben, "ambient").await;
    let pop = id(&server, &ben, "pop").await;
    let live = id(&server, &ben, "live").await;

    // All with the tag, in the order of the album, and what else they have
    let search = json!({"with": [ambient]});
    let found = post(&server, &ben, "/tags/match", search).await;
    assert_eq!(titles(&found), all);
    assert_eq!(names(&found["others"]), ["live", "pop", "drone"]);
    assert_eq!(found["others"][1]["song_count"], 2);
    assert_eq!(
        names(&found["songs"][0]["tags"]),
        ["ambient", "drone", "pop"]
    );
    // Only those that would change
    let search = json!({"with": [ambient], "remove": [pop]});
    let found = post(&server, &ben, "/tags/match", search.clone()).await;
    assert_eq!(titles(&found), [&*all[0], &*all[2]]);
    assert_eq!((&found["total"], &found["locked"]), (&json!(2), &json!(0)));
    let without = json!({"with": [ambient, pop, pop], "without": [live], "remove": [pop]});
    let found = post(&server, &ben, "/tags/match", without).await;
    assert_eq!(titles(&found), [&*all[0]]);
    let add = json!({"with": [ambient], "add": ["LIVE"]});
    let found = post(&server, &ben, "/tags/match", add).await;
    assert_eq!(titles(&found), [&*all[0]]);
    let both = json!({"with": [ambient], "remove": [live], "add": ["live"]});
    let found = post(&server, &ben, "/tags/match", both).await;
    assert_eq!(titles(&found), [&*all[0]], "it would stay on the others");
    let new = json!({"with": [ambient], "add": ["unheard"]});
    let found = post(&server, &ben, "/tags/match", new).await;
    assert_eq!(found["total"], 3);
    server
        .fails(
            "POST",
            "/tags/match",
            &ben.access,
            json!({"with": []}),
            "invalid_request",
        )
        .await;

    // Other people's songs are counted, but stay as they are.
    let found = post(&server, &eve, "/tags/match", search).await;
    assert_eq!((&found["total"], &found["locked"]), (&json!(0), &json!(2)));
    assert_eq!(found["songs"], json!([]));
    let change =
        json!({"recording_ids": songs, "remove": [pop], "add": [{"name": "Calm", "kind": "mood"}]});
    server
        .fails(
            "POST",
            "/tags/replace",
            &eve.access,
            change.clone(),
            "forbidden",
        )
        .await;

    let mut with_unknown = change.clone();
    let ids = with_unknown["recording_ids"].as_array_mut().unwrap();
    ids.push(json!("gone"));
    let reply = post(&server, &ben, "/tags/replace", with_unknown).await;
    assert_eq!(reply["changed"], 3);
    let tracks = server.get(&ben, &path).await["tracks"].clone();
    assert_eq!(names(&tracks[0]["tags"]), ["Calm", "ambient", "drone"]);
    assert_eq!(names(&tracks[1]["tags"]), ["Calm", "ambient", "live"]);
    assert_eq!(server.get(&ben, "/search?q=pop").await["songs"], json!([]));
    let calm = server.get(&ben, "/search?q=calm").await;
    assert_eq!(calm["songs"].as_array().unwrap().len(), 3);
    let last = server.get(&ben, "/changes").await[0].clone();
    assert_eq!(last["kind"], "change_tags");
    assert_eq!(last["summary"], "pop → Calm");
    let reply = post(&server, &ben, "/tags/replace", change).await;
    assert_eq!(reply["changed"], 0);
    assert_eq!(server.get(&ben, "/changes").await[0], last, "nothing new");
    undo(&server, &ben).await;
    assert_eq!(server.get(&ben, &path).await["tracks"], edited["tracks"]);
    assert_eq!(
        names(&server.get(&ben, "/search?q=pop").await["tags"]),
        ["pop"]
    );

    // One song that gets too many stops everything.
    let many: Vec<_> = (0..28).map(|n| json!({"name": format!("t{n}")})).collect();
    let change = json!({"recording_ids": songs, "add": many});
    server
        .fails(
            "POST",
            "/tags/replace",
            &ben.access,
            change,
            "invalid_request",
        )
        .await;
    assert_eq!(server.get(&ben, &path).await["tracks"], edited["tracks"]);
}

#[tokio::test]
async fn whole_tags_are_renamed_combined_and_deleted() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "contributor").await;
    let (album, _) = server.album(&ben).await;
    let path = format!("/releases/{}", album["release"]["id"].as_str().unwrap());
    let tags = [
        json!([{"name": "electronica"}, {"name": "electronic"}]),
        json!([{"name": "electronica"}]),
        json!([{"name": "calm", "kind": "genre"}]),
    ];
    let edited = put(&server, &ben, &path, form(&album, &tags)).await;
    let electronica = id(&server, &ben, "electronica").await;
    let electronic = id(&server, &ben, "electronic").await;
    let calm = format!("/tags/{}", id(&server, &ben, "calm").await);
    let access = &root.access;

    let mood = json!({"name": "Calm", "kind": "mood"});
    let merge = json!({"from": [electronica]});
    let into = format!("/tags/{electronic}/merge");
    for (method, path, body) in [
        ("PATCH", &calm, &mood),
        ("DELETE", &calm, &Value::Null),
        ("POST", &into, &merge),
    ] {
        server
            .fails(method, path, &ben.access, body.clone(), "forbidden")
            .await;
    }

    // Name and kind
    let (status, tag) = server.call("PATCH", &calm, access, mood).await;
    assert_eq!(status, 200, "{tag}");
    assert_eq!(
        (&tag["name"], &tag["kind"]),
        (&json!("Calm"), &json!("mood"))
    );
    let quiet = json!({"name": "quiet", "kind": "mood"});
    assert_eq!(server.call("PATCH", &calm, access, quiet).await.0, 200);
    let found = server.get(&ben, "/search?q=quiet").await;
    assert_eq!(found["songs"].as_array().unwrap().len(), 1);
    assert_eq!(server.get(&ben, "/search?q=calm").await["songs"], json!([]));
    undo(&server, &root).await;
    undo(&server, &root).await;
    assert_eq!(server.get(&ben, &path).await["tracks"], edited["tracks"]);
    let taken = json!({"name": "Electronic", "kind": "genre"});
    server
        .fails("PATCH", &calm, access, taken, "invalid_request")
        .await;

    // A song with both keeps one.
    post(&server, &root, &into, merge).await;
    let tracks = server.get(&ben, &path).await["tracks"].clone();
    assert_eq!(names(&tracks[0]["tags"]), ["electronic"]);
    assert_eq!(names(&tracks[1]["tags"]), ["electronic"]);
    let gone = format!("/tags/{electronica}");
    server
        .fails("GET", &gone, access, Value::Null, "not_found")
        .await;

    // The name of a tag that no song has any more is free.
    let old = format!("/tags/{electronic}");
    let name = json!({"name": "Electronica", "kind": "other"});
    let (status, tag) = server.call("PATCH", &old, access, name).await;
    assert_eq!(status, 200, "{tag}");
    assert_eq!(
        (&tag["name"], &tag["song_count"]),
        (&json!("Electronica"), &json!(2))
    );
    undo(&server, &root).await;
    undo(&server, &root).await;
    assert_eq!(server.get(&ben, &path).await["tracks"], edited["tracks"]);

    assert_eq!(
        server.call("DELETE", &gone, access, Value::Null).await.0,
        204
    );
    assert_eq!(
        names(&server.get(&ben, "/tags").await),
        ["calm", "electronic"]
    );
    assert_eq!(server.get(&root, "/changes").await[0]["kind"], "delete_tag");
    undo(&server, &root).await;
    assert_eq!(server.get(&ben, &path).await["tracks"], edited["tracks"]);
}

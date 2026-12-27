//! Guests, names that mean several artists, and songs without an album.

mod common;

use common::{Device, PNG, Server};
use serde_json::{Value, json};

fn text(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

fn names(list: &Value) -> Vec<String> {
    let list = list.as_array().unwrap().iter();
    list.map(|item| text(item.get("name").unwrap_or(&item["title"])))
        .collect()
}

impl Server {
    /// Publishes one song and returns the reply.
    async fn song(
        &self,
        device: &Device,
        file: &str,
        title: &str,
        credits: (&[&str], &[&str]),
        loose: bool,
    ) -> Value {
        let upload = self.upload(device, file).await;
        let track = json!({"upload_id": upload["id"], "disc": 1, "number": 1, "title": title,
            "artists": credits.0, "guests": credits.1});
        let album = if loose { "Ignored" } else { "Album" };
        let release = json!({"title": album, "kind": "single", "year": 2001,
            "artists": [credits.0[0]], "tracks": [track], "loose": loose});
        let (status, reply) = self
            .call("POST", "/releases", &device.access, release)
            .await;
        assert_eq!(status, 200, "{reply}");
        reply
    }

    async fn artist(&self, device: &Device, name: &str) -> Value {
        let found = self.get(device, "/artists").await;
        let items = found["items"].as_array().unwrap();
        let artist = items.iter().find(|artist| artist["name"] == name).unwrap();
        self.get(device, &format!("/artists/{}", text(&artist["id"])))
            .await
    }

    async fn undo_last(&self, device: &Device) {
        let changes = self.get(device, "/changes").await;
        let path = format!("/changes/{}/undo", changes[0]["id"]);
        let undone = self.call("POST", &path, &device.access, Value::Null).await;
        assert_eq!(undone.0, 204, "{}", undone.1);
    }
}

#[tokio::test]
async fn guests_have_the_song_on_their_page() {
    let (server, root) = Server::new().await;
    let credits: (&[&str], &[&str]) = (&["Tristam"], &["Braken", "tristam"]);
    let album = server
        .song(&root, "tone.flac", "Flight", credits, false)
        .await;
    let artists = &album["tracks"][0]["artists"];
    assert_eq!(names(artists), ["Tristam", "Braken"]);
    assert_eq!(artists[0]["guest"], false);
    assert_eq!(artists[1]["guest"], true);
    assert_eq!(names(&album["release"]["artists"]), ["Tristam"]);

    let all = server.get(&root, "/artists").await;
    assert_eq!(names(&all["items"]), ["Braken", "Tristam"]);
    let guest = server.artist(&root, "Braken").await;
    assert_eq!(names(&guest["songs"]), ["Flight"]);
    assert_eq!(names(&guest["releases"]), [""; 0]);
    assert_eq!(names(&guest["appears_on"]), ["Album"]);

    // Turning the two around, and back.
    let id = text(&album["tracks"][0]["recording_id"]);
    let path = format!("/recordings/{id}");
    let edit = json!({"title": "Flight", "artists": ["Braken"], "guests": ["Tristam"]});
    let (status, song) = server.call("PUT", &path, &root.access, edit).await;
    assert_eq!(status, 200, "{song}");
    assert_eq!(names(&song["artists"]), ["Braken", "Tristam"]);
    server.undo_last(&root).await;
    let song = server.get(&root, &path).await;
    assert_eq!(song["artists"], *artists);

    // Whoever is a main artist under one name stays one.
    let id = |artist: &Value| text(&artist["artist"]["id"]);
    let main = server.artist(&root, "Tristam").await;
    let merge = json!({"from": [id(&main)]});
    let into = format!("/artists/{}/merge", id(&guest));
    let (status, _) = server.call("POST", &into, &root.access, merge).await;
    assert_eq!(status, 204);
    let song = server.get(&root, &path).await;
    assert_eq!(names(&song["artists"]), ["Braken"]);
    assert_eq!(song["artists"][0]["guest"], false);
    server.undo_last(&root).await;
    assert_eq!(server.get(&root, &path).await["artists"], *artists);
}

#[tokio::test]
async fn names_are_compared_with_the_library() {
    let (server, root) = Server::new().await;
    let credits: (&[&str], &[&str]) = (&["Tristam"], &["Braken"]);
    server
        .song(&root, "tone.flac", "Flight", credits, false)
        .await;
    let ask = json!({"names": ["Tristam", "Tristam,", "Tristam & Braken", "New, Tristam"]});
    let (status, found) = server
        .call("POST", "/artists/match", &root.access, ask)
        .await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(
        found,
        json!([
            {"name": "Tristam,", "split": null, "suggestions": [["Tristam"]]},
            {"name": "Tristam & Braken", "split": ["Tristam", "Braken"], "suggestions": []},
            {"name": "New, Tristam", "split": null, "suggestions": [["New", "Tristam"]]},
        ])
    );
}

#[tokio::test]
async fn songs_without_an_album_stay_out_of_albums() {
    let (server, root) = Server::new().await;
    let image = [
        ("authorization", format!("Bearer {}", root.access)),
        ("content-type", "image/png".into()),
    ];
    let image: Vec<_> = image.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let reply = server
        .raw("POST", "/api/v1/images", &image, PNG.into())
        .await;
    assert_eq!(reply.status(), 200);
    let cover = server.files("images")[0].clone();
    let cover = cover.file_stem().unwrap().to_str().unwrap().to_owned();

    let one = server
        .song(&root, "tone.flac", "One", (&["Ana"], &["Ben"]), true)
        .await;
    let two = server
        .song(&root, "tone.mp3", "Two", (&["Ana"], &[]), true)
        .await;
    assert_eq!(one["release"]["title"], "One");
    assert_eq!(one["release"]["loose"], true);
    // The same audio again adds nothing.
    let again = server
        .song(&root, "tone-retagged.flac", "Three", (&["Cat"], &[]), true)
        .await;
    assert_eq!(again["release"]["id"], one["release"]["id"]);

    let shown = |list: Value| (names(&list["items"]), list["total"].clone());
    let albums = shown(server.get(&root, "/releases").await);
    assert_eq!(albums, (vec![], json!(0)));
    let mut songs = shown(server.get(&root, "/loose-songs").await);
    songs.0.sort();
    assert_eq!(songs, (vec!["One".into(), "Two".into()], json!(2)));
    let ana = server.artist(&root, "Ana").await;
    assert_eq!(ana["artist"]["release_count"], 0);
    assert_eq!(ana["releases"], json!([]));
    assert_eq!(ana["appears_on"], json!([]));
    assert_eq!(names(&ana["songs"]), ["One", "Two"]);
    let found = server.get(&root, "/search?q=one").await;
    assert_eq!(found["releases"], json!([]));
    assert_eq!(names(&found["songs"]), ["One"]);
    assert_eq!(found["songs"][0]["album"]["loose"], true);

    // Its own details change with it.
    let path = format!("/recordings/{}", text(&one["tracks"][0]["recording_id"]));
    let before = server.get(&root, &path).await;
    let own = json!({"cover_id": cover, "year": 1999});
    let edit = json!({"title": "Uno", "artists": ["Ana", "Ben"], "own": own});
    let (status, song) = server.call("PUT", &path, &root.access, edit).await;
    assert_eq!(status, 200, "{song}");
    assert_eq!(song["year"], 1999);
    assert_eq!(song["album"]["title"], "Uno");
    assert_eq!(song["album"]["cover_id"], cover);
    let bad = json!({"title": "Uno", "artists": ["Ana"], "own": {"year": 5}});
    assert_eq!(server.call("PUT", &path, &root.access, bad).await.0, 422);
    server.undo_last(&root).await;
    assert_eq!(server.get(&root, &path).await, before);

    assert_eq!(server.delete(&root, &one).await, 204);
    let changes = server.get(&root, "/changes").await;
    assert_eq!(changes[0]["kind"], "delete_song");
    server.undo_last(&root).await;
    assert_eq!(server.get(&root, &path).await, before);

    // Two of them become an album, which can be taken back too.
    let id = |release: &Value| text(&release["release"]["id"]);
    let merge = json!({"from": [id(&two)]});
    let into = format!("/releases/{}/merge", id(&one));
    let (status, album) = server.call("POST", &into, &root.access, merge).await;
    assert_eq!(status, 200, "{album}");
    assert_eq!(album["release"]["loose"], false);
    let places = album["tracks"].as_array().unwrap().iter();
    let places = places.map(|track| (track["disc"].as_i64(), track["number"].as_i64()));
    assert_eq!(
        places.collect::<Vec<_>>(),
        [(Some(1), Some(1)), (Some(1), Some(2))]
    );
    assert_eq!(server.get(&root, "/releases").await["total"], 1);
    assert_eq!(server.get(&root, "/loose-songs").await["total"], 0);
    server.undo_last(&root).await;
    assert_eq!(server.get(&root, "/releases").await["total"], 0);
    assert_eq!(server.get(&root, "/loose-songs").await["total"], 2);

    // Later it turns up on an album, but is still a song of its own when that goes.
    let copy = server.upload(&root, "tone-retagged.mp3").await;
    let (status, album) = server.publish(&root, "Album", &[(&copy, "Two")]).await;
    assert_eq!(status, 200, "{album}");
    let song = format!("/recordings/{}", text(&two["tracks"][0]["recording_id"]));
    assert_eq!(server.get(&root, &song).await["album"]["title"], "Album");
    assert_eq!(server.get(&root, "/loose-songs").await["total"], 1);
    assert_eq!(server.delete(&root, &album).await, 204);
    assert_eq!(server.get(&root, "/loose-songs").await["total"], 2);

    // Combining copies leaves one song that can be deleted.
    let keep = text(&one["tracks"][0]["recording_id"]);
    let from = json!({"from": two["tracks"][0]["recording_id"]});
    let merge = format!("/recordings/{keep}/merge");
    let (status, _) = server.call("POST", &merge, &root.access, from).await;
    assert_eq!(status, 204);
    assert_eq!(server.delete(&root, &one).await, 204);
    assert_eq!(server.get(&root, "/loose-songs").await["total"], 0);
    assert_eq!(server.get(&root, "/artists").await["total"], 0);
}

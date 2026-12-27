//! Songs that go with others.

mod common;

use axum::{Json, Router, extract::Request};
use common::{Device, Server};
use serde_json::{Value, json};

/// A library made of rows, since only the details matter: song, artist, tags.
async fn fill(server: &Server, user: &Device, songs: &[(&str, &str, &[&str])]) {
    let mut db = server.db.begin().await.unwrap();
    let run = async |db: &mut sqlx::SqliteConnection, sql: &'static str, values: &[&str]| {
        let query = values
            .iter()
            .fold(sqlx::query(sql), |query, value| query.bind(*value));
        query.execute(db).await.unwrap();
    };
    run(&mut db, "INSERT INTO releases (id, title, kind, added_by, created_at) VALUES ('all', 'All', 'compilation', ?, 1)", &[&user.id]).await;
    for (song, artist, tags) in songs {
        run(&mut db, "INSERT INTO audio_files (id, sha256, audio_hash, format, size, duration_ms, bitrate, sample_rate, channels, created_at)
            VALUES (?1, ?1, CAST(?1 AS BLOB), 'mp3', 1, 1000, 1, 44100, 2, 1)", &[song]).await;
        run(&mut db, "INSERT INTO recordings (id, title, audio_file_id, added_by, created_at) VALUES (?1, ?1, ?1, ?2, 1)", &[song, &user.id]).await;
        run(
            &mut db,
            "INSERT OR IGNORE INTO artists VALUES (?1, ?1, lower(?1))",
            &[artist],
        )
        .await;
        run(
            &mut db,
            "INSERT INTO recording_credits (recording_id, position, artist_id) VALUES (?, 0, ?)",
            &[song, artist],
        )
        .await;
        run(
            &mut db,
            "INSERT INTO release_tracks (id, release_id, recording_id, disc, number, title)
            VALUES (?1, 'all', ?1, 1, (SELECT count(*) + 1 FROM release_tracks), ?1)",
            &[song],
        )
        .await;
        for tag in *tags {
            run(
                &mut db,
                "INSERT OR IGNORE INTO tags VALUES (?1, ?1, ?1, 'genre')",
                &[tag],
            )
            .await;
            run(&mut db, "INSERT INTO song_tags VALUES (?, ?)", &[song, tag]).await;
        }
    }
    db.commit().await.unwrap();
}

async fn related(server: &Server, device: &Device, query: Value) -> Vec<String> {
    let (status, found) = server.call("POST", "/related", &device.access, query).await;
    assert_eq!(status, 200, "{found}");
    let found = found.as_array().unwrap().iter();
    let mut found: Vec<_> = found
        .map(|song| song["title"].as_str().unwrap().to_owned())
        .collect();
    found.sort();
    found
}

#[tokio::test]
async fn songs_go_together_by_tags_artists_and_visible_playlists() {
    let (server, root) = Server::new().await;
    let ben = server.join(&root, "ben", "listener").await;
    let songs: &[(&str, &str, &[&str])] = &[
        ("seed", "Ana", &["drone", "live"]),
        ("tagged", "Cleo", &["drone"]),
        ("both", "Dora", &["drone", "live"]),
        ("hers", "Ana", &[]),
        ("secret", "Eva", &[]),
        ("other", "Fay", &["polka"]),
    ];
    fill(&server, &root, songs).await;
    let query = json!({"songs": ["seed"], "limit": 20});
    assert_eq!(
        related(&server, &root, query.clone()).await,
        ["both", "hers", "tagged"]
    );
    let mut fewer = query.clone();
    fewer["exclude"] = json!(["both"]);
    fewer["tag_id"] = json!("live");
    assert!(related(&server, &root, fewer.clone()).await.is_empty());
    fewer["fill"] = json!(true);
    fewer["tag_id"] = Value::Null;
    assert_eq!(
        related(&server, &root, fewer).await,
        ["hers", "other", "secret", "tagged"]
    );

    // What is on someone's playlist shows only once they share it.
    let (_, list) = server
        .call("POST", "/playlists", &root.access, json!({"name": "Mine"}))
        .await;
    let list = format!("/playlists/{}", list["id"].as_str().unwrap());
    let body = json!({"recording_ids": ["seed", "secret"]});
    assert_eq!(
        server
            .call("POST", &format!("{list}/songs"), &root.access, body)
            .await
            .0,
        200
    );
    assert_eq!(related(&server, &root, query.clone()).await.len(), 4);
    assert_eq!(related(&server, &ben, query.clone()).await.len(), 3);
    let share = format!("{list}/shares/{}", ben.id);
    server
        .call("PUT", &share, &root.access, json!({"can_edit": false}))
        .await;
    assert_eq!(
        related(&server, &ben, query).await,
        ["both", "hers", "secret", "tagged"]
    );

    for bad in [
        json!({"songs": [], "limit": 0}),
        json!({"songs": [], "limit": 51}),
    ] {
        server
            .fails("POST", "/related", &ben.access, bad, "invalid_request")
            .await;
    }
}

#[tokio::test]
async fn lastfm_knows_similar_artists() {
    let app = Router::new().fallback(|request: Request| async move {
        assert!(request.uri().to_string().contains("method=artist.getsimilar&artist=Ana"));
        Json(json!({"similarartists": {"artist": [{"name": "CLEO", "match": "0.9"}, {"name": "Nobody", "match": 1}]}}))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/2.0/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let (server, root) = Server::new().await;
    server.db.close().await;
    let server = Server::open_with(server.data, &[("CANTUS_LASTFM_URL", &url)]).await;
    fill(
        &server,
        &root,
        &[
            ("seed", "Ana", &[]),
            ("alike", "Cleo", &[]),
            ("other", "Dora", &[]),
        ],
    )
    .await;
    let query = json!({"songs": ["seed"], "limit": 5});
    assert!(
        related(&server, &root, query.clone()).await.is_empty(),
        "it is off"
    );
    for (path, body) in [
        (
            "/settings/lookup",
            json!({"contact": "https://music.example"}),
        ),
        (
            "/settings/lastfm",
            json!({"key": "0123456789abcdef0123456789abcdef"}),
        ),
    ] {
        assert_eq!(server.call("PUT", path, &root.access, body).await.0, 200);
    }
    assert_eq!(related(&server, &root, query).await, ["alike"]);
}

/// Prints how long it takes with many songs: `cargo test --release --test related -- --ignored --nocapture`
#[tokio::test]
#[ignore = "only measures"]
async fn a_large_library_answers_quickly() {
    let (server, root) = Server::new().await;
    fill(&server, &root, &[]).await;
    for sql in [
        "CREATE TEMP TABLE n AS WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000) SELECT i FROM n",
        "INSERT INTO audio_files (id, sha256, audio_hash, format, size, duration_ms, bitrate, sample_rate, channels, created_at) SELECT i, i, CAST(i AS BLOB), 'mp3', 1, 1000, 1, 44100, 2, 1 FROM n",
        "INSERT INTO recordings (id, title, audio_file_id, added_by, created_at) SELECT i, i, i, (SELECT id FROM users), 1 FROM n",
        "INSERT INTO artists SELECT 'a' || i, i, i FROM n WHERE i <= 1500",
        "INSERT INTO recording_credits SELECT i, 0, 'a' || (1 + i % 1500) FROM n",
        "INSERT INTO release_tracks (id, release_id, recording_id, disc, number, title) SELECT i, 'all', i, 1, i, i FROM n",
        "INSERT INTO tags SELECT 't' || i, i, i, 'genre' FROM n WHERE i <= 200",
        "INSERT INTO song_tags SELECT DISTINCT n.i, 't' || (1 + (n.i * m.i * 7919) % (20 * m.i)) FROM n JOIN n AS m ON m.i <= 5",
        "INSERT INTO playlists (id, owner_id, name) SELECT 'p' || i, (SELECT id FROM users), i FROM n WHERE i <= 50",
        "INSERT INTO playlist_songs SELECT 'p' || p.i, 1 + (n.i * 31 + p.i * 977) % 20000, n.i, (SELECT id FROM users) FROM n JOIN n AS p ON p.i <= 50 WHERE n.i <= 300",
    ] {
        let mut db = server.db.acquire().await.unwrap();
        // One connection has the temporary table, so all of them get it.
        if !sql.starts_with("CREATE") {
            sqlx::query("CREATE TEMP TABLE IF NOT EXISTS n AS WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000) SELECT i FROM n").execute(&mut *db).await.unwrap();
        } else {
            continue;
        }
        sqlx::query(sql).execute(&mut *db).await.unwrap();
    }
    for seeds in [1, 20, 300] {
        let seeds: Vec<_> = (1..=seeds).map(|i| i.to_string()).collect();
        let start = std::time::Instant::now();
        let found = related(&server, &root, json!({"songs": seeds, "limit": 20})).await;
        println!(
            "{} seeds: {} songs in {:?}",
            seeds.len(),
            found.len(),
            start.elapsed()
        );
        assert_eq!(found.len(), 20);
    }
}

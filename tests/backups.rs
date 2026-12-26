mod common;

use std::process::Command;

use cantus_server::{
    backup::{self, Backups},
    db,
};
use common::{PASSWORD, Server, device};
use serde_json::{Value, json};
use tempfile::TempDir;

const DAY: i64 = 24 * 60 * 60;
/// 2026-01-10 at 04:00 UTC
const NIGHT: i64 = 1_768_017_600;

fn names(data: &TempDir) -> Vec<String> {
    let mut names: Vec<_> = Backups::new(data.path())
        .list()
        .unwrap()
        .into_iter()
        .map(|backup| backup.name)
        .collect();
    names.sort();
    names
}

async fn titles(server: &Server, access: &str) -> Vec<String> {
    let (status, list) = server.call("GET", "/releases", access, Value::Null).await;
    assert_eq!(status, 200, "{list}");
    let items = list["items"].as_array().unwrap().iter();
    items
        .map(|item| item["title"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn makes_one_copy_each_night_and_keeps_two_weeks() {
    let empty = Server::empty().await;
    let backups = Backups::new(empty.data.path());
    assert!(!backups.nightly(&empty.db, NIGHT).await.unwrap());

    let (server, root) = Server::new().await;
    let status = server.get(&root, "/settings/backup").await;
    assert_eq!(status, json!({"last": null, "overdue": false}));
    let backups = Backups::new(server.data.path());
    // The first one does not wait for the night.
    assert!(backups.nightly(&server.db, NIGHT - 3 * 3600).await.unwrap());
    assert!(!backups.nightly(&server.db, NIGHT).await.unwrap());
    let next = NIGHT + DAY;
    assert!(!backups.nightly(&server.db, next - 2 * 3600).await.unwrap());
    assert!(backups.nightly(&server.db, next).await.unwrap());
    assert_eq!(
        names(&server.data),
        ["cantus-2026-01-10.db", "cantus-2026-01-11.db"]
    );
    for day in 2..20 {
        backups
            .nightly(&server.db, NIGHT + day * DAY)
            .await
            .unwrap();
    }
    let kept = names(&server.data);
    assert_eq!(kept.len(), 14);
    assert_eq!(kept[0], "cantus-2026-01-16.db");

    let status = server.get(&root, "/settings/backup").await;
    assert_eq!(status["overdue"], false);
    assert!(status["last"]["size"].as_u64().unwrap() > 10_000);
    let ana = server.join(&root, "ana", "listener").await;
    server
        .fails(
            "GET",
            "/settings/backup",
            &ana.access,
            Value::Null,
            "forbidden",
        )
        .await;
}

#[tokio::test]
async fn restores_onto_the_same_and_onto_a_new_server() {
    let (server, root) = Server::new().await;
    server.album(&root).await;
    let copy = backup::create(server.data.path()).await.unwrap();
    let name = copy.file_name().unwrap().to_str().unwrap().to_owned();

    // Afterwards, everything goes wrong.
    let list = server.get(&root, "/releases").await;
    let album = json!({"release": list["items"][0]});
    assert_eq!(server.delete(&root, &album).await, 204);
    server.join(&root, "intruder", "admin").await;
    let Server { data, db, .. } = server;
    db.close().await;

    let restored = backup::restore(data.path(), &name, None).await.unwrap();
    assert_eq!((restored.accounts, restored.songs), (1, 3));
    assert_eq!(restored.missing, Vec::<std::path::PathBuf>::new());
    let previous = restored.previous.unwrap();
    let server = Server::open(data).await;
    assert_eq!(server.me(&root.access).await, 401);
    assert_eq!(server.login("intruder", PASSWORD).await.0, 403);
    let (status, body) = server.login("root", PASSWORD).await;
    assert_eq!(status, 200, "{body}");
    let root = device(&body);
    assert_eq!(titles(&server, &root.access).await, ["First Light"]);

    // The database from before the restore can come back too.
    let Server { data, db, .. } = server;
    db.close().await;
    let undone = backup::restore(data.path(), previous.to_str().unwrap(), None)
        .await
        .unwrap();
    assert_eq!(undone.accounts, 2);

    // A new machine, with a copy of the files but only one song.
    let new = TempDir::new().unwrap();
    let restored = backup::restore(new.path(), copy.to_str().unwrap(), None)
        .await
        .unwrap();
    assert_eq!(restored.missing.len(), 3);
    assert!(restored.previous.is_none());
    for path in &restored.missing[..1] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let old = data.path().join(path.strip_prefix(new.path()).unwrap());
        std::fs::copy(old, path).unwrap();
    }
    let restored = backup::restore(new.path(), copy.to_str().unwrap(), None)
        .await
        .unwrap();
    assert_eq!(restored.missing.len(), 2);
    let server = Server::open(new).await;
    let (_, body) = server.login("root", PASSWORD).await;
    assert_eq!(
        titles(&server, &device(&body).access).await,
        ["First Light"]
    );
}

#[tokio::test]
async fn refuses_what_would_do_harm() {
    let (server, root) = Server::new().await;
    let data = server.data.path();
    let good = backup::create(data).await.unwrap();
    let refused = async |name: &str, reason: &str| {
        let error = backup::restore(data, name, None).await.err().unwrap();
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        assert!(!data.join("cantus.restoring").exists());
    };
    refused("nothing.db", "no backup").await;
    refused(data.join("cantus.db").to_str().unwrap(), "current database").await;

    let mut bytes = std::fs::read(&good).unwrap();
    let middle = bytes.len() / 2;
    bytes[4096..middle].fill(7);
    std::fs::write(data.join("backups/damaged.db"), bytes).unwrap();
    refused("damaged.db", "damaged").await;
    std::fs::write(data.join("backups/other.db"), "not a database").unwrap();
    refused("other.db", "damaged").await;
    std::fs::write(data.join("backups/empty.db"), "").unwrap();
    refused("empty.db", "not a Cantus database").await;

    let lock = backup::lock(data).unwrap();
    refused(good.to_str().unwrap(), "Stop it first").await;
    drop(lock);

    sqlx::query("UPDATE _sqlx_migrations SET version = 999 WHERE version = 5")
        .execute(&server.db)
        .await
        .unwrap();
    let newer = backup::create(data).await.unwrap();
    refused(newer.to_str().unwrap(), "newer version").await;
    // None of this touched the server's own database.
    assert_eq!(server.me(&root.access).await, 200);
}

#[tokio::test]
async fn copies_the_database_before_an_update() {
    let data = TempDir::new().unwrap();
    db::open(data.path()).await.unwrap().close().await;
    db::open(data.path()).await.unwrap().close().await;
    assert!(names(&data).is_empty());

    // As an older version left it: the last migration has not run.
    let old = db::open(data.path()).await.unwrap();
    sqlx::raw_sql(
        "
DELETE FROM _sqlx_migrations WHERE version = 5",
    )
    .execute(&old)
    .await
    .unwrap();
    old.close().await;
    // Running it a second time fails here, but only after the copy was made.
    assert!(db::open(data.path()).await.is_err());
    let names = names(&data);
    assert_eq!(names.len(), 1);
    assert!(names[0].starts_with("before-update-"), "{names:?}");
}

#[test]
fn the_commands_explain_themselves() {
    let data = TempDir::new().unwrap();
    let run = |arguments: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_cantus-server"))
            .args(arguments)
            .env("CANTUS_DATA_DIR", data.path())
            .output()
            .unwrap();
        let text = [output.stdout, output.stderr].concat();
        (output.status.success(), String::from_utf8(text).unwrap())
    };
    let (ok, text) = run(&["restore"]);
    assert!(ok && text.contains("no backups"), "{text}");
    // A wrong data directory must not create a new database.
    let (ok, text) = run(&["backup"]);
    assert!(!ok && text.contains("cannot open"), "{text}");
    assert!(!data.path().join("cantus.db").exists());
}

#[tokio::test]
async fn needs_no_folder_for_temporary_files() {
    // The container is read-only apart from the data directory.
    let data = TempDir::new().unwrap();
    let db = db::open(data.path()).await.unwrap();
    let store: i64 = sqlx::query_scalar("PRAGMA temp_store")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(store, 2, "2 means memory");
}

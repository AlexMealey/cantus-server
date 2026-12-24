use std::{path::Path, time::Duration};

use anyhow::Context;
use sqlx::{
    SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use uuid::Uuid;

use crate::backup::Backups;

pub static MIGRATOR: Migrator = sqlx::migrate!();

/// For every connection to a Cantus database.
pub fn options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        // The container has no writable folder for SQLite's temporary files.
        .pragma("temp_store", "MEMORY")
}

/// Opens the database in `data_dir`, creating both if needed, and migrates it.
pub async fn open(data_dir: &Path) -> anyhow::Result<SqlitePool> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("cannot create data directory {}", data_dir.display()))?;
    let path = data_dir.join("cantus.db");
    let options = options(&path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        // Safe from corruption in WAL mode, and avoids an fsync per commit on the HDD.
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(options)
        .await
        .with_context(|| format!("cannot open database {}", path.display()))?;
    // Tells an updated server from a new one.
    let applied = applied(&pool).await?;
    if applied > 0 && applied < MIGRATOR.iter().count() {
        Backups::new(data_dir)
            .before_update(&mut *pool.acquire().await?)
            .await
            .context("cannot back up the database before updating it")?;
    }
    MIGRATOR
        .run(&pool)
        .await
        .context("cannot migrate database")?;
    Ok(pool)
}

async fn applied(pool: &SqlitePool) -> anyhow::Result<usize> {
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = '_sqlx_migrations')",
    )
    .fetch_one(pool)
    .await?;
    if !known {
        return Ok(0);
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await?;
    Ok(count as usize)
}

/// Returns the server ID, generating it on first run.
pub async fn server_id(pool: &SqlitePool) -> anyhow::Result<Uuid> {
    sqlx::query("INSERT INTO server_identity (singleton, id) VALUES (1, ?) ON CONFLICT DO NOTHING")
        .bind(Uuid::new_v4().to_string())
        .execute(pool)
        .await?;
    let id: String = sqlx::query_scalar("SELECT id FROM server_identity")
        .fetch_one(pool)
        .await?;
    id.parse().context("stored server ID is not a UUID")
}

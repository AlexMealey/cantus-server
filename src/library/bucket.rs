//! Moves originals to a bucket once nothing here needs them any more. Covers
//! and smaller copies stay on the disk.
//!
//! Only `work` changes the bucket, one file at a time.

use std::{io, path::Path, time::Duration};

use anyhow::Context;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::{fs, sync::Notify};

use super::{Library, hex, mime};
use crate::s3::{Settings, Storage};

/// Looks again after this long, for songs that nobody announced.
const PAUSE: Duration = Duration::from_secs(60 * 60);
const RETRY: Duration = Duration::from_secs(5 * 60);
/// Then the bucket has a problem, and not just one file.
const MAX_FAILURES: usize = 3;

pub struct Bucket {
    pub storage: Storage,
    wake: Notify,
}

#[derive(sqlx::FromRow)]
struct Original {
    id: String,
    sha256: String,
    format: String,
    size: i64,
}

impl Original {
    fn key(&self) -> String {
        key(&self.sha256, &self.format)
    }
}

/// The same as the path in the data directory, so that files can be copied back.
pub fn key(sha256: &str, format: &str) -> String {
    format!("music/{}/{sha256}.{format}", &sha256[..2])
}

/// Without a bucket, songs that were moved to one can only be played if someone
/// copied their files back.
pub async fn check_absent(library: &Library, db: &SqlitePool) -> anyhow::Result<()> {
    let moved = moved(db).await?;
    let gone = moved
        .iter()
        .filter(|file| !library.audio_path(&file.sha256, &file.format).is_file())
        .count();
    // A few may be lost for good, which must not keep the server from starting.
    anyhow::ensure!(
        gone == 0 || gone < moved.len(),
        "{gone} songs are in a bucket. Set the CANTUS_S3_ variables, or copy its music folder back"
    );
    if gone > 0 {
        tracing::error!("{gone} songs that were in a bucket are missing");
    }
    if !moved.is_empty() {
        sqlx::query("UPDATE audio_files SET in_bucket = 0")
            .execute(db)
            .await?;
    }
    Ok(())
}

async fn moved(db: &SqlitePool) -> sqlx::Result<Vec<Original>> {
    sqlx::query_as("SELECT id, sha256, format, size FROM audio_files WHERE in_bucket = 1")
        .fetch_all(db)
        .await
}

impl Bucket {
    pub fn new(settings: &Settings) -> anyhow::Result<Self> {
        Ok(Self {
            storage: Storage::new(settings)?,
            wake: Notify::new(),
        })
    }

    /// Call when there may be something to move or delete.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Never returns. `shrinking` says whether smaller copies are being made:
    /// songs that wait for one stay here until then.
    pub async fn work(&self, library: &Library, db: &SqlitePool, shrinking: bool) {
        let mut tidied = false;
        loop {
            let result = async {
                if !tidied {
                    self.tidy(library, db).await?;
                    tidied = true;
                }
                // A problem with deleting must not fill this disk.
                let deleted = self.delete_leftovers(db).await;
                self.move_all(library, db, shrinking).await?;
                deleted.context("cannot delete files")
            };
            let pause = match result.await {
                Ok(()) => PAUSE,
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "the bucket has to wait");
                    RETRY
                }
            };
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep(pause) => {}
            }
        }
    }

    /// After a start: files that are here although they were moved.
    async fn tidy(&self, library: &Library, db: &SqlitePool) -> anyhow::Result<()> {
        for file in moved(db).await? {
            let path = library.audio_path(&file.sha256, &file.format);
            if !fs::try_exists(&path).await? {
                continue;
            }
            if self.storage.size(&file.key()).await? == Some(file.size as u64) {
                remove(&path).await?;
            } else {
                // The bucket lost it, so it moves again.
                sqlx::query("UPDATE audio_files SET in_bucket = 0 WHERE id = ?")
                    .bind(&file.id)
                    .execute(db)
                    .await?;
            }
        }
        Ok(())
    }

    async fn delete_leftovers(&self, db: &SqlitePool) -> anyhow::Result<()> {
        let leftovers: Vec<(String, String)> = sqlx::query_as(
            "SELECT sha256, format FROM bucket_leftovers
             WHERE sha256 NOT IN (SELECT sha256 FROM audio_files)",
        )
        .fetch_all(db)
        .await?;
        for (sha256, format) in leftovers {
            self.storage.delete(&key(&sha256, &format)).await?;
            sqlx::query("DELETE FROM bucket_leftovers WHERE sha256 = ?")
                .bind(sha256)
                .execute(db)
                .await?;
        }
        Ok(())
    }

    async fn move_all(
        &self,
        library: &Library,
        db: &SqlitePool,
        shrinking: bool,
    ) -> anyhow::Result<()> {
        // Songs in the trash and unpublished ones stay: they may go soon.
        let files: Vec<Original> = sqlx::query_as(
            "SELECT id, sha256, format, size FROM audio_files
             WHERE in_bucket = 0 AND id IN (SELECT audio_file_id FROM recordings)
             ORDER BY rowid",
        )
        .fetch_all(db)
        .await?;
        let mut failures = 0;
        let mut result = Ok(());
        for file in files {
            if let Err(error) = self.move_one(library, db, &file, shrinking).await {
                failures += 1;
                result = Err(error.context(format!("cannot move {}", file.key())));
                if failures == MAX_FAILURES {
                    break;
                }
            }
        }
        result
    }

    async fn move_one(
        &self,
        library: &Library,
        db: &SqlitePool,
        file: &Original,
        shrinking: bool,
    ) -> anyhow::Result<()> {
        let path = library.audio_path(&file.sha256, &file.format);
        let key = file.key();
        if !fs::try_exists(&path).await? {
            // The database can be older than the bucket, for example after
            // going back to a backup.
            if self.storage.size(&key).await? == Some(file.size as u64) {
                sqlx::query("UPDATE audio_files SET in_bucket = 1 WHERE id = ?")
                    .bind(&file.id)
                    .execute(db)
                    .await?;
            } else {
                tracing::warn!(key, "a music file is missing, here and in the bucket");
            }
            return Ok(());
        }
        // The copy is made from the file here. It wakes this up afterwards.
        let waiting = "SELECT EXISTS (SELECT 1 FROM small_files
            WHERE audio_file_id = ? AND state = 'waiting')";
        let waits: bool = sqlx::query_scalar(waiting)
            .bind(&file.id)
            .fetch_one(db)
            .await?;
        if shrinking && waits {
            return Ok(());
        }
        let read = path.clone();
        let sha256 = match tokio::task::spawn_blocking(move || hash(&read)).await? {
            Ok(sha256) => sha256,
            // Not the bucket's fault, so the others can still move.
            Err(error) => {
                tracing::error!(key, %error, "cannot read a music file, so it stays here");
                return Ok(());
            }
        };
        if sha256 != file.sha256 {
            tracing::error!(key, "a music file is damaged, so it stays here");
            return Ok(());
        }

        // Known before it is there, so that nothing is forgotten in the bucket.
        sqlx::query("INSERT INTO bucket_leftovers VALUES (?, ?) ON CONFLICT DO NOTHING")
            .bind(&file.sha256)
            .bind(&file.format)
            .execute(db)
            .await?;
        self.storage
            .put(&key, &path, &sha256, mime(&file.format))
            .await?;

        // So that nobody stores the same file again in between.
        let _files = library.files.lock().await;
        let mut db = db.begin_with("BEGIN IMMEDIATE").await?;
        let waits: bool = sqlx::query_scalar(waiting)
            .bind(&file.id)
            .fetch_one(&mut *db)
            .await?;
        if shrinking && waits {
            return Ok(());
        }
        let updated = sqlx::query("UPDATE audio_files SET in_bucket = 1 WHERE id = ?")
            .bind(&file.id)
            .execute(&mut *db)
            .await?;
        if updated.rows_affected() == 0 {
            // Deleted in the meantime.
            self.wake();
            return Ok(());
        }
        sqlx::query("DELETE FROM bucket_leftovers WHERE sha256 = ?")
            .bind(&file.sha256)
            .execute(&mut *db)
            .await?;
        db.commit().await?;
        remove(&path).await
    }
}

fn hash(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        match io::Read::read(&mut file, &mut buffer)? {
            0 => return Ok(hex(&hasher.finalize())),
            length => hasher.update(&buffer[..length]),
        }
    }
}

async fn remove(path: &Path) -> anyhow::Result<()> {
    fs::remove_file(path)
        .await
        .with_context(|| format!("cannot remove {}", path.display()))
}

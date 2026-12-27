//! Moves music to a bucket once nothing here needs it any more: smaller copies,
//! and the originals that someone wants to keep. The other originals are deleted
//! when the bucket has their smaller copy. Covers stay on the disk. Also copies
//! the nightly backups of the database there.
//!
//! Only `work` changes the music in the bucket, one file at a time, and only
//! `copy_backups` the backups.

use std::{collections::BTreeSet, io, path::Path, time::Duration};

use anyhow::Context;
use sha2::{Digest, Sha256};
use sqlx::{SqliteExecutor, SqlitePool};
use tokio::{fs, sync::Notify};

use super::{Library, folder, hex, mime, remove, small};
use crate::{
    backup::{Backups, KEEP_NIGHTLY, NIGHTLY},
    s3::{Settings, Storage},
};

/// Looks again after this long, for songs that nobody announced.
const PAUSE: Duration = Duration::from_secs(60 * 60);
const RETRY: Duration = Duration::from_secs(5 * 60);
/// Then the bucket has a problem, and not just one file.
const MAX_FAILURES: usize = 3;
const BACKUPS: &str = "backups/";

pub struct Bucket {
    pub storage: Storage,
    wake: Notify,
    backup_made: Notify,
}

/// An original, or a smaller copy.
#[derive(sqlx::FromRow)]
struct Song {
    /// Of the audio file, also for smaller copies
    id: String,
    /// Of the original, also for smaller copies
    sha256: String,
    format: String,
    size: i64,
}

impl Song {
    fn key(&self) -> String {
        key(&self.sha256, &self.format)
    }

    fn is_small(&self) -> bool {
        self.format == "opus"
    }

    /// Notes whether it is in the bucket. Returns false if the song is gone.
    async fn set_moved(&self, db: impl SqliteExecutor<'_>, moved: bool) -> sqlx::Result<bool> {
        let sql = if self.is_small() {
            "UPDATE small_files SET in_bucket = ? WHERE audio_file_id = ? AND state = 'ready'"
        } else {
            "UPDATE audio_files SET in_bucket = ?, original = 'keep' WHERE id = ?"
        };
        let updated = sqlx::query(sql).bind(moved).bind(&self.id).execute(db);
        Ok(updated.await?.rows_affected() > 0)
    }
}

/// The same as the path in the data directory, so that files can be copied back.
pub fn key(sha256: &str, format: &str) -> String {
    format!("{}/{}/{sha256}.{format}", folder(format), &sha256[..2])
}

/// Without a bucket, songs that were moved to one can only be played if someone
/// copied their files back.
pub async fn check_absent(library: &Library, db: &SqlitePool) -> anyhow::Result<()> {
    // Other smaller copies can be made again.
    let moved: Vec<Song> = sqlx::query_as(
        "SELECT id, sha256, format, size FROM audio_files WHERE in_bucket = 1
         UNION ALL SELECT id, sha256, 'opus', small_files.size
         FROM small_files JOIN audio_files ON id = audio_file_id
         WHERE small_files.in_bucket = 1 AND original = 'gone'",
    )
    .fetch_all(db)
    .await?;
    let gone = moved
        .iter()
        .filter(|file| !library.audio_path(&file.sha256, &file.format).is_file())
        .count();
    // A few may be lost for good, which must not keep the server from starting.
    anyhow::ensure!(
        gone == 0 || gone < moved.len(),
        "{gone} songs are in a bucket. Set the CANTUS_S3_ variables, or copy its music and small folders back"
    );
    if gone > 0 {
        tracing::error!("{gone} songs that were in a bucket are missing");
    }
    for sql in [
        "UPDATE audio_files SET in_bucket = 0 WHERE in_bucket = 1",
        "UPDATE small_files SET in_bucket = 0 WHERE in_bucket = 1",
    ] {
        sqlx::query(sql).execute(db).await?;
    }
    Ok(())
}

impl Bucket {
    pub fn new(settings: &Settings) -> anyhow::Result<Self> {
        Ok(Self {
            storage: Storage::new(settings)?,
            wake: Notify::new(),
            backup_made: Notify::new(),
        })
    }

    /// Call when there may be something to move or delete.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    pub fn wake_backups(&self) {
        self.backup_made.notify_one();
    }

    /// Never returns. Runs next to `work`, because moving a library can take days.
    pub async fn copy_backups(&self, backups: &Backups) {
        // What was here the last time, to ask the bucket only after a change.
        let mut copied = BTreeSet::new();
        loop {
            let pause = match self.copy_new_backups(backups, &mut copied).await {
                Ok(()) => PAUSE,
                Err(error) => {
                    let error = format!("{error:#}");
                    tracing::warn!(error, "cannot copy the database backups to the bucket");
                    RETRY
                }
            };
            tokio::select! {
                () = self.backup_made.notified() => {}
                () = tokio::time::sleep(pause) => {}
            }
        }
    }

    async fn copy_new_backups(
        &self,
        backups: &Backups,
        copied: &mut BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let here: BTreeSet<String> = backups
            .list()?
            .into_iter()
            .map(|backup| backup.name)
            .filter(|name| name.starts_with(NIGHTLY))
            .collect();
        if here == *copied {
            return Ok(());
        }
        let keys = self.storage.list(&format!("{BACKUPS}{NIGHTLY}")).await?;
        let there: BTreeSet<String> = keys
            .iter()
            .filter_map(|key| key.strip_prefix(BACKUPS))
            .filter(|name| name.ends_with(".db"))
            .map(str::to_owned)
            .collect();
        // The names contain the date. A new machine has none of the bucket's
        // backups, so being gone here is no reason to delete one there.
        let all: Vec<_> = here.union(&there).collect();
        let keep = &all[all.len().saturating_sub(KEEP_NIGHTLY)..];
        for name in here.difference(&there).filter(|name| keep.contains(name)) {
            let path = backups.path(name);
            let read = path.clone();
            let sha256 = tokio::task::spawn_blocking(move || hash(&read)).await??;
            let key = format!("{BACKUPS}{name}");
            self.storage
                .put(&key, &path, &sha256, "application/octet-stream")
                .await?;
            tracing::info!(name, "database backup copied to the bucket");
        }
        for name in there.iter().filter(|name| !keep.contains(name)) {
            self.storage.delete(&format!("{BACKUPS}{name}")).await?;
        }
        *copied = here;
        Ok(())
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
        let moved: Vec<Song> = sqlx::query_as(
            "SELECT id, sha256, format, size FROM audio_files WHERE in_bucket = 1
             UNION ALL SELECT id, sha256, 'opus', small_files.size
             FROM small_files JOIN audio_files ON id = audio_file_id
             WHERE small_files.in_bucket = 1",
        )
        .fetch_all(db)
        .await?;
        for file in moved {
            let path = library.audio_path(&file.sha256, &file.format);
            if !fs::try_exists(&path).await? {
                continue;
            }
            if self.storage.size(&file.key()).await? == Some(file.size as u64) {
                remove(&path).await?;
            } else {
                // The bucket lost it, so it moves again.
                file.set_moved(db, false).await?;
            }
        }
        for file in small::replaced(library, db).await? {
            let size = if file.in_bucket {
                self.storage.size(&key(&file.sha256, "opus")).await?
            } else {
                let copy = fs::metadata(library.small_path(&file.sha256)).await;
                copy.ok().map(|copy| copy.len())
            };
            if size == Some(file.size as u64) {
                remove(&file.path).await?;
            } else {
                file.convert_again(db).await?;
            }
        }
        Ok(())
    }

    async fn delete_leftovers(&self, db: &SqlitePool) -> anyhow::Result<()> {
        let leftovers: Vec<(String, String)> = sqlx::query_as(
            "SELECT sha256, format FROM bucket_leftovers AS leftover WHERE NOT EXISTS
                (SELECT 1 FROM audio_files WHERE sha256 = leftover.sha256
                 AND iif(leftover.format = 'opus',
                    id IN (SELECT audio_file_id FROM small_files), original <> 'gone'))",
        )
        .fetch_all(db)
        .await?;
        for (sha256, format) in leftovers {
            self.storage.delete(&key(&sha256, &format)).await?;
            sqlx::query("DELETE FROM bucket_leftovers WHERE sha256 = ? AND format = ?")
                .bind(sha256)
                .bind(format)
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
        // From before a restart
        self.drop_originals(library, db).await?;
        // Songs in the trash and unpublished ones stay: they may go soon.
        // Smaller copies are first, because they free the most space.
        let files: Vec<Song> = sqlx::query_as(
            "SELECT id, sha256, 'opus' AS format, small_files.size AS size
             FROM small_files JOIN audio_files ON id = audio_file_id
             WHERE state = 'ready' AND small_files.in_bucket = 0
                AND id IN (SELECT audio_file_id FROM recordings)
             UNION ALL
             SELECT id, sha256, format, size FROM audio_files
             WHERE in_bucket = 0 AND id IN (SELECT audio_file_id FROM recordings)
                AND (original = 'keep' OR original = 'drop' AND id NOT IN
                    (SELECT audio_file_id FROM small_files WHERE state = 'ready'))",
        )
        .fetch_all(db)
        .await?;
        let mut failures = 0;
        let mut result = Ok(());
        for file in files {
            let moved = async {
                self.move_one(library, db, &file, shrinking).await?;
                if file.is_small() {
                    self.drop_originals(library, db).await?;
                }
                anyhow::Ok(())
            };
            if let Err(error) = moved.await {
                failures += 1;
                result = Err(error.context(format!("cannot move {}", file.key())));
                if failures == MAX_FAILURES {
                    break;
                }
            }
        }
        result
    }

    /// Deletes originals that nobody wants to keep, if the bucket has their
    /// smaller copy. There is no way back, so this asks the bucket once more.
    async fn drop_originals(&self, library: &Library, db: &SqlitePool) -> anyhow::Result<()> {
        let files: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT id, sha256, format, small_files.size
             FROM small_files JOIN audio_files ON id = audio_file_id
             WHERE original = 'drop' AND audio_files.in_bucket = 0
                AND state = 'ready' AND small_files.in_bucket = 1",
        )
        .fetch_all(db)
        .await?;
        for (id, sha256, format, size) in files {
            if library.is_playing(&library.audio_path(&sha256, &format)) {
                continue;
            }
            let there = self.storage.size(&key(&sha256, "opus")).await?;
            if there != Some(size as u64) {
                tracing::error!(sha256, "the bucket lost a song, so its original stays here");
                sqlx::query(
                    "UPDATE small_files SET state = 'failed', size = NULL, in_bucket = 0,
                        error = 'The bucket lost it.'
                     WHERE audio_file_id = ?",
                )
                .bind(&id)
                .execute(db)
                .await?;
                sqlx::query("UPDATE audio_files SET original = 'keep' WHERE id = ?")
                    .bind(&id)
                    .execute(db)
                    .await?;
                continue;
            }
            let _files = library.files.lock().await;
            let updated = sqlx::query(
                "UPDATE audio_files SET original = 'gone' WHERE id = ? AND original = 'drop'",
            )
            .bind(&id)
            .execute(db)
            .await?;
            if updated.rows_affected() > 0 {
                remove(&library.audio_path(&sha256, &format)).await?;
            }
        }
        Ok(())
    }

    async fn move_one(
        &self,
        library: &Library,
        db: &SqlitePool,
        file: &Song,
        shrinking: bool,
    ) -> anyhow::Result<()> {
        let path = library.audio_path(&file.sha256, &file.format);
        let key = file.key();
        if !fs::try_exists(&path).await? {
            // The database can be older than the bucket, for example after
            // going back to a backup.
            if self.storage.size(&key).await? == Some(file.size as u64) {
                file.set_moved(db, true).await?;
            } else {
                tracing::warn!(key, "a music file is missing, here and in the bucket");
            }
            return Ok(());
        }
        // Someone listens to it. It moves at a later round.
        if library.is_playing(&path) {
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
        if !file.is_small() && sha256 != file.sha256 {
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
        if shrinking && waits || library.is_playing(&path) {
            return Ok(());
        }
        if !file.set_moved(&mut *db, true).await? {
            // Deleted in the meantime.
            self.wake();
            return Ok(());
        }
        sqlx::query("DELETE FROM bucket_leftovers WHERE sha256 = ? AND format = ?")
            .bind(&file.sha256)
            .bind(&file.format)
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

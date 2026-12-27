//! Files on disk, and keeping them in step with the database.

pub mod audio;
pub mod bucket;
pub mod fingerprint;
pub mod history;
pub mod names;
pub mod related;
pub mod search;
pub mod small;
pub mod tags;
pub mod token;

use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::Context;
use sqlx::SqlitePool;
use tokio::sync::Semaphore;

use crate::auth::{DAY, now};

/// Unpublished uploads are kept this long after their last activity.
const UPLOAD_LIFETIME: i64 = 7 * DAY;
/// A song stays where it is for its own length and this much longer after a
/// player asked for it, so that people can pause.
const PATIENCE: Duration = Duration::from_secs(60 * 60);

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Where a file is within the data directory.
pub fn stored_path(dir: &Path, folder: &str, hash: &str, extension: &str) -> PathBuf {
    let name = format!("{hash}.{extension}");
    dir.join(folder).join(&hash[..2]).join(name)
}

/// Smaller copies are apart, because they can usually be made again.
fn folder(format: &str) -> &'static str {
    if format == "opus" { "small" } else { "music" }
}

pub fn mime(format: &str) -> &'static str {
    match format {
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "opus" => "audio/ogg",
        _ => "audio/mp4",
    }
}

pub struct Library {
    dir: PathBuf,
    /// Space that uploads must leave free.
    min_free: u64,
    pub secret: String,
    /// Held while files are added or removed, so that nothing deletes a file
    /// that is just being reused.
    pub files: tokio::sync::Mutex<()>,
    /// Checking a file reads all of it. One at a time suits a hard disk.
    pub processing: Semaphore,
    writing: Mutex<HashSet<String>>,
    /// Files that someone listens to, and until when they have to stay.
    playing: Mutex<HashMap<PathBuf, Instant>>,
    /// Where music goes, if there is one.
    pub bucket: Option<bucket::Bucket>,
}

impl Library {
    pub async fn open(dir: &Path, min_free: u64, db: &SqlitePool) -> anyhow::Result<Self> {
        for name in ["uploads", "music", "images", "small"] {
            let path = dir.join(name);
            std::fs::create_dir_all(&path)
                .with_context(|| format!("cannot create {}", path.display()))?;
        }
        sqlx::query("INSERT INTO media_secret VALUES (1, ?) ON CONFLICT DO NOTHING")
            .bind(crate::auth::token::generate())
            .execute(db)
            .await?;
        Ok(Self {
            dir: dir.to_owned(),
            min_free,
            secret: sqlx::query_scalar("SELECT secret FROM media_secret")
                .fetch_one(db)
                .await?,
            files: Default::default(),
            processing: Semaphore::new(1),
            writing: Default::default(),
            playing: Default::default(),
            bucket: None,
        })
    }

    /// Call when songs may be ready to move to the bucket.
    pub fn wake_bucket(&self) {
        if let Some(bucket) = &self.bucket {
            bucket.wake();
        }
    }

    /// Call when there is a new nightly backup.
    pub fn wake_backups(&self) {
        if let Some(bucket) = &self.bucket {
            bucket.wake_backups();
        }
    }

    pub fn upload_path(&self, id: &str) -> PathBuf {
        self.dir.join("uploads").join(id)
    }

    pub fn audio_path(&self, sha256: &str, format: &str) -> PathBuf {
        self.stored(folder(format), sha256, format)
    }

    /// The smaller copy of an audio file, named after the original.
    pub fn small_path(&self, sha256: &str) -> PathBuf {
        self.audio_path(sha256, "opus")
    }

    pub fn image_path(&self, id: &str, format: &str) -> PathBuf {
        self.stored("images", id, format)
    }

    /// Hashes come from the server itself, never from a request.
    fn stored(&self, folder: &str, hash: &str, extension: &str) -> PathBuf {
        stored_path(&self.dir, folder, hash, extension)
    }

    /// Whether `bytes` more can be stored, on top of `promised` ones still arriving.
    pub fn has_space(&self, bytes: u64, promised: u64) -> io::Result<bool> {
        let disk = rustix::fs::statvfs(&self.dir)?;
        let free = disk.f_bavail.saturating_mul(disk.f_frsize);
        Ok(free >= bytes.saturating_add(promised).saturating_add(self.min_free))
    }

    /// Call when a player asks for a file. Players ask for one part after the
    /// other, and give up if a different file answers in the middle of a song.
    pub fn start_playing(&self, path: &Path, duration: Duration) {
        let now = Instant::now();
        let mut playing = self.playing.lock().unwrap();
        playing.retain(|_, until| *until > now);
        playing.insert(path.to_owned(), now + duration + PATIENCE);
    }

    /// Whether a file must neither move nor be replaced yet.
    pub fn is_playing(&self, path: &Path) -> bool {
        let playing = self.playing.lock().unwrap();
        playing
            .get(path)
            .is_some_and(|until| *until > Instant::now())
    }

    /// Forgets who listens to what.
    pub fn stop_playing(&self) {
        self.playing.lock().unwrap().clear();
    }

    /// Reserves an upload for one writer at a time.
    pub fn start_writing(self: &std::sync::Arc<Self>, id: &str) -> Option<WriteGuard> {
        let added = self.writing.lock().unwrap().insert(id.to_owned());
        added.then(|| WriteGuard(self.clone(), id.to_owned()))
    }

    /// Removes expired uploads and everything that nothing refers to any more.
    /// The database goes first: a leftover file is harmless, a missing one is not.
    pub async fn clean_up(&self, db: &SqlitePool) -> anyhow::Result<()> {
        let _files = self.files.lock().await;
        let mut stale = Vec::new();

        let uploads: Vec<String> =
            sqlx::query_scalar("DELETE FROM uploads WHERE updated_at < ? RETURNING id")
                .bind(now() - UPLOAD_LIFETIME)
                .fetch_all(db)
                .await?;
        stale.extend(uploads.iter().map(|id| self.upload_path(id)));

        // This empties the trash: nothing refers to what only these changes kept.
        sqlx::query("DELETE FROM changes WHERE created_at < ?")
            .bind(now() - history::LIFETIME)
            .execute(db)
            .await?;

        let mut transaction = db.begin_with("BEGIN IMMEDIATE").await?;
        let audio: Vec<(String, String)> = sqlx::query_as(
            "DELETE FROM audio_files
             WHERE NOT EXISTS (SELECT 1 FROM recordings WHERE audio_file_id = audio_files.id)
               AND NOT EXISTS (SELECT 1 FROM uploads WHERE audio_file_id = audio_files.id)
               AND id NOT IN (SELECT id FROM change_refs WHERE kind = 'audio')
             RETURNING sha256, format",
        )
        .fetch_all(&mut *transaction)
        .await?;
        if self.bucket.is_some() {
            for (hash, format) in &audio {
                sqlx::query(
                    "INSERT INTO bucket_leftovers VALUES (?1, ?2), (?1, 'opus')
                     ON CONFLICT DO NOTHING",
                )
                .bind(hash)
                .bind(format)
                .execute(&mut *transaction)
                .await?;
            }
        }
        transaction.commit().await?;
        if !audio.is_empty() {
            self.wake_bucket();
        }
        stale.extend(
            audio
                .iter()
                .flat_map(|(hash, format)| [self.audio_path(hash, format), self.small_path(hash)]),
        );

        // New covers get a day to be attached to an album.
        let images: Vec<(String, String)> = sqlx::query_as(
            "DELETE FROM images
             WHERE created_at < ?
               AND NOT EXISTS (SELECT 1 FROM releases WHERE cover_id = images.id)
               AND id NOT IN (SELECT id FROM change_refs WHERE kind = 'image')
             RETURNING id, format",
        )
        .bind(now() - DAY)
        .fetch_all(db)
        .await?;
        stale.extend(
            images
                .iter()
                .map(|(id, format)| self.image_path(id, format)),
        );

        sqlx::query(
            "DELETE FROM artists
             WHERE id NOT IN (SELECT artist_id FROM recording_credits)
               AND id NOT IN (SELECT artist_id FROM release_credits)
               AND id NOT IN (SELECT id FROM change_refs WHERE kind = 'artist')",
        )
        .execute(db)
        .await?;

        search::prune(&mut *db.acquire().await?).await?;

        for path in stale {
            match tokio::fs::remove_file(&path).await {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    tracing::warn!(%error, path = %path.display(), "cannot remove file");
                }
                _ => {}
            }
        }
        Ok(())
    }
}

async fn remove(path: &Path) -> anyhow::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

pub struct WriteGuard(std::sync::Arc<Library>, String);

impl Drop for WriteGuard {
    fn drop(&mut self) {
        self.0.writing.lock().unwrap().remove(&self.1);
    }
}

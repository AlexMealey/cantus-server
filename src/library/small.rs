//! Makes smaller copies of large files, one at a time and without hurry.

use std::{
    io,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use anyhow::{Context, bail};
use lofty::{config::ParseOptions, file::AudioFile, ogg::OpusFile};
use sqlx::{AssertSqlSafe, SqliteConnection, SqlitePool, types::Json};
use tokio::{fs, process::Command, sync::Notify};

use super::{Library, bucket, remove};
use crate::s3::Fetched;

/// Bytes in a millisecond of a copy, at 160 kbps
pub const BYTES_PER_MS: i64 = 20;
const BITRATE: &str = "160k";
/// Times faster than listening. Keeps the disk free for people, unless they
/// listen from a bucket.
const SPEED: &str = "8";
/// Looks again after this long, for example because there was no space.
const PAUSE: Duration = Duration::from_secs(60 * 60);

/// Whether a copy of an audio file would be useful: the file is large, and at
/// least a fifth of it can be saved.
pub const WORTHWHILE: &str = "(audio_files.format = 'flac' OR audio_files.bitrate > 256
    OR audio_files.size >= 15000000) AND audio_files.size >= audio_files.duration_ms * 25";

/// Whether a new song can be converted when someone asks for it: this saves
/// something. A song at a lower bitrate would only become larger and worse.
pub const CONVERTIBLE: &str = "(audio_files.format = 'flac' OR audio_files.bitrate > 160)
    AND audio_files.size > audio_files.duration_ms * 20";

pub struct Smaller {
    ffmpeg: String,
    pub available: bool,
    wake: Notify,
}

struct Job {
    id: String,
    sha256: String,
    format: String,
    size: i64,
    duration_ms: i64,
    channels: i64,
    in_bucket: bool,
}

enum Outcome {
    Ready {
        size: i64,
        clean: bool,
    },
    /// It was made before, but the database comes from an older backup.
    Found {
        size: i64,
        in_bucket: bool,
    },
    /// Trying again would not help.
    Failed(String),
}

impl Smaller {
    pub async fn new(ffmpeg: &str) -> Self {
        let mut this = Self {
            ffmpeg: ffmpeg.to_owned(),
            available: false,
            wake: Notify::new(),
        };
        let encoders = this.command().args(["-v", "error", "-encoders"]).output();
        this.available = match encoders.await {
            Ok(Output { status, stdout, .. }) => {
                status.success() && String::from_utf8_lossy(&stdout).contains("libopus")
            }
            Err(_) => false,
        };
        if !this.available {
            tracing::warn!("no ffmpeg with libopus; smaller files are not available");
        }
        this
    }

    /// Everything else on the machine goes first.
    fn command(&self) -> Command {
        let mut command = Command::new("nice");
        command
            .args(["-n", "19", "ionice", "-c", "3", &self.ffmpeg])
            .args(["-nostdin", "-hide_banner"])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    /// Call after songs were added to the list.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Never returns, unless copies cannot be made.
    pub async fn work(&self, library: &Library, db: &SqlitePool) {
        if let Err(error) = tidy(library, db).await {
            tracing::error!(
                error = format!("{error:#}"),
                "cannot check the smaller files"
            );
        }
        if let Err(error) = drop_originals(library, db).await {
            tracing::error!(
                error = format!("{error:#}"),
                "cannot delete replaced originals"
            );
        }
        if !self.available {
            return;
        }
        loop {
            match self.next(library, db).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "smaller files have to wait")
                }
            }
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep(PAUSE) => {}
            }
            // Those that someone listened to the last time
            if let Err(error) = drop_originals(library, db).await {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "cannot delete replaced originals"
                );
            }
        }
    }

    /// Handles the next song. Returns whether there was one. An error means
    /// that it can be tried again later.
    async fn next(&self, library: &Library, db: &SqlitePool) -> anyhow::Result<bool> {
        // Songs in the trash wait until someone brings them back.
        let job: Option<(String, String, String, i64, i64, i64, bool)> = sqlx::query_as(
            "SELECT audio_files.id, sha256, format, audio_files.size, duration_ms, channels,
                audio_files.in_bucket
             FROM small_files JOIN audio_files ON audio_files.id = audio_file_id
             WHERE state = 'waiting' AND audio_file_id IN (SELECT audio_file_id FROM recordings)
             ORDER BY requested_at, small_files.rowid LIMIT 1",
        )
        .fetch_optional(db)
        .await?;
        let Some((id, sha256, format, size, duration_ms, channels, in_bucket)) = job else {
            return Ok(false);
        };
        let job = Job {
            id,
            sha256,
            format,
            size,
            duration_ms,
            channels,
            in_bucket,
        };
        check_space(library, db, &job).await?;
        let partial = library
            .dir
            .join("small")
            .join(format!("{}.partial", job.id));
        // Only used if the original is in the bucket
        let fetched = partial.with_extension("original.partial");
        let outcome = self.convert(library, &job, &partial, &fetched).await;
        let _ = fs::remove_file(&fetched).await;
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = fs::remove_file(&partial).await;
                return Err(error);
            }
        };
        if let Outcome::Failed(reason) = &outcome {
            // A full disk is not the song's fault.
            let space = check_space(library, db, &job).await;
            let _ = fs::remove_file(&partial).await;
            space?;
            tracing::warn!(audio = job.id, reason, "cannot make a smaller file");
        }
        finish(library, db, &job, &partial, outcome).await?;
        drop_originals(library, db).await?;
        library.wake_bucket();
        Ok(true)
    }

    async fn convert(
        &self,
        library: &Library,
        job: &Job,
        partial: &Path,
        fetched: &Path,
    ) -> anyhow::Result<Outcome> {
        let mut original = library.audio_path(&job.sha256, &job.format);
        if job.in_bucket || !fs::try_exists(&original).await? {
            let made = library.small_path(&job.sha256);
            if let Ok(Ok((size, duration_ms))) =
                tokio::task::spawn_blocking(move || check(&made)).await
                && same_length(duration_ms, job.duration_ms)
            {
                return Ok(Outcome::Found {
                    size,
                    in_bucket: false,
                });
            }
            let found = match &library.bucket {
                Some(bucket) => {
                    let key = bucket::key(&job.sha256, &job.format);
                    let found = bucket.storage.get(&key, fetched, &job.sha256).await?;
                    if found == Fetched::Missing
                        && let Some(size) = bucket
                            .storage
                            .size(&bucket::key(&job.sha256, "opus"))
                            .await?
                    {
                        return Ok(Outcome::Found {
                            size: size as i64,
                            in_bucket: true,
                        });
                    }
                    found
                }
                None => Fetched::Missing,
            };
            match found {
                Fetched::Whole => {}
                Fetched::Missing => {
                    return Ok(Outcome::Failed("The original is missing.".into()));
                }
                Fetched::Damaged => {
                    return Ok(Outcome::Failed(
                        "The original in the bucket is damaged.".into(),
                    ));
                }
            }
            original = fetched.to_owned();
        }
        let mut command = self.command();
        // The format is known, so ffmpeg must not guess: some formats refer to other files.
        let format = if job.format == "m4a" {
            "mov"
        } else {
            &job.format
        };
        command
            .args(["-v", "error", "-protocol_whitelist", "file"])
            .args(if library.bucket.is_none() {
                &["-readrate", SPEED][..]
            } else {
                &[]
            })
            .args(["-threads", "1", "-f", format, "-i"])
            .arg(address(&original))
            .args([
                "-map",
                "0:a:0",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
            ])
            .args(["-c:a", "libopus", "-b:a", BITRATE, "-threads", "1"]);
        if job.channels > 2 {
            command.args(["-ac", "2"]);
        }
        command.args(["-f", "ogg", "-y"]).arg(address(partial));
        let limit = Duration::from_secs(600) + Duration::from_millis(job.duration_ms as u64 * 2);
        let Ok(output) = tokio::time::timeout(limit, command.output()).await else {
            return Ok(Outcome::Failed("It took too long.".into()));
        };
        let output = output.context("cannot start ffmpeg")?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            let last = message.lines().last().unwrap_or_default();
            let last: String = last.chars().take(300).collect();
            return Ok(Outcome::Failed(format!("{}: {last}", output.status)));
        }
        let path = partial.to_owned();
        let checked = tokio::task::spawn_blocking(move || check(&path)).await?;
        let Ok((size, duration_ms)) = checked else {
            return Ok(Outcome::Failed("The copy is damaged.".into()));
        };
        // A damaged original can end early without an error.
        if !same_length(duration_ms, job.duration_ms) {
            return Ok(Outcome::Failed(
                "The copy is not as long as the original.".into(),
            ));
        }
        if size >= job.size {
            return Ok(Outcome::Failed("The copy is not smaller.".into()));
        }
        // ffmpeg skips what it cannot read. Then the original must not be deleted.
        let clean = output.stderr.is_empty();
        Ok(Outcome::Ready { size, clean })
    }
}

fn same_length(copy_ms: i64, original_ms: i64) -> bool {
    (copy_ms - original_ms).abs() <= 1000 + original_ms / 100
}

fn address(path: &Path) -> std::ffi::OsString {
    let mut address = std::ffi::OsString::from("file:");
    address.push(path);
    address
}

/// Returns the size and duration, once the file would survive a power cut.
fn check(path: &Path) -> anyhow::Result<(i64, i64)> {
    let mut file = std::fs::File::open(path)?;
    file.sync_all()?;
    let opus = OpusFile::read_from(&mut file, ParseOptions::new().read_tags(false))?;
    let duration = opus.properties().duration().as_millis() as i64;
    Ok((file.metadata()?.len() as i64, duration))
}

async fn check_space(library: &Library, db: &SqlitePool, job: &Job) -> anyhow::Result<()> {
    let promised: i64 =
        sqlx::query_scalar("SELECT coalesce(sum(size), 0) FROM uploads WHERE state = 'receiving'")
            .fetch_one(db)
            .await?;
    let fetched = if job.in_bucket { job.size } else { 0 };
    let needed = job.duration_ms * BYTES_PER_MS + fetched;
    if !library.has_space(needed as u64, promised as u64)? {
        bail!("the disk is almost full");
    }
    Ok(())
}

async fn finish(
    library: &Library,
    db: &SqlitePool,
    job: &Job,
    partial: &Path,
    outcome: Outcome,
) -> anyhow::Result<()> {
    // So that a clean-up does not remove the original in between.
    let _files = library.files.lock().await;
    let clean = !matches!(outcome, Outcome::Ready { clean: false, .. });
    let found = matches!(outcome, Outcome::Found { .. });
    let (state, size, moved, error) = match outcome {
        Outcome::Ready { size, .. } => ("ready", Some(size), false, None),
        Outcome::Found { size, in_bucket } => ("ready", Some(size), in_bucket, None),
        Outcome::Failed(reason) => ("failed", None, false, Some(reason)),
    };
    let mut db = db.begin_with("BEGIN IMMEDIATE").await?;
    let updated = sqlx::query(
        "UPDATE small_files SET state = ?, size = ?, in_bucket = ?, error = ?
         WHERE audio_file_id = ? AND state = 'waiting'",
    )
    .bind(state)
    .bind(size)
    .bind(moved)
    .bind(error)
    .bind(&job.id)
    .execute(&mut *db)
    .await?;
    if size.is_none() {
        // The original is all there is.
        keep_originals(&mut db).await?;
    }
    if !clean {
        sqlx::query("UPDATE audio_files SET original = 'keep' WHERE id = ? AND original = 'drop'")
            .bind(&job.id)
            .execute(&mut *db)
            .await?;
    }
    if size.is_none() || found {
        db.commit().await?;
        return Ok(());
    }
    if updated.rows_affected() == 0 {
        // Stopped or deleted in the meantime.
        fs::remove_file(partial).await?;
        return Ok(());
    }
    let target = library.small_path(&job.sha256);
    let folder = target.parent().context("a file is in a folder")?;
    fs::create_dir_all(folder).await?;
    fs::rename(partial, &target).await?;
    fs::File::open(folder).await?.sync_all().await?;
    db.commit().await?;
    Ok(())
}

/// Deletes originals that nobody wants to keep, once their smaller copy is on the
/// disk. With a bucket, that waits until the copy is there; see `bucket.rs`.
async fn drop_originals(library: &Library, db: &SqlitePool) -> anyhow::Result<()> {
    if library.bucket.is_some() {
        return Ok(());
    }
    let _files = library.files.lock().await;
    let files: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT id, sha256, format, small_files.size
         FROM small_files JOIN audio_files ON id = audio_file_id
         WHERE original = 'drop' AND state = 'ready' AND small_files.in_bucket = 0",
    )
    .fetch_all(db)
    .await?;
    for (id, sha256, format, size) in files {
        // Someone listens to it. It goes at a later round.
        if library.is_playing(&library.audio_path(&sha256, &format)) {
            continue;
        }
        let copy = fs::metadata(library.small_path(&sha256)).await;
        if !copy.is_ok_and(|copy| copy.len() == size as u64) {
            tracing::error!(sha256, "a smaller file is missing, so its original stays");
            continue;
        }
        sqlx::query("UPDATE audio_files SET original = 'gone' WHERE id = ?")
            .bind(&id)
            .execute(db)
            .await?;
        remove(&library.audio_path(&sha256, &format)).await?;
    }
    Ok(())
}

/// An original that is here although its copy replaced it: the server stopped just
/// before deleting it, or someone brought it back.
pub struct Replaced {
    id: String,
    pub sha256: String,
    /// Of the copy
    pub size: i64,
    pub in_bucket: bool,
    pub path: PathBuf,
}

impl Replaced {
    /// For when the copy is missing, and this is all there is.
    pub async fn convert_again(&self, db: &SqlitePool) -> anyhow::Result<()> {
        tracing::warn!(self.sha256, "a smaller file is missing and is made again");
        let mut db = db.begin_with("BEGIN IMMEDIATE").await?;
        for sql in [
            "UPDATE audio_files SET original = 'drop', in_bucket = 0 WHERE id = ?",
            "UPDATE small_files SET state = 'waiting', size = NULL, in_bucket = 0, error = NULL
             WHERE audio_file_id = ?",
        ] {
            sqlx::query(sql).bind(&self.id).execute(&mut *db).await?;
        }
        Ok(db.commit().await?)
    }
}

pub async fn replaced(library: &Library, db: &SqlitePool) -> anyhow::Result<Vec<Replaced>> {
    let gone: Vec<(String, String, String, i64, bool)> = sqlx::query_as(
        "SELECT id, sha256, format, coalesce(small_files.size, 0), small_files.in_bucket
         FROM audio_files JOIN small_files ON audio_file_id = id WHERE original = 'gone'",
    )
    .fetch_all(db)
    .await?;
    let mut found = Vec::new();
    for (id, sha256, format, size, in_bucket) in gone {
        let path = library.audio_path(&sha256, &format);
        if fs::try_exists(&path).await? {
            found.push(Replaced {
                id,
                sha256,
                size,
                in_bucket,
                path,
            });
        }
    }
    Ok(found)
}

/// After a start: removes unfinished files, and plans to make missing ones again.
async fn tidy(library: &Library, db: &SqlitePool) -> anyhow::Result<()> {
    let mut entries = fs::read_dir(library.dir.join("small")).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.path().extension().is_some_and(|end| end == "partial") {
            fs::remove_file(entry.path()).await?;
        }
    }
    for file in replaced(library, db).await? {
        // With a bucket, the copy may be there; see `bucket.rs`.
        if library.bucket.is_some() {
            break;
        }
        let copy = fs::metadata(library.small_path(&file.sha256)).await;
        if copy.is_ok_and(|copy| copy.len() == file.size as u64) {
            remove(&file.path).await?;
        } else {
            file.convert_again(db).await?;
        }
    }
    // Without its original, a missing copy cannot be made again. Someone may
    // still bring the file back.
    let ready: Vec<(String, String)> = sqlx::query_as(
        "SELECT audio_file_id, sha256 FROM small_files
         JOIN audio_files ON audio_files.id = audio_file_id
         WHERE state = 'ready' AND small_files.in_bucket = 0 AND original <> 'gone'",
    )
    .fetch_all(db)
    .await?;
    for (id, sha256) in ready {
        match fs::metadata(library.small_path(&sha256)).await {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // It may have moved since the backup that this database comes from.
                if let Some(bucket) = &library.bucket
                    && let key = bucket::key(&sha256, "opus")
                    && bucket.storage.size(&key).await?.is_some()
                {
                    continue;
                }
                sqlx::query(
                    "UPDATE small_files SET state = 'waiting', size = NULL WHERE audio_file_id = ?",
                )
                .bind(id)
                .execute(db)
                .await?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// For originals that will not get a smaller copy after all.
pub async fn keep_originals(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE audio_files SET original = 'keep' WHERE original = 'drop' AND id NOT IN
            (SELECT audio_file_id FROM small_files WHERE state <> 'failed')",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Which originals stay next to their smaller copy.
pub struct Keep {
    pub lossless: bool,
    pub lossy: bool,
}

impl Keep {
    /// Whether an audio file's original would be deleted after converting it.
    pub async fn drops(
        &self,
        db: &mut SqliteConnection,
        audio_file_id: &str,
    ) -> sqlx::Result<bool> {
        let sql = format!(
            "SELECT NOT iif(format = 'flac', ?2, ?3) AND {CONVERTIBLE} FROM audio_files WHERE id = ?1"
        );
        sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(audio_file_id)
            .bind(self.lossless)
            .bind(self.lossy)
            .fetch_one(db)
            .await
    }
}

/// Puts published songs on the list. `keep` says what happens to the originals
/// of `new` ones; those of songs that were in the library before stay.
pub async fn request_songs(
    db: &mut SqliteConnection,
    songs: &[String],
    new: &[String],
    keep: &Keep,
) -> sqlx::Result<()> {
    let sql = format!(
        "INSERT INTO small_files (audio_file_id)
         SELECT DISTINCT audio_files.id FROM recordings
         JOIN audio_files ON audio_files.id = recordings.audio_file_id
         WHERE recordings.id IN (SELECT value FROM json_each(?)) AND {CONVERTIBLE}
         ON CONFLICT DO NOTHING"
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(Json(songs))
        .execute(&mut *db)
        .await?;
    sqlx::query(
        "UPDATE audio_files SET original = iif(iif(format = 'flac', ?1, ?3), 'keep', 'drop')
         WHERE original <> 'gone' AND in_bucket = 0
            AND id IN (SELECT audio_file_id FROM small_files WHERE state = 'waiting')
            AND id IN (SELECT audio_file_id FROM recordings
                WHERE id IN (SELECT value FROM json_each(?2)))",
    )
    .bind(keep.lossless)
    .bind(Json(new))
    .bind(keep.lossy)
    .execute(db)
    .await?;
    Ok(())
}

/// Makes sure that a song has its original and a smaller copy, now or soon.
/// Returns false if that is not possible. Call with `Library::files` locked, so
/// that the original is not being deleted meanwhile.
pub async fn keep_both(
    db: &mut SqliteConnection,
    recording_id: &str,
    available: bool,
) -> sqlx::Result<bool> {
    let sql = format!(
        "SELECT audio_files.id, coalesce(state = 'ready', 0), {CONVERTIBLE}
         FROM recordings JOIN audio_files ON audio_files.id = recordings.audio_file_id
         LEFT JOIN small_files ON small_files.audio_file_id = audio_files.id
         WHERE recordings.id = ? AND original <> 'gone'"
    );
    let file: Option<(String, bool, bool)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(recording_id)
        .fetch_optional(&mut *db)
        .await?;
    let Some((file, ready, convertible)) = file else {
        return Ok(false);
    };
    if !ready {
        if !(available && convertible) {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO small_files (audio_file_id) VALUES (?)
             ON CONFLICT DO UPDATE SET state = 'waiting', error = NULL WHERE state = 'failed'",
        )
        .bind(&file)
        .execute(&mut *db)
        .await?;
    }
    sqlx::query("UPDATE audio_files SET original = 'keep' WHERE id = ? AND original = 'drop'")
        .bind(&file)
        .execute(db)
        .await?;
    Ok(true)
}

/// Puts all large songs without a copy on the list, also those that failed.
pub async fn request_all(db: &SqlitePool) -> sqlx::Result<()> {
    let sql = format!(
        "INSERT INTO small_files (audio_file_id)
         SELECT id FROM audio_files
         WHERE id IN (SELECT audio_file_id FROM recordings) AND {WORTHWHILE}
         ON CONFLICT DO UPDATE SET state = 'waiting', error = NULL WHERE state = 'failed'"
    );
    sqlx::query(AssertSqlSafe(sql)).execute(db).await?;
    Ok(())
}

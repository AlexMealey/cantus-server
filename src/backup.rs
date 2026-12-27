//! Copies of the database in `backups/`, and going back to one of them.
//!
//! Music and covers are not copied: they never change, and the files of deleted
//! albums stay for 30 days, longer than nightly copies are kept.

use std::{
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail, ensure};
use futures_util::{StreamExt, stream};
use sqlx::{Connection, SqliteConnection, SqlitePool};

use crate::{
    auth::now,
    db::{self, MIGRATOR},
    library::bucket,
    s3::Storage,
};

pub const NIGHTLY: &str = "cantus-";
const BEFORE_UPDATE: &str = "before-update-";
const BEFORE_RESTORE: &str = "before-restore-";
pub const KEEP_NIGHTLY: usize = 14;
const KEEP_BEFORE_UPDATE: usize = 3;
/// Hour of the day (UTC) after which a new nightly copy is made.
const NIGHT: i64 = 3;

pub struct Backups {
    dir: PathBuf,
}

pub struct Backup {
    pub name: String,
    pub size: u64,
    /// Unix time in seconds
    pub created_at: i64,
}

impl Backups {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("backups"),
        }
    }

    /// Newest first.
    pub fn list(&self) -> io::Result<Vec<Backup>> {
        let entries = match fs::read_dir(&self.dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".db") {
                continue;
            }
            let about = entry.metadata()?;
            let created = about.modified()?.duration_since(UNIX_EPOCH);
            found.push(Backup {
                name,
                size: about.len(),
                created_at: created.map_or(0, |time| time.as_secs() as i64),
            });
        }
        found.sort_by(|a, b| (b.created_at, &b.name).cmp(&(a.created_at, &a.name)));
        Ok(found)
    }

    pub fn latest_nightly(&self) -> io::Result<Option<Backup>> {
        let mut all = self.list()?.into_iter();
        Ok(all.find(|backup| backup.name.starts_with(NIGHTLY)))
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Makes today's copy if it is due. Called every hour, so that a server
    /// that was off at night catches up. Returns whether it made one.
    pub async fn nightly(&self, db: &SqlitePool, now: i64) -> anyhow::Result<bool> {
        if !crate::api::has_users(&mut *db.acquire().await?).await? {
            return Ok(false);
        }
        let (day, hour): (String, i64) = sqlx::query_as(
            "SELECT strftime('%Y-%m-%d', ?1, 'unixepoch'),
                CAST(strftime('%H', ?1, 'unixepoch') AS INTEGER)",
        )
        .bind(now)
        .fetch_one(db)
        .await?;
        let name = format!("{NIGHTLY}{day}.db");
        if self.dir.join(&name).exists() || (hour < NIGHT && self.latest_nightly()?.is_some()) {
            return Ok(false);
        }
        self.create(&mut *db.acquire().await?, &name).await?;
        self.prune(NIGHTLY, KEEP_NIGHTLY)?;
        Ok(true)
    }

    /// Copies the database while it is in use.
    async fn create(&self, db: &mut SqliteConnection, name: &str) -> anyhow::Result<PathBuf> {
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("cannot create {}", self.dir.display()))?;
        let path = self.dir.join(name);
        copy(db, &path).await?;
        tracing::info!(path = %path.display(), "database backed up");
        Ok(path)
    }

    /// Before a new version changes the tables, so that the old one can be used again.
    pub async fn before_update(&self, db: &mut SqliteConnection) -> anyhow::Result<()> {
        let name = format!("{BEFORE_UPDATE}{}.db", timestamp(db).await?);
        self.create(db, &name).await?;
        self.prune(BEFORE_UPDATE, KEEP_BEFORE_UPDATE)?;
        Ok(())
    }

    fn prune(&self, prefix: &str, keep: usize) -> io::Result<()> {
        // The names contain the date, which copying the files elsewhere does not change.
        let mut names: Vec<_> = self.list()?.into_iter().map(|backup| backup.name).collect();
        names.retain(|name| name.starts_with(prefix));
        names.sort_by(|a, b| b.cmp(a));
        for name in names.iter().skip(keep) {
            fs::remove_file(self.dir.join(name))?;
        }
        Ok(())
    }

    /// Accepts a path, or a name from the backup folder.
    fn find(&self, name: &str) -> anyhow::Result<PathBuf> {
        let candidates = [self.dir.join(name), PathBuf::from(name)];
        let mut files = candidates.into_iter().filter(|path| path.is_file());
        files
            .next()
            .with_context(|| format!("there is no backup {name}"))
    }
}

async fn timestamp(db: &mut SqliteConnection) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT strftime('%Y-%m-%d-%H%M%S', ?, 'unixepoch')")
        .bind(now())
        .fetch_one(db)
        .await
}

/// Writes a complete, compact copy. It only gets its name once it is finished.
async fn copy(db: &mut SqliteConnection, to: &Path) -> anyhow::Result<()> {
    let partial = to.with_extension("partial");
    remove_if_there(&partial)?;
    let written = sqlx::query("VACUUM INTO ?")
        .bind(
            partial
                .to_str()
                .context("the data directory is not UTF-8")?,
        )
        .execute(db)
        .await;
    if let Err(error) = written {
        remove_if_there(&partial)?;
        return Err(error).with_context(|| format!("cannot write {}", to.display()));
    }
    File::open(&partial)?.sync_all()?;
    fs::rename(&partial, to)?;
    sync_folder(to)
}

/// Makes sure that a new name survives a power cut.
fn sync_folder(file: &Path) -> anyhow::Result<()> {
    let folder = file.parent().context("a file is in a folder")?;
    Ok(File::open(folder)?.sync_all()?)
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Keeps a second server, or a restore, away from a data directory in use.
/// The lock ends with the process.
pub fn lock(data_dir: &Path) -> anyhow::Result<File> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("cannot create data directory {}", data_dir.display()))?;
    let file = File::create(data_dir.join("cantus.lock")).context("cannot create cantus.lock")?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            bail!("a server is using {}. Stop it first", data_dir.display())
        }
        Err(TryLockError::Error(error)) => Err(error).context("cannot lock the data directory"),
    }
}

async fn open(path: &Path) -> anyhow::Result<SqliteConnection> {
    SqliteConnection::connect_with(&db::options(path))
        .await
        .with_context(|| format!("cannot open {}", path.display()))
}

/// Makes a copy by hand. Works while the server runs.
pub async fn create(data_dir: &Path) -> anyhow::Result<PathBuf> {
    let mut db = open(&data_dir.join("cantus.db")).await?;
    let name = format!("manual-{}.db", timestamp(&mut db).await?);
    let path = Backups::new(data_dir).create(&mut db, &name).await?;
    db.close().await?;
    Ok(path)
}

pub struct Restored {
    /// Where the previous database went
    pub previous: Option<PathBuf>,
    pub accounts: i64,
    pub songs: i64,
    /// Music and covers that the backup expects but which are neither on the disk nor in the bucket
    pub missing: Vec<PathBuf>,
    /// Why the bucket could not be asked about more missing files
    pub bucket_error: Option<anyhow::Error>,
}

/// Replaces the database with a backup. The previous one is kept.
///
/// Everyone has to sign in again and open links stop working: the backup may
/// contain some that were revoked or used since.
pub async fn restore(
    data_dir: &Path,
    name: &str,
    bucket: Option<&Storage>,
) -> anyhow::Result<Restored> {
    let _lock = lock(data_dir)?;
    let backups = Backups::new(data_dir);
    let source = backups.find(name)?;
    let current = data_dir.join("cantus.db");
    ensure!(
        !current.exists() || source.canonicalize()? != current.canonicalize()?,
        "this is the current database, not a backup"
    );

    // Everything is prepared and checked before the current database is touched.
    let prepared = data_dir.join("cantus.restoring");
    remove_if_there(&prepared)?;
    let mut db = open(&source).await?;
    copy(&mut db, &prepared)
        .await
        .context("the backup is damaged, or the disk is full")?;
    db.close().await?;
    let mut db = open(&prepared).await?;
    let checked = prepare(&mut db, data_dir, bucket).await;
    db.close().await?;
    let mut restored = match checked {
        Ok(restored) => restored,
        Err(error) => {
            remove_if_there(&prepared)?;
            return Err(error);
        }
    };
    File::open(&prepared)?.sync_all()?;

    if current.exists() {
        fs::create_dir_all(&backups.dir)?;
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let previous = backups.dir.join(format!("{BEFORE_RESTORE}{seconds}.db"));
        // Moved as it is, because it may be damaged. SQLite finds the newest
        // changes, if there are any, in the files next to it.
        for suffix in ["-wal", "-shm", ""] {
            let (from, to) = (
                with_suffix(&current, suffix),
                with_suffix(&previous, suffix),
            );
            match fs::rename(from, to) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
        }
        restored.previous = Some(previous);
    }
    fs::rename(&prepared, &current)?;
    sync_folder(&current)?;
    Ok(restored)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

async fn prepare(
    db: &mut SqliteConnection,
    data_dir: &Path,
    bucket: Option<&Storage>,
) -> anyhow::Result<Restored> {
    let health: String = sqlx::query_scalar("PRAGMA integrity_check(1)")
        .fetch_one(&mut *db)
        .await?;
    ensure!(health == "ok", "the backup is damaged: {health}");
    let version: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&mut *db)
        .await
        .context("this is not a Cantus database")?;
    ensure!(
        MIGRATOR.version_exists(version),
        "the backup comes from a newer version of Cantus. Update the server first"
    );
    // Old backups may not have all of the tables yet.
    for (table, sql) in [
        ("sessions", "DELETE FROM sessions"),
        ("links", "DELETE FROM links"),
        // Later versions of the library may need these files.
        ("bucket_leftovers", "DELETE FROM bucket_leftovers"),
    ] {
        if has_table(db, table).await? {
            sqlx::query(sql).execute(&mut *db).await?;
        }
    }

    // Of songs whose original is not kept, one of two files is enough.
    let mut files: Vec<(String, String, String, bool)> = Vec::new();
    let (mut accounts, mut songs) = (0, 0);
    if has_table(db, "users").await? {
        accounts = sqlx::query_scalar("SELECT count(*) FROM users")
            .fetch_one(&mut *db)
            .await?;
    }
    if has_table(db, "recordings").await? {
        songs = sqlx::query_scalar("SELECT count(*) FROM recordings")
            .fetch_one(&mut *db)
            .await?;
        let optional: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('audio_files') WHERE name = 'original')",
        )
        .fetch_one(&mut *db)
        .await?;
        files = sqlx::query_as(if optional {
            "SELECT 'music', sha256, format, original <> 'keep' FROM audio_files
             UNION ALL SELECT 'images', id, format, 0 FROM images"
        } else {
            "SELECT 'music', sha256, format, 0 FROM audio_files
             UNION ALL SELECT 'images', id, format, 0 FROM images"
        })
        .fetch_all(&mut *db)
        .await?;
    }
    let (mut missing, mut elsewhere) = (Vec::new(), Vec::new());
    for (folder, hash, format, optional) in files {
        let path = crate::library::stored_path(data_dir, &folder, &hash, &format);
        let small = crate::library::stored_path(data_dir, "small", &hash, "opus");
        if path.is_file() || optional && small.is_file() {
            continue;
        }
        match bucket {
            Some(bucket) if folder == "music" => elsewhere.push(async move {
                let mut size = bucket.size(&bucket::key(&hash, &format)).await;
                if optional && matches!(size, Ok(None)) {
                    size = bucket.size(&bucket::key(&hash, "opus")).await;
                }
                (size, path)
            }),
            _ => missing.push(path),
        }
    }
    let mut bucket_error = None;
    let mut replies = stream::iter(elsewhere).buffer_unordered(16);
    while let Some((size, path)) = replies.next().await {
        match size {
            Ok(Some(_)) => {}
            Ok(None) => missing.push(path),
            Err(error) => {
                bucket_error = Some(error);
                break;
            }
        }
    }
    Ok(Restored {
        previous: None,
        accounts,
        songs,
        missing,
        bucket_error,
    })
}

async fn has_table(db: &mut SqliteConnection, name: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = ?)")
        .bind(name)
        .fetch_one(db)
        .await
}

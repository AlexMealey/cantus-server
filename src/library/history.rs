//! Changes that can be undone for 30 days. See the triggers in `0005_metadata.sql`.

use sqlx::{AssertSqlSafe, SqliteConnection};

use crate::{
    auth::{DAY, now},
    error::ApiError,
};

pub const LIFETIME: i64 = 30 * DAY;

/// From here until `finish`, everything that happens in this transaction
/// belongs to one change.
pub async fn begin(
    db: &mut SqliteConnection,
    user_id: &str,
    kind: &str,
    summary: &str,
) -> sqlx::Result<i64> {
    let id =
        sqlx::query("INSERT INTO changes (user_id, kind, summary, created_at) VALUES (?, ?, ?, ?)")
            .bind(user_id)
            .bind(kind)
            .bind(summary)
            .bind(now())
            .execute(&mut *db)
            .await?
            .last_insert_rowid();
    sqlx::query("UPDATE current_change SET change_id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(id)
}

/// Continues a change from an earlier transaction, or begins a new one if it
/// was undone meanwhile. Returns its ID.
pub async fn resume(
    db: &mut SqliteConnection,
    change: Option<i64>,
    user_id: &str,
    kind: &str,
    summary: &str,
) -> sqlx::Result<i64> {
    let continued = sqlx::query(
        "UPDATE current_change SET change_id = ?1 WHERE EXISTS (SELECT 1 FROM changes WHERE id = ?1)",
    )
    .bind(change)
    .execute(&mut *db)
    .await?;
    match change {
        Some(id) if continued.rows_affected() == 1 => Ok(id),
        _ => begin(db, user_id, kind, summary).await,
    }
}

/// Drops the change again if nothing was different.
pub async fn finish(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM changes WHERE id = (SELECT change_id FROM current_change)
         AND id NOT IN (SELECT change_id FROM undo_log)",
    )
    .execute(&mut *db)
    .await?;
    sqlx::query("UPDATE current_change SET change_id = NULL")
        .execute(db)
        .await?;
    Ok(())
}

/// Selects the number of newer changes that must be undone before `changes.id`.
pub const BLOCKERS: &str = "(SELECT count(DISTINCT later.change_id) FROM undo_log AS mine
    JOIN undo_log AS later ON later.tbl = mine.tbl AND later.row_key = mine.row_key
        AND later.change_id > mine.change_id
    WHERE mine.change_id = changes.id)";

/// Reverses a change and forgets it.
pub async fn undo(db: &mut SqliteConnection, id: i64) -> Result<(), ApiError> {
    let blockers: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {BLOCKERS} FROM changes WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(ApiError::NotFound)?;
    if blockers > 0 {
        return Err(ApiError::invalid(
            "Something newer changed the same music. Undo that first.",
        ));
    }
    let statements: Vec<String> =
        sqlx::query_scalar("SELECT sql FROM undo_log WHERE change_id = ? ORDER BY seq DESC")
            .bind(id)
            .fetch_all(&mut *db)
            .await?;
    // Rows can come back before the ones they belong to.
    sqlx::query("PRAGMA defer_foreign_keys = ON")
        .execute(&mut *db)
        .await?;
    for statement in statements {
        // Written by the triggers, which quote every value.
        sqlx::query(AssertSqlSafe(statement))
            .persistent(false)
            .execute(&mut *db)
            .await
            .map_err(conflict)?;
    }
    sqlx::query("DELETE FROM changes WHERE id = ?")
        .bind(id)
        .execute(&mut *db)
        .await?;
    Ok(())
}

/// Explains what cannot be reversed because, say, the same file was added again.
pub fn conflict(error: sqlx::Error) -> ApiError {
    match &error {
        sqlx::Error::Database(problem) if problem.message().contains("constraint") => {
            ApiError::invalid("The library has changed too much since then to undo this.")
        }
        _ => error.into(),
    }
}

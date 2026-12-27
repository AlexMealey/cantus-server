//! Keeps the search index in step with the library.

use sqlx::SqliteConnection;

/// Indexes an album, its songs and all artists on them again.
pub async fn index_release(db: &mut SqliteConnection, release_id: &str) -> sqlx::Result<()> {
    start(db).await?;
    sqlx::query(
        "INSERT OR IGNORE INTO reindex
         SELECT 'album', ?1
         UNION SELECT 'song', recording_id FROM release_tracks WHERE release_id = ?1
         UNION SELECT 'artist', artist_id FROM release_credits WHERE release_id = ?1
         UNION SELECT 'tag', tag_id FROM song_tags
            WHERE recording_id IN (SELECT recording_id FROM release_tracks WHERE release_id = ?1)
         UNION SELECT 'artist', artist_id FROM recording_credits
            WHERE recording_id IN (SELECT recording_id FROM release_tracks WHERE release_id = ?1)",
    )
    .bind(release_id)
    .execute(&mut *db)
    .await?;
    refresh(db).await
}

/// Indexes songs with their artists and tags again.
pub async fn index_songs(db: &mut SqliteConnection, ids: &[String]) -> sqlx::Result<()> {
    start(db).await?;
    sqlx::query(
        "INSERT INTO reindex SELECT DISTINCT 'song', value FROM json_each(?1)
         UNION SELECT 'artist', artist_id FROM recording_credits
            WHERE recording_id IN (SELECT value FROM json_each(?1))
         UNION SELECT 'tag', tag_id FROM song_tags
            WHERE recording_id IN (SELECT value FROM json_each(?1))",
    )
    .bind(sqlx::types::Json(ids))
    .execute(&mut *db)
    .await?;
    refresh(db).await
}

/// Empties the list of what to index. It exists per connection.
async fn start(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "CREATE TEMP TABLE IF NOT EXISTS reindex (kind TEXT, id TEXT, PRIMARY KEY (kind, id))",
    )
    .execute(&mut *db)
    .await?;
    sqlx::query("DELETE FROM reindex").execute(&mut *db).await?;
    Ok(())
}

async fn refresh(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM search WHERE (kind, id) IN (SELECT kind, id FROM reindex)")
        .execute(&mut *db)
        .await?;
    sqlx::query(
        "INSERT INTO search SELECT search_source.* FROM reindex
         JOIN search_source ON search_source.kind = reindex.kind AND search_source.id = reindex.id",
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// Forgets everything that was deleted.
pub async fn prune(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM search WHERE
            (kind = 'artist' AND id NOT IN (SELECT artist_id FROM recording_credits)
                AND id NOT IN (SELECT artist_id FROM release_credits))
            OR (kind = 'tag' AND id NOT IN (SELECT tag_id FROM song_tags))
            OR (kind = 'album' AND id NOT IN (SELECT id FROM releases WHERE NOT loose))
            OR (kind = 'song' AND id NOT IN (SELECT id FROM recordings))",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Indexes everything again, after changes that reach far.
pub async fn rebuild(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM search").execute(&mut *db).await?;
    sqlx::query("INSERT INTO search SELECT * FROM search_source")
        .execute(&mut *db)
        .await?;
    prune(db).await
}

/// Turns what someone typed into an FTS5 query: every word must start a word somewhere.
/// `None` if there is nothing to search for.
pub fn query(text: &str) -> Option<String> {
    let words: Vec<_> = text
        .split_whitespace()
        .map(|word| word.replace('"', ""))
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .take(10)
        .map(|word| format!("\"{word}\"*"))
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::query;

    #[test]
    fn quotes_words_so_that_operators_mean_nothing() {
        assert_eq!(
            query(r#" AC/DC  "back NOT"#).unwrap(),
            r#""AC/DC"* "back"* "NOT"*"#
        );
        assert_eq!(query(" - \"\" "), None);
    }
}

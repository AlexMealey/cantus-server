//! Finds songs that go well with others.

use std::collections::{HashMap, HashSet};

use sqlx::SqliteConnection;

use super::tags::TagKind;

const PER_ARTIST: usize = 3;

pub struct Wanted<'a> {
    pub user_id: &'a str,
    /// Songs that the others should go with
    pub seeds: &'a [String],
    pub exclude: &'a [String],
    /// Only songs with this tag
    pub tag_id: Option<&'a str>,
    /// How alike other artists are, from 0 to 1, by `artists.key`
    pub similar: &'a HashMap<String, f64>,
    pub limit: usize,
    /// Adds any songs if too few are related, so that music can go on
    pub fill: bool,
}

/// Song IDs, the best first. `random` gives numbers from 0 to 1.
pub async fn find(
    db: &mut SqliteConnection,
    wanted: &Wanted<'_>,
    random: impl Fn() -> f64,
) -> sqlx::Result<Vec<String>> {
    let seeds = serde_json::json!(wanted.seeds).to_string();
    let count = wanted.seeds.len().max(1) as f64;
    let mut scores: HashMap<String, f64> = HashMap::new();
    let mut add = |rows: Vec<(String, f64)>| {
        for (song, score) in rows {
            *scores.entry(song).or_default() += score;
        }
    };

    // A rare tag says more than one that every other song has.
    let songs: i64 = sqlx::query_scalar("SELECT count(*) FROM recordings")
        .fetch_one(&mut *db)
        .await?;
    let tags: Vec<(String, TagKind, i64, i64)> = sqlx::query_as(
        "SELECT id, kind, seeds, (SELECT count(*) FROM song_tags WHERE tag_id = id) FROM
            (SELECT tag_id AS id, count(*) AS seeds FROM song_tags
             WHERE recording_id IN (SELECT value FROM json_each(?)) GROUP BY tag_id)
         JOIN tags USING (id) ORDER BY seeds DESC LIMIT 30",
    )
    .bind(&seeds)
    .fetch_all(&mut *db)
    .await?;
    let tags: HashMap<String, f64> = tags
        .into_iter()
        .map(|(id, kind, seeds, all)| (id, tag_weight(kind, seeds as f64 / count, songs, all)))
        .collect();
    add(sqlx::query_as(
        "SELECT recording_id, sum(weights.value) FROM song_tags
         JOIN json_each(?) AS weights ON weights.key = tag_id GROUP BY recording_id",
    )
    .bind(serde_json::json!(tags).to_string())
    .fetch_all(&mut *db)
    .await?);

    // The same artists, whether they are named first or as a guest
    let artists: Vec<(String, i64)> = sqlx::query_as(
        "SELECT artist_id, count(*) FROM recording_credits
         WHERE recording_id IN (SELECT value FROM json_each(?)) GROUP BY artist_id",
    )
    .bind(&seeds)
    .fetch_all(&mut *db)
    .await?;
    let artists: HashMap<String, f64> = artists
        .into_iter()
        .map(|(id, seeds)| (id, 2.0 * (seeds as f64 / count).sqrt()))
        .collect();
    add(sqlx::query_as(
        "SELECT recording_id, max(weights.value) FROM recording_credits
         JOIN json_each(?) AS weights ON weights.key = artist_id GROUP BY recording_id",
    )
    .bind(serde_json::json!(artists).to_string())
    .fetch_all(&mut *db)
    .await?);

    if !wanted.similar.is_empty() {
        add(sqlx::query_as(
            "SELECT recording_id, max(1.5 * alike.value) FROM recording_credits
             JOIN artists ON artists.id = artist_id
             JOIN json_each(?) AS alike ON alike.key = artists.key GROUP BY recording_id",
        )
        .bind(serde_json::json!(wanted.similar).to_string())
        .fetch_all(&mut *db)
        .await?);
    }

    // Songs that people put on a playlist together. Only playlists this person can see
    // count, or suggestions would tell what is on the others. A long one says less.
    let playlists: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT playlist_id, count(*),
            (SELECT count(*) FROM playlist_songs AS every WHERE every.playlist_id = playlist_songs.playlist_id)
         FROM playlist_songs
         WHERE recording_id IN (SELECT value FROM json_each(?1)) AND playlist_id IN
            (SELECT id FROM playlists WHERE owner_id = ?2
             UNION SELECT playlist_id FROM playlist_shares WHERE user_id = ?2)
         GROUP BY playlist_id",
    )
    .bind(&seeds)
    .bind(wanted.user_id)
    .fetch_all(&mut *db)
    .await?;
    let playlists: HashMap<String, f64> = playlists
        .into_iter()
        .map(|(id, seeds, all)| (id, 5.0 * (seeds as f64 / count / (9 + all) as f64).sqrt()))
        .collect();
    add(sqlx::query_as(
        "SELECT recording_id, min(2.5, sum(weights.value)) FROM playlist_songs
         JOIN json_each(?) AS weights ON weights.key = playlist_id GROUP BY recording_id",
    )
    .bind(serde_json::json!(playlists).to_string())
    .fetch_all(&mut *db)
    .await?);

    let not: HashSet<&String> = wanted.seeds.iter().chain(wanted.exclude).collect();
    scores.retain(|song, _| !not.contains(song));
    if let Some(tag) = wanted.tag_id {
        let tagged: HashSet<String> =
            sqlx::query_scalar("SELECT recording_id FROM song_tags WHERE tag_id = ?")
                .bind(tag)
                .fetch_all(&mut *db)
                .await?
                .into_iter()
                .collect();
        scores.retain(|song, _| tagged.contains(song));
    }
    // Different every time, but a much better match still comes first.
    let mut ranked: Vec<(String, f64)> = scores
        .into_iter()
        .map(|(song, score)| (song, score * (0.7 + 0.6 * random())))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    // Enough to choose from, even if one artist has the best ones
    ranked.truncate(wanted.limit * 20);
    let ids: Vec<&String> = ranked.iter().map(|(song, _)| song).collect();
    let artists: HashMap<String, String> = sqlx::query_as(
        "SELECT recording_id, artist_id FROM recording_credits
         WHERE recording_id IN (SELECT value FROM json_each(?)) AND position =
            (SELECT min(position) FROM recording_credits AS all_of WHERE all_of.recording_id = recording_credits.recording_id)",
    )
    .bind(serde_json::json!(ids).to_string())
    .fetch_all(&mut *db)
    .await?
    .into_iter()
    .collect();
    let ranked = ranked.into_iter().map(|(song, _)| song).collect();
    let mut found = varied(ranked, &artists, wanted.limit);

    if wanted.fill && found.len() < wanted.limit {
        let not: Vec<&String> = not.into_iter().chain(&found).collect();
        let more: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM recordings WHERE id NOT IN (SELECT value FROM json_each(?))
             ORDER BY random() LIMIT ?",
        )
        .bind(serde_json::json!(not).to_string())
        .bind((wanted.limit - found.len()) as i64)
        .fetch_all(&mut *db)
        .await?;
        found.extend(more);
    }
    Ok(found)
}

/// `share` is how many of the seeds have it, from 0 to 1.
fn tag_weight(kind: TagKind, share: f64, songs: i64, tagged: i64) -> f64 {
    let kind = match kind {
        TagKind::Genre => 1.0,
        TagKind::Mood => 0.7,
        TagKind::Other => 0.4,
    };
    kind * share * (1.0 + songs as f64 / tagged.max(1) as f64).ln()
}

/// Takes only a few songs of each artist, unless there is nothing else.
fn varied(ranked: Vec<String>, artists: &HashMap<String, String>, limit: usize) -> Vec<String> {
    let mut taken: HashMap<Option<&String>, usize> = HashMap::new();
    let (mut found, rest): (Vec<_>, Vec<_>) = ranked.into_iter().partition(|song| {
        let taken = taken.entry(artists.get(song)).or_default();
        *taken += 1;
        *taken <= PER_ARTIST
    });
    found.extend(rest);
    found.truncate(limit);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rare_tags_and_genres_count_more() {
        let weight = tag_weight;
        assert!(weight(TagKind::Genre, 1.0, 1000, 5) > weight(TagKind::Genre, 1.0, 1000, 500));
        assert!(weight(TagKind::Genre, 1.0, 1000, 50) > weight(TagKind::Other, 1.0, 1000, 50));
        assert!(weight(TagKind::Mood, 1.0, 1000, 50) > weight(TagKind::Mood, 0.1, 1000, 50));
    }

    #[test]
    fn one_artist_does_not_fill_the_list() {
        let songs: Vec<String> = ["a1", "a2", "a3", "a4", "b1"].map(Into::into).into();
        let artist = |song: &String| (song.clone(), song[..1].to_owned());
        let artists = songs.iter().map(artist).collect();
        let found = |limit| varied(songs.clone(), &artists, limit);
        assert_eq!(found(4), ["a1", "a2", "a3", "b1"]);
        assert_eq!(found(9), ["a1", "a2", "a3", "b1", "a4"]);
    }
}

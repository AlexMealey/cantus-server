-- What a song is like. A tag stays when no song has it any more, so that undoing
-- a change always finds it, but only tags in use are ever shown.
CREATE TABLE tags (
    id   TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    key  TEXT NOT NULL UNIQUE,  -- lower case, with spaces for hyphens
    kind TEXT NOT NULL CHECK (kind IN ('genre', 'mood', 'other'))
) STRICT;

CREATE TABLE song_tags (
    recording_id TEXT NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    tag_id       TEXT NOT NULL REFERENCES tags (id),
    PRIMARY KEY (recording_id, tag_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX song_tags_tag ON song_tags (tag_id);

CREATE TRIGGER undo_song_tags_insert AFTER INSERT ON song_tags
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'song_tags', new.recording_id || '/' || new.tag_id,
        'DELETE FROM song_tags WHERE recording_id = ' || quote(new.recording_id) || ' AND tag_id = ' || quote(new.tag_id)
        FROM current_change;
END;

CREATE TRIGGER undo_song_tags_delete AFTER DELETE ON song_tags
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'song_tags', old.recording_id || '/' || old.tag_id,
        'INSERT INTO song_tags (recording_id, tag_id) VALUES (' || quote(old.recording_id) || ', ' || quote(old.tag_id) || ')'
        FROM current_change;
END;

-- As before, with tags.
DROP VIEW search_source;
CREATE VIEW search_source (kind, id, name, context) AS
    SELECT 'artist', id, name, '' FROM artists
    UNION ALL
    SELECT 'tag', id, name, '' FROM tags WHERE id IN (SELECT tag_id FROM song_tags)
    UNION ALL
    SELECT 'album', id, title,
        (SELECT coalesce(group_concat(name, ' '), '') FROM release_credits
         JOIN artists ON artists.id = artist_id WHERE release_id = releases.id)
        || ' ' || coalesce(year, '')
    FROM releases
    UNION ALL
    SELECT 'song', id, title,
        (SELECT coalesce(group_concat(name, ' '), '') FROM recording_credits
         JOIN artists ON artists.id = artist_id WHERE recording_id = recordings.id)
        || ' ' ||
        (SELECT coalesce(group_concat(releases.title || ' ' || coalesce(release_tracks.title, ''), ' '), '')
         FROM release_tracks JOIN releases ON releases.id = release_id
         WHERE recording_id = recordings.id)
        || ' ' ||
        (SELECT coalesce(group_concat(name, ' '), '') FROM song_tags
         JOIN tags ON tags.id = tag_id WHERE recording_id = recordings.id)
    FROM recordings;

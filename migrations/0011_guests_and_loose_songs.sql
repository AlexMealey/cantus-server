-- "Main feat. Guest": guests are credited on a song, but not on its album.
ALTER TABLE recording_credits ADD COLUMN guest INTEGER NOT NULL DEFAULT 0 CHECK (guest IN (0, 1));

-- A song without an album is stored as a release of its own that is never shown as
-- one. So it can have a cover and a year, and be edited, combined and deleted like others.
ALTER TABLE releases ADD COLUMN loose INTEGER NOT NULL DEFAULT 0 CHECK (loose IN (0, 1));
CREATE INDEX releases_loose ON releases (created_at) WHERE loose;

-- As before, with the new columns.
DROP TRIGGER undo_releases_update;
CREATE TRIGGER undo_releases_update AFTER UPDATE ON releases
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'releases', old.id,
        'UPDATE releases SET id = ' || quote(old.id) || ', title = ' || quote(old.title) || ', kind = ' || quote(old.kind) || ', year = ' || quote(old.year) || ', cover_id = ' || quote(old.cover_id) || ', added_by = ' || quote(old.added_by) || ', created_at = ' || quote(old.created_at) || ', loose = ' || quote(old.loose)
        || ' WHERE id = ' || quote(new.id)
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'image', old.cover_id
        FROM current_change WHERE old.cover_id IS NOT NULL;
END;

DROP TRIGGER undo_releases_delete;
CREATE TRIGGER undo_releases_delete AFTER DELETE ON releases
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'releases', old.id,
        'INSERT INTO releases (id, title, kind, year, cover_id, added_by, created_at, loose) VALUES (' || quote(old.id) || ', ' || quote(old.title) || ', ' || quote(old.kind) || ', ' || quote(old.year) || ', ' || quote(old.cover_id) || ', ' || quote(old.added_by) || ', ' || quote(old.created_at) || ', ' || quote(old.loose) || ')'
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'image', old.cover_id
        FROM current_change WHERE old.cover_id IS NOT NULL;
END;

DROP TRIGGER undo_recording_credits_update;
CREATE TRIGGER undo_recording_credits_update AFTER UPDATE ON recording_credits
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'recording_credits', old.recording_id,
        'UPDATE recording_credits SET recording_id = ' || quote(old.recording_id) || ', position = ' || quote(old.position) || ', artist_id = ' || quote(old.artist_id) || ', guest = ' || quote(old.guest)
        || ' WHERE recording_id = ' || quote(new.recording_id) || ' AND position = ' || quote(new.position)
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'artist', old.artist_id
        FROM current_change WHERE old.artist_id IS NOT NULL;
END;

DROP TRIGGER undo_recording_credits_delete;
CREATE TRIGGER undo_recording_credits_delete AFTER DELETE ON recording_credits
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'recording_credits', old.recording_id,
        'INSERT INTO recording_credits (recording_id, position, artist_id, guest) VALUES (' || quote(old.recording_id) || ', ' || quote(old.position) || ', ' || quote(old.artist_id) || ', ' || quote(old.guest) || ')'
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'artist', old.artist_id
        FROM current_change WHERE old.artist_id IS NOT NULL;
END;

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
    FROM releases WHERE NOT loose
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

-- Settings an administrator changes in the app.
CREATE TABLE settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE lyrics (
    recording_id TEXT PRIMARY KEY REFERENCES recordings (id) ON DELETE CASCADE,
    text         TEXT NOT NULL  -- plain, or LRC with a time on each line
) STRICT;

-- Other spellings and names of an artist, so that later uploads find them.
CREATE TABLE artist_aliases (
    key       TEXT PRIMARY KEY,
    artist_id TEXT NOT NULL REFERENCES artists (id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX artist_aliases_artist ON artist_aliases (artist_id);

-- What the beginning of a song sounds like, computed by people's devices.
-- Empty if that was not possible.
CREATE TABLE fingerprints (
    audio_file_id TEXT PRIMARY KEY REFERENCES audio_files (id) ON DELETE CASCADE,
    data          BLOB NOT NULL
) STRICT;

-- Songs that sound alike, for someone to decide about.
CREATE TABLE duplicate_pairs (
    a          TEXT    NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    b          TEXT    NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    similarity REAL    NOT NULL,
    dismissed  INTEGER NOT NULL DEFAULT 0 CHECK (dismissed IN (0, 1)),
    PRIMARY KEY (a, b),
    CHECK (a < b)
) STRICT, WITHOUT ROWID;
CREATE INDEX duplicate_pairs_b ON duplicate_pairs (b);

-- Undo. While `current_change` names a change, triggers write down how to
-- reverse everything that happens to the tables below. Undoing a change runs
-- its statements backwards. Changes are forgotten after 30 days.
CREATE TABLE changes (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id    TEXT    NOT NULL REFERENCES users (id),
    kind       TEXT    NOT NULL,
    summary    TEXT    NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE current_change (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    change_id INTEGER
) STRICT;
INSERT INTO current_change VALUES (1, NULL);

CREATE TABLE undo_log (
    seq       INTEGER PRIMARY KEY AUTOINCREMENT,
    change_id INTEGER NOT NULL REFERENCES changes (id) ON DELETE CASCADE,
    tbl       TEXT    NOT NULL,
    row_key   TEXT    NOT NULL,  -- two changes to the same row must be undone in order
    sql       TEXT    NOT NULL
) STRICT;
CREATE INDEX undo_log_change ON undo_log (change_id);
CREATE INDEX undo_log_row ON undo_log (tbl, row_key);

-- Things that only exist so that a change can be undone. This is the trash.
CREATE TABLE change_refs (
    change_id INTEGER NOT NULL REFERENCES changes (id) ON DELETE CASCADE,
    kind      TEXT    NOT NULL CHECK (kind IN ('audio', 'image', 'artist')),
    id        TEXT    NOT NULL,
    PRIMARY KEY (change_id, kind, id)
) STRICT, WITHOUT ROWID;
CREATE INDEX change_refs_target ON change_refs (kind, id);

CREATE TRIGGER undo_artists_update AFTER UPDATE ON artists
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'artists', old.id,
        'UPDATE artists SET id = ' || quote(old.id) || ', name = ' || quote(old.name) || ', key = ' || quote(old.key)
        || ' WHERE id = ' || quote(new.id)
        FROM current_change;
END;

CREATE TRIGGER undo_artist_aliases_insert AFTER INSERT ON artist_aliases
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'artist_aliases', new.key,
        'DELETE FROM artist_aliases WHERE key = ' || quote(new.key)
        FROM current_change;
END;

CREATE TRIGGER undo_artist_aliases_update AFTER UPDATE ON artist_aliases
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'artist_aliases', old.key,
        'UPDATE artist_aliases SET key = ' || quote(old.key) || ', artist_id = ' || quote(old.artist_id)
        || ' WHERE key = ' || quote(new.key)
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'artist', old.artist_id
        FROM current_change WHERE old.artist_id IS NOT NULL;
END;

CREATE TRIGGER undo_artist_aliases_delete AFTER DELETE ON artist_aliases
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'artist_aliases', old.key,
        'INSERT INTO artist_aliases (key, artist_id) VALUES (' || quote(old.key) || ', ' || quote(old.artist_id) || ')'
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'artist', old.artist_id
        FROM current_change WHERE old.artist_id IS NOT NULL;
END;

CREATE TRIGGER undo_recordings_update AFTER UPDATE ON recordings
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'recordings', old.id,
        'UPDATE recordings SET id = ' || quote(old.id) || ', title = ' || quote(old.title) || ', audio_file_id = ' || quote(old.audio_file_id) || ', added_by = ' || quote(old.added_by) || ', created_at = ' || quote(old.created_at)
        || ' WHERE id = ' || quote(new.id)
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'audio', old.audio_file_id
        FROM current_change WHERE old.audio_file_id IS NOT NULL;
END;

CREATE TRIGGER undo_recordings_delete AFTER DELETE ON recordings
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'recordings', old.id,
        'INSERT INTO recordings (id, title, audio_file_id, added_by, created_at) VALUES (' || quote(old.id) || ', ' || quote(old.title) || ', ' || quote(old.audio_file_id) || ', ' || quote(old.added_by) || ', ' || quote(old.created_at) || ')'
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'audio', old.audio_file_id
        FROM current_change WHERE old.audio_file_id IS NOT NULL;
END;

CREATE TRIGGER undo_releases_update AFTER UPDATE ON releases
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'releases', old.id,
        'UPDATE releases SET id = ' || quote(old.id) || ', title = ' || quote(old.title) || ', kind = ' || quote(old.kind) || ', year = ' || quote(old.year) || ', cover_id = ' || quote(old.cover_id) || ', added_by = ' || quote(old.added_by) || ', created_at = ' || quote(old.created_at)
        || ' WHERE id = ' || quote(new.id)
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'image', old.cover_id
        FROM current_change WHERE old.cover_id IS NOT NULL;
END;

CREATE TRIGGER undo_releases_delete AFTER DELETE ON releases
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'releases', old.id,
        'INSERT INTO releases (id, title, kind, year, cover_id, added_by, created_at) VALUES (' || quote(old.id) || ', ' || quote(old.title) || ', ' || quote(old.kind) || ', ' || quote(old.year) || ', ' || quote(old.cover_id) || ', ' || quote(old.added_by) || ', ' || quote(old.created_at) || ')'
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'image', old.cover_id
        FROM current_change WHERE old.cover_id IS NOT NULL;
END;

CREATE TRIGGER undo_release_tracks_update AFTER UPDATE ON release_tracks
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'release_tracks', old.id,
        'UPDATE release_tracks SET id = ' || quote(old.id) || ', release_id = ' || quote(old.release_id) || ', disc = ' || quote(old.disc) || ', number = ' || quote(old.number) || ', title = ' || quote(old.title) || ', recording_id = ' || quote(old.recording_id)
        || ' WHERE id = ' || quote(new.id)
        FROM current_change;
END;

CREATE TRIGGER undo_release_tracks_delete AFTER DELETE ON release_tracks
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'release_tracks', old.id,
        'INSERT INTO release_tracks (id, release_id, disc, number, title, recording_id) VALUES (' || quote(old.id) || ', ' || quote(old.release_id) || ', ' || quote(old.disc) || ', ' || quote(old.number) || ', ' || quote(old.title) || ', ' || quote(old.recording_id) || ')'
        FROM current_change;
END;

CREATE TRIGGER undo_recording_credits_insert AFTER INSERT ON recording_credits
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'recording_credits', new.recording_id,
        'DELETE FROM recording_credits WHERE recording_id = ' || quote(new.recording_id) || ' AND position = ' || quote(new.position)
        FROM current_change;
END;

CREATE TRIGGER undo_recording_credits_update AFTER UPDATE ON recording_credits
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'recording_credits', old.recording_id,
        'UPDATE recording_credits SET recording_id = ' || quote(old.recording_id) || ', position = ' || quote(old.position) || ', artist_id = ' || quote(old.artist_id)
        || ' WHERE recording_id = ' || quote(new.recording_id) || ' AND position = ' || quote(new.position)
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'artist', old.artist_id
        FROM current_change WHERE old.artist_id IS NOT NULL;
END;

CREATE TRIGGER undo_recording_credits_delete AFTER DELETE ON recording_credits
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'recording_credits', old.recording_id,
        'INSERT INTO recording_credits (recording_id, position, artist_id) VALUES (' || quote(old.recording_id) || ', ' || quote(old.position) || ', ' || quote(old.artist_id) || ')'
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'artist', old.artist_id
        FROM current_change WHERE old.artist_id IS NOT NULL;
END;

CREATE TRIGGER undo_release_credits_insert AFTER INSERT ON release_credits
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'release_credits', new.release_id,
        'DELETE FROM release_credits WHERE release_id = ' || quote(new.release_id) || ' AND position = ' || quote(new.position)
        FROM current_change;
END;

CREATE TRIGGER undo_release_credits_update AFTER UPDATE ON release_credits
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'release_credits', old.release_id,
        'UPDATE release_credits SET release_id = ' || quote(old.release_id) || ', position = ' || quote(old.position) || ', artist_id = ' || quote(old.artist_id)
        || ' WHERE release_id = ' || quote(new.release_id) || ' AND position = ' || quote(new.position)
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'artist', old.artist_id
        FROM current_change WHERE old.artist_id IS NOT NULL;
END;

CREATE TRIGGER undo_release_credits_delete AFTER DELETE ON release_credits
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'release_credits', old.release_id,
        'INSERT INTO release_credits (release_id, position, artist_id) VALUES (' || quote(old.release_id) || ', ' || quote(old.position) || ', ' || quote(old.artist_id) || ')'
        FROM current_change;
    INSERT OR IGNORE INTO change_refs SELECT change_id, 'artist', old.artist_id
        FROM current_change WHERE old.artist_id IS NOT NULL;
END;

CREATE TRIGGER undo_playlist_songs_update AFTER UPDATE ON playlist_songs
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'playlist_songs', old.playlist_id || '/' || old.recording_id,
        'UPDATE OR IGNORE playlist_songs SET playlist_id = ' || quote(old.playlist_id) || ', recording_id = ' || quote(old.recording_id) || ', position = ' || quote(old.position) || ', added_by = ' || quote(old.added_by)
        || ' WHERE playlist_id = ' || quote(new.playlist_id) || ' AND recording_id = ' || quote(new.recording_id)
        FROM current_change;
END;

CREATE TRIGGER undo_playlist_songs_delete AFTER DELETE ON playlist_songs
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'playlist_songs', old.playlist_id || '/' || old.recording_id,
        'INSERT OR IGNORE INTO playlist_songs (playlist_id, recording_id, position, added_by) SELECT ' || quote(old.playlist_id) || ', ' || quote(old.recording_id) || ', ' || quote(old.position) || ', ' || quote(old.added_by)
        || ' WHERE EXISTS (SELECT 1 FROM playlists WHERE id = ' || quote(old.playlist_id) || ')'
        FROM current_change;
END;

CREATE TRIGGER undo_lyrics_insert AFTER INSERT ON lyrics
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'lyrics', new.recording_id,
        'DELETE FROM lyrics WHERE recording_id = ' || quote(new.recording_id)
        FROM current_change;
END;

CREATE TRIGGER undo_lyrics_update AFTER UPDATE ON lyrics
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'lyrics', old.recording_id,
        'UPDATE lyrics SET recording_id = ' || quote(old.recording_id) || ', text = ' || quote(old.text)
        || ' WHERE recording_id = ' || quote(new.recording_id)
        FROM current_change;
END;

CREATE TRIGGER undo_lyrics_delete AFTER DELETE ON lyrics
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'lyrics', old.recording_id,
        'INSERT INTO lyrics (recording_id, text) VALUES (' || quote(old.recording_id) || ', ' || quote(old.text) || ')'
        FROM current_change;
END;

CREATE TRIGGER undo_duplicate_pairs_delete AFTER DELETE ON duplicate_pairs
WHEN (SELECT change_id FROM current_change) IS NOT NULL BEGIN
    INSERT INTO undo_log (change_id, tbl, row_key, sql) SELECT change_id, 'duplicate_pairs', old.a || '/' || old.b,
        'INSERT INTO duplicate_pairs (a, b, similarity, dismissed) VALUES (' || quote(old.a) || ', ' || quote(old.b) || ', ' || quote(old.similarity) || ', ' || quote(old.dismissed) || ')'
        FROM current_change;
END;

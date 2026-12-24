-- What people can search for. `name` counts more than `context`.
CREATE VIEW search_source (kind, id, name, context) AS
    SELECT 'artist', id, name, '' FROM artists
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
    FROM recordings;

CREATE VIRTUAL TABLE search USING fts5 (
    kind UNINDEXED, id UNINDEXED, name, context,
    tokenize = "unicode61 remove_diacritics 2", prefix = '2 3'
);
INSERT INTO search SELECT * FROM search_source;

CREATE TABLE playlists (
    id          TEXT    PRIMARY KEY,
    owner_id    TEXT    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name        TEXT    NOT NULL,
    description TEXT    NOT NULL DEFAULT '',
    accent      TEXT,  -- "#rrggbb"
    created_at  INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;
CREATE INDEX playlists_owner ON playlists (owner_id);

-- A song is on a playlist at most once. Positions may have gaps.
CREATE TABLE playlist_songs (
    playlist_id  TEXT    NOT NULL REFERENCES playlists (id) ON DELETE CASCADE,
    recording_id TEXT    NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    position     INTEGER NOT NULL,
    added_by     TEXT    NOT NULL REFERENCES users (id),
    PRIMARY KEY (playlist_id, recording_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX playlist_songs_order ON playlist_songs (playlist_id, position);
CREATE INDEX playlist_songs_recording ON playlist_songs (recording_id);

CREATE TABLE playlist_shares (
    playlist_id TEXT    NOT NULL REFERENCES playlists (id) ON DELETE CASCADE,
    user_id     TEXT    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    can_edit    INTEGER NOT NULL CHECK (can_edit IN (0, 1)),
    PRIMARY KEY (playlist_id, user_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX playlist_shares_user ON playlist_shares (user_id);

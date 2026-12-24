-- One stored file. Its details never change, because files are never rewritten.
CREATE TABLE audio_files (
    id          TEXT    PRIMARY KEY,
    sha256      TEXT    NOT NULL UNIQUE,  -- of the whole file; also its name on disk
    audio_hash  BLOB    NOT NULL UNIQUE,  -- of the audio only, so retagged copies match
    format      TEXT    NOT NULL CHECK (format IN ('flac', 'mp3', 'm4a')),
    size        INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    bitrate     INTEGER NOT NULL,  -- kbps
    sample_rate INTEGER NOT NULL,
    channels    INTEGER NOT NULL,
    bit_depth   INTEGER,
    created_at  INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE TABLE images (
    id         TEXT    PRIMARY KEY,  -- SHA-256 of the file
    format     TEXT    NOT NULL CHECK (format IN ('jpeg', 'png', 'webp')),
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE TABLE uploads (
    id            TEXT    PRIMARY KEY,
    user_id       TEXT    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    filename      TEXT    NOT NULL,  -- for display only, never used as a path
    size          INTEGER NOT NULL,
    state         TEXT    NOT NULL DEFAULT 'receiving' CHECK (state IN ('receiving', 'ready', 'failed')),
    error         TEXT,
    audio_file_id TEXT    REFERENCES audio_files (id),
    updated_at    INTEGER NOT NULL DEFAULT (unixepoch()),
    CHECK ((state = 'ready') = (audio_file_id IS NOT NULL))
) STRICT;
CREATE INDEX uploads_user ON uploads (user_id);
CREATE INDEX uploads_audio_file ON uploads (audio_file_id);

CREATE TABLE artists (
    id   TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    key  TEXT NOT NULL UNIQUE  -- lower case with single spaces, to match spellings
) STRICT;

-- A song, independent of the albums it appears on.
CREATE TABLE recordings (
    id            TEXT    PRIMARY KEY,
    title         TEXT    NOT NULL,
    audio_file_id TEXT    NOT NULL UNIQUE REFERENCES audio_files (id),
    added_by      TEXT    NOT NULL REFERENCES users (id),
    created_at    INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

CREATE TABLE releases (
    id         TEXT    PRIMARY KEY,
    title      TEXT    NOT NULL,
    kind       TEXT    NOT NULL CHECK (kind IN ('album', 'ep', 'single', 'compilation')),
    year       INTEGER,
    cover_id   TEXT    REFERENCES images (id),
    added_by   TEXT    NOT NULL REFERENCES users (id),
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;
CREATE INDEX releases_created ON releases (created_at);
CREATE INDEX releases_cover ON releases (cover_id);

-- A song's place on an album.
CREATE TABLE release_tracks (
    id           TEXT    PRIMARY KEY,
    release_id   TEXT    NOT NULL REFERENCES releases (id) ON DELETE CASCADE,
    disc         INTEGER NOT NULL,
    number       INTEGER NOT NULL,
    title        TEXT,  -- only if this album names the song differently
    recording_id TEXT    NOT NULL REFERENCES recordings (id),
    UNIQUE (release_id, disc, number)
) STRICT;
CREATE INDEX release_tracks_recording ON release_tracks (recording_id);

CREATE TABLE recording_credits (
    recording_id TEXT    NOT NULL REFERENCES recordings (id) ON DELETE CASCADE,
    position     INTEGER NOT NULL,
    artist_id    TEXT    NOT NULL REFERENCES artists (id),
    PRIMARY KEY (recording_id, position)
) STRICT, WITHOUT ROWID;
CREATE INDEX recording_credits_artist ON recording_credits (artist_id);

CREATE TABLE release_credits (
    release_id TEXT    NOT NULL REFERENCES releases (id) ON DELETE CASCADE,
    position   INTEGER NOT NULL,
    artist_id  TEXT    NOT NULL REFERENCES artists (id),
    PRIMARY KEY (release_id, position)
) STRICT, WITHOUT ROWID;
CREATE INDEX release_credits_artist ON release_credits (artist_id);

-- Signs the short-lived tokens in media addresses.
CREATE TABLE media_secret (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    secret    TEXT    NOT NULL
) STRICT;

-- Smaller copies for streaming, made by this server in its own time. They can
-- always be made again from the original.
CREATE TABLE small_files (
    audio_file_id TEXT    PRIMARY KEY REFERENCES audio_files (id) ON DELETE CASCADE,
    state         TEXT    NOT NULL DEFAULT 'waiting' CHECK (state IN ('waiting', 'ready', 'failed')),
    size          INTEGER,
    error         TEXT,
    requested_at  INTEGER NOT NULL DEFAULT (unixepoch()),
    CHECK ((state = 'ready') = (size IS NOT NULL))
) STRICT;
CREATE INDEX small_files_waiting ON small_files (requested_at) WHERE state = 'waiting';

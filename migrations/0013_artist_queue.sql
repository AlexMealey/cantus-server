-- Names that may stand for several artists, to look up one after another.
CREATE TABLE artist_queue (
    artist_id TEXT PRIMARY KEY REFERENCES artists (id) ON DELETE CASCADE,
    -- Who started it
    user_id   TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE
) STRICT;

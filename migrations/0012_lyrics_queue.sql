-- Songs to find lyrics for, one after another.
CREATE TABLE lyrics_queue (
    recording_id TEXT PRIMARY KEY REFERENCES recordings (id) ON DELETE CASCADE,
    -- Who started the search through the library. NULL for new songs, which go first.
    user_id      TEXT REFERENCES users (id) ON DELETE CASCADE
) STRICT;

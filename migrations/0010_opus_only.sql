-- With a bucket, the original can be deleted once its smaller copy is there:
-- 'drop' is waiting for that, and 'gone' has only the smaller copy left.
ALTER TABLE audio_files ADD COLUMN original TEXT NOT NULL DEFAULT 'keep' CHECK (original IN ('keep', 'drop', 'gone'));
ALTER TABLE small_files ADD COLUMN in_bucket INTEGER NOT NULL DEFAULT 0 CHECK (in_bucket IN (0, 1));

-- Smaller copies have the hash of their original, and the format 'opus'.
CREATE TABLE new_leftovers (
    sha256 TEXT NOT NULL,
    format TEXT NOT NULL,
    PRIMARY KEY (sha256, format)
) STRICT;
INSERT INTO new_leftovers SELECT sha256, format FROM bucket_leftovers;
DROP TABLE bucket_leftovers;
ALTER TABLE new_leftovers RENAME TO bucket_leftovers;

-- What people get at /media/audio.
CREATE VIEW playable_files AS
SELECT id, duration_ms,
    iif(original = 'gone', 'opus', format) AS format,
    iif(original = 'gone', coalesce(small_files.size, audio_files.size), audio_files.size) AS size,
    iif(original = 'gone', 160, bitrate) AS bitrate,
    iif(original = 'gone', 48000, sample_rate) AS sample_rate,
    iif(original = 'gone', min(channels, 2), channels) AS channels,
    iif(original = 'gone', NULL, bit_depth) AS bit_depth,
    iif(original = 'gone', NULL, small_files.size) AS small_size
FROM audio_files LEFT JOIN small_files ON audio_file_id = id;

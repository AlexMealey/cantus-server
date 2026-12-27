-- Originals can move to a bucket, which leaves only the smaller copies here.
ALTER TABLE audio_files ADD COLUMN in_bucket INTEGER NOT NULL DEFAULT 0 CHECK (in_bucket IN (0, 1));

-- Files that may be in the bucket although no song needs them: deleted ones,
-- and uploads to it that did not finish.
CREATE TABLE bucket_leftovers (
    sha256 TEXT PRIMARY KEY,
    format TEXT NOT NULL
) STRICT;

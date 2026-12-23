-- Times are Unix seconds. Tokens are stored only as SHA-256 hashes.
CREATE TABLE users (
    id            TEXT    PRIMARY KEY,
    username      TEXT    NOT NULL UNIQUE,  -- always lower case
    password_hash TEXT    NOT NULL,
    role          TEXT    NOT NULL CHECK (role IN ('admin', 'contributor', 'listener')),
    -- JSON object of permission name to boolean; only differences from the role.
    overrides     TEXT    NOT NULL DEFAULT '{}',
    disabled      INTEGER NOT NULL DEFAULT 0 CHECK (disabled IN (0, 1)),
    created_at    INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

-- One row per signed-in device.
CREATE TABLE sessions (
    id                    TEXT    PRIMARY KEY,
    user_id               TEXT    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    device_name           TEXT    NOT NULL,
    access_hash           BLOB    NOT NULL UNIQUE,
    access_expires_at     INTEGER NOT NULL,
    refresh_hash          BLOB    NOT NULL UNIQUE,
    previous_refresh_hash BLOB,
    -- Whether the device has used the newest tokens, proving that they arrived.
    confirmed             INTEGER NOT NULL DEFAULT 0,
    created_at            INTEGER NOT NULL DEFAULT (unixepoch()),
    last_used_at          INTEGER NOT NULL DEFAULT (unixepoch()),
    expires_at            INTEGER NOT NULL
) STRICT;
CREATE INDEX sessions_user ON sessions (user_id);
CREATE INDEX sessions_previous_refresh ON sessions (previous_refresh_hash);

-- Single-use links: invitations and password resets. Deleted when used.
CREATE TABLE links (
    id         TEXT    PRIMARY KEY,
    kind       TEXT    NOT NULL CHECK (kind IN ('invite', 'reset')),
    token_hash BLOB    NOT NULL UNIQUE,
    role       TEXT    CHECK (role IN ('admin', 'contributor', 'listener')),
    user_id    TEXT    REFERENCES users (id) ON DELETE CASCADE,
    note       TEXT    NOT NULL DEFAULT '',
    created_by TEXT    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    expires_at INTEGER NOT NULL,
    CHECK ((kind = 'invite') = (role IS NOT NULL)),
    CHECK ((kind = 'reset') = (user_id IS NOT NULL))
) STRICT;

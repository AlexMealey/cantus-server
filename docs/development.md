# Development

[Commands](#commands) · [Configuration](#configuration) · [Accounts](#accounts) · [Music](#music) ·
[Online lookups](#online-lookups) · [Artists and tags](#artists-and-tags) · [Together](#together) · [Backups](#backups)

## Commands

Needs stable Rust and a C compiler (for the bundled SQLite).

```sh
cargo run                    # http://127.0.0.1:9097/api/v1/health
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo run -- openapi         # update openapi.json after changing the API
```

`openapi.json` is the contract with the web app. A test fails if it is stale. It includes the version from `Cargo.toml`,
so update it after a version change too.

Smaller files need ffmpeg with libopus, `nice` and `ionice`; without them they are not offered. Their tests are skipped
unless `CANTUS_TEST_FFMPEG` has the path of an ffmpeg. The image builds a small ffmpeg with only the parts this needs.
After changing the ffmpeg command, copy `/usr/local/bin/ffmpeg` out of the image and test with that one too, as both
`CANTUS_FFMPEG` and `CANTUS_TEST_FFMPEG`.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `CANTUS_LISTEN` | `127.0.0.1:9097` (image: `0.0.0.0:9097`) | IP address and port |
| `CANTUS_DATA_DIR` | `data` (image: `/data`) | Database, music, covers and unfinished uploads |
| `CANTUS_CORS_ORIGINS` | none | Comma-separated origins of the web app |
| `CANTUS_BEHIND_PROXY` | `false` (compose: `true`) | Trust the proxy's `X-Forwarded-For`. Only set it if clients cannot reach the server directly |
| `CANTUS_WEB_DIR` | none (image with the web app: `/web`) | Built web app to serve, with SPA fallback |
| `CANTUS_MIN_FREE_GB` | `5` | Uploads stop when less disk space than this would remain |
| `CANTUS_FFMPEG` | `ffmpeg` | The program that makes smaller files |
| `CANTUS_S3_ENDPOINT`, `CANTUS_S3_REGION`, `CANTUS_S3_BUCKET`, `CANTUS_S3_ACCESS_KEY`, `CANTUS_S3_SECRET_KEY` | none | A bucket for the music. Set all or none |
| `CANTUS_SERVER_NAME` | `Cantus` | Name shown to users |
| `CANTUS_MUSICBRAINZ_URL`, `CANTUS_COVER_ART_URL`, `CANTUS_LRCLIB_URL` | the public services | Mirrors to use instead, such as `https://musicbrainz.org/ws/2` |
| `CANTUS_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html) |

Errors have one shape: `{"error": {"code": "not_found", "message": "..."}}`. Programs should rely on `code`; `message`
may change.

## Accounts

While a server has no accounts, it prints a one-time setup token in its log at each start. Everyone else joins through
invite links. People have a role (administrator, contributor or listener) plus individual exceptions, and nobody can grant
permissions they do not have. The server sends no email: for a forgotten password, create a reset link.

Everyone with an account can see the usernames of the others, so that playlists can be shared. A playlist that is not
shared is visible to nobody else, not even administrators.

## Music

**Uploads:** FLAC, MP3 and AAC in M4A, up to 1 GiB a file, over [tus](https://tus.io), so they continue after an
interruption. Unfinished ones are deleted after 7 days. Files are never changed: titles, artists and covers are in the
database. The same audio with different tags is stored once. Deleting an album deletes its songs, unless another album
uses them.

**Known songs** (`src/api/known.rs`): clients can ask `POST /library/match` what is there already. `POST /releases` then
takes a `recording_id` instead of an upload, or both to replace the file with a better one, and a `release_id` to add to
an album. If only the smaller copy was kept, uploading the very same file brings its original back. With other tags it
does not, because files are named after their hash.

**Smaller copies** (`src/library/small.rs`): Opus at 160 kbps, in `small/`. Only FLAC and songs above 160 kbps are
converted. The uploader decides whether, and which originals stay (`keep_lossless`, `keep_lossy`); by default all do. An
original is only deleted once its copy is stored without any problem. Administrators can convert the large songs in the
rest of the library (FLAC, above 256 kbps, or from 15 MB) if that saves a fifth; those originals always stay. ffmpeg runs
for one song at a time with the lowest priority. The list survives restarts.

**Bucket** (`src/library/bucket.rs`): with the `CANTUS_S3_` variables, published music moves there in the background, and
media addresses redirect to signed ones. The first lines of `tests/bucket.rs` explain how to test with a real one.

**While someone listens**, a file is neither moved nor deleted, until the song's length and an hour after a player last
asked for it. Players give up if a different file answers in the middle of a song.

**Undo:** every edit, merge and deletion can be undone for 30 days. Files stay on disk until then, or until someone
chooses "Free space". Triggers in the database record how to reverse a change; a new table needs its own (see
`0005_metadata.sql`).

**Duplicates:** devices compute a fingerprint of how each song sounds. The server compares songs of about the same length
and lists likely copies for someone with the `merge` permission.

## Online lookups

Off until an administrator turns them on with an email or web address, which the services want for contact. From then on,
the titles, artists and lengths of **all music that anyone adds** are sent to MusicBrainz, the Cover Art Archive and
LRCLIB, with that address and the server's IP address. None of them needs an account or API key.

- **Limits:** half of what the services allow: LRCLIB 44 requests a minute, MusicBrainz one every two seconds. If a
  service asks for a pause, everyone waits.
- **Stored replies:** `lookup.db` keeps replies for 30 days, and "nothing found" for 7. It is not in the backups and can
  be deleted while the server is stopped.
- **Details and covers** only fill in what the files lack, if title, artist and lengths fit. Everything else is a
  suggestion.
- **Lyrics** are looked up in the background for the same title, artist and length. Existing ones are never replaced. An
  administrator can start this for the whole library, and undo it as a whole.

## Artists and tags

A song has main artists and guests, and is on the page of each. Albums list only main artists. `POST /artists/match` says
which names probably mean artists that the library already has.

Joint names such as "Ana & Ben" can be taken apart (`src/api/artist_fix.rs`, needs `edit_any`), by how MusicBrainz credits
up to three of their songs. If it does not know the songs, a name is split only if all its artists are in the library.

A song without an album is a hidden release (`releases.loose`) with its own cover and year. It is in no list of albums.

Tags come from MusicBrainz as suggestions. A single song gets those of its album. Administrators can search tags for all
untagged songs, which takes only confident matches and can be undone as a whole.

## Together

**Parties:** the server only holds the queue, the position and who is there, in memory. Each device plays the song itself
and follows the server's clock over a WebSocket (`/api/v1/parties/{id}/socket`; `PartyCommand` and `PartyMessage` in
`openapi.json`). Starting one needs `create_party`. Everyone can join, unless it is private. A restart ends all parties,
and an empty one ends after ten minutes.

**Screens** are parties where only one device plays. The owner steers it from another device. Invited people can only add
songs, unless the owner allows more.

**Friends** (`src/api/party/friends.rs`): devices report what they play to `/me/listening`. That is only kept in memory,
until the song should be over or for ten minutes after a pause. Each person can turn it off (`share_listening`).

## Backups

Every night after 3:00 UTC the server copies its database to `backups/` in the data directory and keeps the last 14. It
also makes a copy before an update changes the tables. Only these are safe to take from a running server: do not copy
`cantus.db` itself.

```sh
cantus-server backup          # another copy, any time
cantus-server restore         # list the copies
cantus-server restore <name>  # go back to one, with the server stopped
```

Music and covers are not in them. Copy `backups/`, `images/`, `music/` and `small/` to another machine: some songs are only
in `small/`, and the files have no readable names without the database. With a bucket, the nightly copies also go to
`backups/` in it. The originals are there too, but covers are not.

# cantus-server

Backend of Cantus, a private, self-hosted music service for a small group of
invited people. It stores and serves music, and can make smaller
copies of large files in the background.

## Development

Needs stable Rust and a C compiler (for the bundled SQLite). Smaller files need
ffmpeg with libopus, and `nice` and `ionice`; without them they are not offered.
Their tests are skipped too, unless `CANTUS_TEST_FFMPEG` has the path of one.

```sh
cargo run                    # http://127.0.0.1:8080/api/v1/health
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo run -- openapi         # update openapi.json after changing the API
```

`openapi.json` is the contract with the web app. A test fails if it is stale.
It includes the version from `Cargo.toml`, so update it after a version change.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `CANTUS_LISTEN` | `127.0.0.1:8080` (image: `0.0.0.0:8080`) | IP address and port |
| `CANTUS_DATA_DIR` | `data` (image: `/data`) | Database, music, covers and unfinished uploads |
| `CANTUS_CORS_ORIGINS` | none | Comma-separated origins of the web app |
| `CANTUS_BEHIND_PROXY` | `false` (compose: `true`) | Trust the proxy's `X-Forwarded-For`. Only set it if clients cannot reach the server directly |
| `CANTUS_WEB_DIR` | none | Built web app to serve, with SPA fallback |
| `CANTUS_MIN_FREE_GB` | `5` | Uploads stop when less disk space than this would remain |
| `CANTUS_FFMPEG` | `ffmpeg` | The program that makes smaller files |
| `CANTUS_S3_ENDPOINT`, `CANTUS_S3_REGION`, `CANTUS_S3_BUCKET`, `CANTUS_S3_ACCESS_KEY`, `CANTUS_S3_SECRET_KEY` | none | A bucket for the music. Set all or none |
| `CANTUS_SERVER_NAME` | `Cantus` | Name shown to users |
| `CANTUS_MUSICBRAINZ_URL`, `CANTUS_COVER_ART_URL`, `CANTUS_LRCLIB_URL`, `CANTUS_LASTFM_URL` | the public services | Mirrors to use instead, such as `https://musicbrainz.org/ws/2` |
| `CANTUS_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html) |

Errors have one shape: `{"error": {"code": "not_found", "message": "..."}}`.
Programs should rely on `code`; `message` may change.

## Accounts

While a server has no accounts, it prints a one-time setup token in its log at
each start. Enter it in the web app to create the administrator. Everyone else
joins through invite links made in the web app under People.

People have a role (administrator, contributor or listener) plus individual
exceptions. Nobody can grant permissions they do not have. If someone forgets
their password, create a reset link for them; the server sends no email.

## Music

Accepts FLAC, MP3 and AAC in M4A, up to 1 GiB a file. Files are never changed:
titles, artists and covers live in the database. A song that is already there,
even with different tags, is stored once and linked to both albums.

Uploads use the [tus](https://tus.io) protocol, so they continue after an
interruption. Unfinished ones are deleted after 7 days. Deleting an album also
deletes its songs, unless another album uses them.

Large files can get a smaller copy for streaming (Opus, 160 kbps) in `small/`:
FLAC, anything above 256 kbps and anything from 15 MB, if it saves at least a
fifth. Whoever uploads an album decides, and administrators can have copies made
of the rest of the library. `src/library/small.rs` runs ffmpeg for one song at a
time, on one thread, with the lowest priority and, without a bucket, at most 8
times as fast as listening. The list survives restarts. Missing copies are made again at the next
start, so backups can leave them out.

The image builds a small ffmpeg from Debian's source, with only the parts this
needs. After changing the ffmpeg command, test with that one too: copy
`/usr/local/bin/ffmpeg` out of the image and set `CANTUS_FFMPEG` to its path for
`cargo test`, next to `CANTUS_TEST_FFMPEG`.

With the `CANTUS_S3_` variables, music moves to a bucket in the background
(`src/library/bucket.rs`) once it is published. Of large files, only the smaller
copy is stored, unless the uploader also wants to keep the original
(`keep_originals`; if a client does not say, they are kept). An original is
deleted when the bucket has the copy, and never if converting it had any problem;
`/media/audio` then has the smaller copy too. Both addresses redirect to a signed
one at the bucket. Files have the same names as in the data directory, and
smaller copies are named after their original, so that older databases find them. `tests/bucket.rs` uses an imitation of S3; its first lines
explain how to test with a real one. See
[deploy/README.md](deploy/README.md#music-in-a-bucket) for setting it up.

Every edit, merge and deletion can be undone for 30 days. The files it needs
stay on disk until then, or until someone chooses "Free space" in the history.
Triggers in the database record how to reverse each change; a table that
changes should be undoable for needs its own (see `0005_metadata.sql`).

Devices compute a fingerprint of what each song sounds like. The server
compares it with songs of about the same length and lists likely copies for
someone with the `merge` permission to decide about.

## Online lookups

The server can ask MusicBrainz for album details, the Cover Art Archive for
covers and LRCLIB for lyrics. These services want to know whom to contact about
an app's requests, so lookups stay off until an administrator enters an email or
web address in the settings. The services receive that address, the server's IP
address, and the titles and artists that people look up. Replies are cached for
a day, and MusicBrainz gets at most one request per second.

Tags are looked up at MusicBrainz too. An administrator can also enter a
[Last.fm API key](https://www.last.fm/api/account/create), which adds suggested
tags and similar artists. The key is never sent back to browsers. Last.fm's
replies stay in memory for a day; only tags that a person accepts are stored.
Read its [terms](https://www.last.fm/api/tos) first.

The settings can also search tags for all untagged songs. That search only uses
MusicBrainz, takes only confident matches and can be undone as a whole.

## Backups

Every night after 3:00 UTC the server copies its database to `backups/` in the
data directory and keeps the last 14 copies. It also makes one before an update
changes the tables. These are the only copies safe to take of a running server:
do not copy `cantus.db` itself.

```sh
cantus-server backup          # another copy, any time
cantus-server restore         # list the copies
cantus-server restore <name>  # go back to one, with the server stopped
```

Music and covers are not in these copies. Copy `backups/`, `images/` and
`music/` to another machine; the files have no readable names without the
database. Deleted music stays on disk longer than the nightly copies do, unless
someone chooses "Free space" in the history.

If there is a bucket, the nightly copies also go to `backups/` in it, which keeps
the newest 14. The originals are there too, but covers are not.

## Playlists

A playlist belongs to one person, who can share it with others for listening or
for editing its songs. Nobody else can see it, not even administrators. To make
sharing possible, everyone with an account can see the usernames of the others.

## Listening parties

Everyone with an account can join a running party, unless it is private: then
only invited people can see it. Starting one needs the `create_party` permission. The host decides who else may choose the music. The
server only holds the queue, the position and who is there. Each device plays
the song itself and follows the server's clock over a WebSocket
(`/api/v1/parties/{id}/socket`). The messages are `PartyCommand` and
`PartyMessage` in `openapi.json`.

Parties live in memory, so a restart ends them. An empty one ends after ten
minutes.

A screen is a party of one device, such as the one at a television. Only that
device plays. Its owner and the people they invite steer it from their own
devices, and invited people can only add songs unless the owner allows more.
Everyone may share their own device this way.

## Friends

Everyone with an account sees what the others are listening to and can listen along: their device then follows the
friend's player from song to song. Each person can turn this off for themselves on the Friends page (`share_listening`).
Devices report what they play to `/me/listening`. The server only keeps that in memory, until the song should be over or
for ten minutes after a pause. See `src/api/party/friends.rs`.

## Deployment

[deploy/README.md](deploy/README.md) describes the whole way: a VPS with Docker,
the web app, backups, restoring and updates.

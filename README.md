# cantus-server

Backend of Cantus, a private, self-hosted music service for a small group of
invited people. It stores and serves music and never transcodes it.

## Development

Needs stable Rust and a C compiler (for the bundled SQLite).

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
| `CANTUS_SERVER_NAME` | `Cantus` | Name shown to users |
| `CANTUS_MUSICBRAINZ_URL`, `CANTUS_COVER_ART_URL`, `CANTUS_LRCLIB_URL` | the public services | Mirrors to use instead, such as `https://musicbrainz.org/ws/2` |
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

Back up the whole data directory. The files in `music/` have no readable names
without the database.

## Playlists

A playlist belongs to one person, who can share it with others for listening or
for editing its songs. Nobody else can see it, not even administrators. To make
sharing possible, everyone with an account can see the usernames of the others.

## Listening parties

Everyone with an account can join a running party; starting one needs the
`create_party` permission. The host decides who else may choose the music. The
server only holds the queue, the position and who is there. Each device plays
the song itself and follows the server's clock over a WebSocket
(`/api/v1/parties/{id}/socket`). The messages are `PartyCommand` and
`PartyMessage` in `openapi.json`.

Parties live in memory, so a restart ends them. An empty one ends after ten
minutes.

## Deployment

Needs Docker with Compose, a domain that points to the machine, and ports 80
and 443 open. Caddy obtains the TLS certificate.

```sh
cd deploy
cp .env.example .env         # then edit it
docker compose up -d --build
docker compose logs server   # shows the setup token
```

If the VPS has too little memory to compile, build the image elsewhere and
copy it with `docker save cantus-server | ssh <host> docker load`, then run
`docker compose up -d --no-build`.

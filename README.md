# cantus-server

Backend of Cantus, a private, self-hosted music service for a small group of
invited people. It stores and serves music, and can make smaller
copies of large files in the background.

## Development

Needs stable Rust and a C compiler (for the bundled SQLite). Smaller files need
ffmpeg with libopus, and `nice` and `ionice`; without them they are not offered.
Their tests are skipped too, unless `CANTUS_TEST_FFMPEG` has the path of one.

```sh
cargo run                    # http://127.0.0.1:9097/api/v1/health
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

Before uploading, clients can ask `POST /library/match` which songs and albums are
there already (`src/api/known.rs`). `POST /releases` then takes a `recording_id`
instead of an upload, or both to replace the song's file with a better one, and a
`release_id` to add to an album. If only the smaller copy of a song was kept,
uploading the very same file brings its original back. With other tags it does not,
because files are named after their hash.

Songs can get a smaller copy for streaming (Opus, 160 kbps) in `small/`. Whoever
uploads an album decides whether it is converted, and which originals stay next
to the copy: FLAC (`keep_lossless`) and MP3 or M4A (`keep_lossy`). If a client
does not say, they all stay. The web app suggests to keep FLAC and to replace the
others. Only FLAC and songs above 160 kbps are converted, because others would
become larger and worse. An original is deleted when its copy is stored, and
never if converting it had any problem; `/media/audio` then has the copy too.
Administrators can have copies made of the large songs in the rest of the
library: FLAC, anything above 256 kbps and anything from 15 MB, if it saves at
least a fifth. Those originals always stay.

`src/library/small.rs` runs ffmpeg for one song at a time, on one thread, with
the lowest priority and, without a bucket, at most 8 times as fast as listening.
The list survives restarts. Missing copies are made again at the next start if
there is an original.

The image builds a small ffmpeg from Debian's source, with only the parts this
needs. After changing the ffmpeg command, test with that one too: copy
`/usr/local/bin/ffmpeg` out of the image and set `CANTUS_FFMPEG` to its path for
`cargo test`, next to `CANTUS_TEST_FFMPEG`.

With the `CANTUS_S3_` variables, music moves to a bucket in the background
(`src/library/bucket.rs`) once it is published. Originals that are not kept are
deleted when the bucket has the copy. Both media addresses redirect to a signed
one at the bucket. Files have the same names as in the data directory, and
smaller copies are named after their original, so that older databases find them. `tests/bucket.rs` uses an imitation of S3; its first lines
explain how to test with a real one. See
[deploy/README.md](deploy/README.md#music-in-a-bucket) for setting it up.

While someone listens to a file, it is neither moved nor deleted: players give up
if a different file answers in the middle of a song. It stays for the song's length
and an hour after a player last asked for it.

Every edit, merge and deletion can be undone for 30 days. The files it needs
stay on disk until then, or until someone chooses "Free space" in the history.
Triggers in the database record how to reverse each change; a table that
changes should be undoable for needs its own (see `0005_metadata.sql`).

Devices compute a fingerprint of what each song sounds like. The server
compares it with songs of about the same length and lists likely copies for
someone with the `merge` permission to decide about.

## Online lookups

The server can ask MusicBrainz for album details, the Cover Art Archive for
covers and LRCLIB for lyrics. All of them are public and need no account or API
key. They want to know whom to contact about an app's requests, so an administrator
turns lookups on in the server settings with an email or web address. From then on, the titles, artists and lengths of
**all music that anyone adds** are sent to them, with that address and the
server's IP address.

- **Limits:** half of what the services allow. LRCLIB gets at most 44 requests a
  minute and MusicBrainz one every two seconds. If a service asks for a pause,
  everyone waits.
- **Stored replies:** `lookup.db` in the data directory keeps the parts of replies
  that Cantus uses for 30 days, and "nothing found" for 7. It is not part of the
  backups and can be deleted while the server is stopped.
- **Details and covers:** while someone adds music, the app asks for a matching
  album or song. It fills in only what the files lack, if title, artist and
  lengths fit. Everything else is a suggestion. Covers from there are 500 pixels wide.
- **Lyrics:** new songs without lyrics are looked up in the background, one after
  another. Only lyrics for the same title, artist and length are used, and existing
  ones are never replaced. An administrator can start this for the whole library in
  the settings, and undo it as a whole.

## Artists and songs without an album

A song has main artists and guests ("Tristam feat. Braken"). It is on the page of
each of them. Albums list only main artists. `POST /artists/match` says which
names probably mean artists that the library already has.

Joint names such as "Ana & Ben" that are in the library can be taken apart with a
button above the list of artists (`src/api/artist_fix.rs`, needs `edit_any`). They
are looked up in the background, one after another, by how MusicBrainz credits up to
three of their songs. A name that it lists as one artist stays. If it does not know
the songs, a name is split only if all its artists are in the library. The history
can undo all of it at once.

A song without an album is stored as a hidden release (`releases.loose`) with a
cover and year of its own. It is in no list of albums. Combining it into an album
moves it there.

## Tags

Tags are looked up at MusicBrainz, which knows genres of albums. A single song gets
those of the album it is on. They are only suggestions until a person accepts them.

The server settings can also search tags for all untagged songs. That search takes
only confident matches and can be undone as a whole.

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

Music and covers are not in these copies. Copy `backups/`, `images/`, `music/`
and `small/` to another machine: some songs are only in `small/`. The files have
no readable names without the database. Deleted music stays on disk longer than the nightly copies do, unless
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

One container holds the server and the web app. It listens on **port 9097**, only
on the machine itself, and nginx in front of it adds HTTPS. This is the short
version for a VPS that already runs nginx 1.25.1 or newer, Docker, Certbot and
git. [deploy/README.md](deploy/README.md) explains every step, setting up the
machine, backups, restoring, updates, and using Caddy if there is no nginx.

### 1. Create a bucket at Backblaze B2

The music goes there, and the database and covers stay on the VPS. To keep the
music on the VPS too, skip this step. In Backblaze's web console:

1. Create a **private** bucket that only Cantus uses.
2. In its lifecycle settings, choose **Keep only the last version**. Otherwise
   deleted music keeps costing money.
3. In its CORS rules, share files with one origin, `https://YOUR.DOMAIN`, and
   apply this to the **S3-compatible API**. Offline downloads and the search for
   duplicates need it.
4. Create an application key that may **read and write** this bucket only. The
   master key does not work. The key itself is only shown once.

### 2. Clone both repositories and start

On the VPS, in any folder you like. Both repositories have to be next to each
other:

```sh
git clone https://github.com/AlexMealey/cantus-server.git
git clone https://github.com/AlexMealey/cantus-web.git
cantus-server/deploy/setup.sh
```

The script asks where to keep the music: at Backblaze B2 (just press Enter), in
another bucket with an S3-compatible interface, or on this machine. For
Backblaze it needs the two parts of the application key, and finds the bucket and
endpoint by itself:

| Question | What to enter |
|---|---|
| keyID | The long number, not the name of the key |
| applicationKey | Only shown once, right after creating the key. It stays hidden while you paste it |

It checks the key. Then it asks for the folder of the database and covers:
`/srv/cantus`, unless you enter another one. That folder is outside of the
container, so it survives updates. The script saves everything in `deploy/.env`,
downloads the image that GitHub built, starts the container and shows the setup
token. If there is no image for these commits, it builds one. Run it again to
change the storage. It uses `sudo` to create that folder if you are not root, and
you need to be allowed to use Docker.

If the repositories are private, GitHub asks for a username and a
[token](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/creating-a-personal-access-token)
that may read them, instead of a password.

**Building needs a few GB of memory**, which only matters if the image cannot be
downloaded, such as on an ARM VPS. For a smaller VPS, build on your own computer, in the folder that contains both repositories, and copy the image. For
an ARM VPS, add `--platform linux/arm64` to the first command.

```sh
docker build -t cantus-server --target full --build-context web-source=cantus-web cantus-server
docker save cantus-server | gzip | ssh root@VPS docker load
```

Then run `cantus-server/deploy/setup.sh --no-build` on the VPS.

### 3. Put nginx in front of it

Point a subdomain at the VPS, and use it instead of `YOUR.DOMAIN`. As root, in the
folder with both repositories:

```sh
sed 's/music.example/YOUR.DOMAIN/' cantus-server/deploy/nginx.conf > /etc/nginx/conf.d/cantus.conf
nginx -t && systemctl reload nginx
certbot --nginx --redirect -d YOUR.DOMAIN
```

**On Rocky Linux** and its relatives, do this first. SELinux keeps nginx from
reaching Cantus otherwise, and Certbot comes from EPEL:

```sh
dnf install -y nginx epel-release && dnf install -y certbot python3-certbot-nginx
systemctl enable --now nginx
setsebool -P httpd_can_network_connect 1
firewall-cmd --permanent --add-service=http --add-service=https && firewall-cmd --reload
systemctl enable --now certbot-renew.timer
```

Then open `https://YOUR.DOMAIN` and create your account with the setup token.
Not earlier: without HTTPS, passwords travel unprotected.

### Using another port

If something else uses port 9097, the script asks for another port. Use that
one in the nginx file too. To change it later:

| Where | Default | Example for port 9000 |
|---|---|---|
| `cantus-server/deploy/.env` | `#CANTUS_PORT=9097` | `CANTUS_PORT=9000` |
| `/etc/nginx/conf.d/cantus.conf` | `proxy_pass http://127.0.0.1:9097;` | `proxy_pass http://127.0.0.1:9000;` |

Then run `docker compose up -d --no-build` in `cantus-server/deploy` and
`systemctl reload nginx`. Leave `CANTUS_LISTEN` alone: that is the port inside the
container. Do not open this port in the firewall. Only 80 and 443 have to be
reachable. Without Docker, the server also listens on `127.0.0.1:9097`, which
`CANTUS_LISTEN` changes.

### Updating

On the VPS, in the folder with both repositories:

```sh
cantus-server/deploy/update.sh
```

It gets the newest commits, downloads the image that GitHub built from them, and
restarts Cantus. Right after a push, it waits until GitHub is done. If the new
version does not start, it returns to the old one, unless the
[database may have changed](deploy/README.md#going-back-to-the-old-version).

With `--build` it builds the image on the VPS instead. That takes minutes.

The bucket has the only copy of the music, so
[copy it to another place](deploy/README.md#music-in-a-bucket) regularly, and the
[database and covers](deploy/README.md#5-backups) too.

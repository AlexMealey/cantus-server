<div align="center">

<img src="https://raw.githubusercontent.com/AlexMealey/cantus-web/main/static/icon-192.png" width="88" alt="">

# Cantus server

**Your own music, for you and the people you invite.**<br>
The small Rust server behind [Cantus](https://github.com/AlexMealey/cantus-web).

[Install](#install) · [Features](#features) · [Updating](#updating) · [Development](#development) · [Web app](https://github.com/AlexMealey/cantus-web) · [VPS guide](deploy/README.md)

<img src="https://raw.githubusercontent.com/AlexMealey/cantus-web/main/docs/images/showcase.webp" alt="Cantus on five phones: Home, an album, the player, a playlist, and what friends are listening to">

</div>

## Features

- **FLAC, MP3 and AAC**, with smaller Opus copies for streaming if you want them
- **Invite links**, roles and individual permissions
- **Your disk or a bucket:** keep music on the server, or at Backblaze B2 and other S3-compatible storage
- **Details, covers and lyrics** from MusicBrainz, the Cover Art Archive and LRCLIB, once you turn that on
- **Undo** for every edit, merge and deletion, for 30 days
- **Nightly backups** of the database

## Install

One container holds the server and the web app. You need a VPS with Docker, git, Certbot and nginx 1.25.1 or newer, and a
domain that points to it. New to this, or no nginx? The [VPS guide](deploy/README.md) explains every step.

### 1. Start Cantus

Clone both repositories next to each other:

```sh
git clone https://github.com/AlexMealey/cantus-server.git
git clone https://github.com/AlexMealey/cantus-web.git
cantus-server/deploy/setup.sh
```

The script asks where to keep the music, starts Cantus and shows a setup token. For a bucket,
[create it first](deploy/README.md#music-in-a-bucket).

### 2. Put nginx in front of it

As root, in the same folder, with your domain instead of `YOUR.DOMAIN`:

```sh
sed 's/music.example/YOUR.DOMAIN/' cantus-server/deploy/nginx.conf > /etc/nginx/conf.d/cantus.conf
nginx -t && systemctl reload nginx
certbot --nginx --redirect -d YOUR.DOMAIN
```

[Rocky Linux](deploy/README.md#rocky-linux) and [other ports](deploy/README.md#another-port) need a little more.

### 3. Create your account

Open `https://YOUR.DOMAIN` and enter the setup token. Not earlier: without HTTPS, passwords travel unprotected. Then
invite others in the settings, under People.

> [!IMPORTANT]
> The nightly backups do not contain the music or covers. [Copy them to another place](deploy/README.md#5-backups)
> regularly. With a bucket, [it has the only copy of the music](deploy/README.md#music-in-a-bucket).

## Updating

```sh
cantus-server/deploy/update.sh
```

It downloads the newest version and restarts Cantus. If that does not start, it returns to the old one, unless the
[database may have changed](deploy/README.md#going-back-to-the-old-version).

## Development

Needs stable Rust and a C compiler.

```sh
cargo run      # http://127.0.0.1:9097/api/v1/health
cargo test
```

Configuration, the API and how everything works: [docs/development.md](docs/development.md)

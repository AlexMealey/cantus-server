# Running Cantus on a VPS

This sets up the server and the web app on one machine, with one domain. It was
written for Debian 13 with 2 cores, 2 GB of memory and a large disk. Commands
marked **PC** run on your own computer, in the folder that contains
`cantus-server` and `cantus-web`. All others run on the VPS as root.

Replace `music.example` with your domain and `VPS` with the machine's address.

## 1. Domain

Create an `A` record for your domain with the VPS's IPv4 address, and an `AAAA`
record if it has an IPv6 address. Do not use a CDN proxy for it (at Cloudflare,
choose "DNS only"): proxies limit the size of uploads and may not allow
streaming music.

## 2. The machine

Log in with an SSH key, not a password. Then install updates, a firewall, and
[Docker](https://docs.docker.com/engine/install/debian/) from Docker's own
packages:

```sh
apt update && apt full-upgrade -y
apt install -y ufw unattended-upgrades rsync curl ca-certificates
ufw allow OpenSSH
ufw allow 80/tcp
ufw allow 443
ufw enable
install -m 0755 -d /etc/apt/keyrings
curl -fsSL https://download.docker.com/linux/debian/gpg -o /etc/apt/keyrings/docker.asc
echo "deb [signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/debian $(. /etc/os-release && echo $VERSION_CODENAME) stable" > /etc/apt/sources.list.d/docker.list
apt update && apt install -y docker-ce docker-ce-cli containerd.io docker-compose-plugin
```

If SSH listens on another port, allow that port instead of `OpenSSH`. Some
providers have a second firewall in their control panel. It needs ports 80 and
443 (TCP), and 443 (UDP) for HTTP/3.

If the large disk is separate, mount it at `/srv` now, and make sure it is in
`/etc/fstab`. Then create the folders:

```sh
mkdir -p /srv/cantus /srv/cantus-web /opt/cantus
chown 10001:10001 /srv/cantus
```

## 3. Copy Cantus to it

Compiling needs more memory than a small VPS has, so build on your PC. The image
only runs on the same kind of processor. For an ARM VPS, add
`--platform linux/arm64` to the first command.

**PC:**

```sh
docker build -t cantus-server cantus-server
docker save cantus-server | gzip | ssh root@VPS docker load
rsync -av cantus-server/deploy/ root@VPS:/opt/cantus/ --exclude .env
(cd cantus-web && pnpm install && pnpm build)
rsync -av --delete cantus-web/build/ root@VPS:/srv/cantus-web/
```

`--delete` removes older versions of the web app from `/srv/cantus-web`. Keep
nothing else in that folder.

## 4. Start it

```sh
cd /opt/cantus
cp .env.example .env
nano .env                                # set the domain and name
docker compose up -d --no-build
docker compose logs server               # shows the setup token
```

Open `https://music.example`, enter the setup token and create your account.
Invite others under People. Phones and computers can install the app from the
browser's menu.

If the page does not open, look at `docker compose logs caddy`. Usually the
domain does not point to the VPS yet, or a firewall blocks port 80 or 443.

Restarting the machine starts Cantus again.

## 5. Backups

Every night the server copies its database to `/srv/cantus/backups` and keeps
the last 14 copies. An administrator sees the last one in the app's settings.
These copies help against mistakes, but not against losing the disk. **Copy
everything to another place regularly.** The music is only useful together with
the database.

**PC:**

```sh
rsync -av --exclude '/cantus.*' --exclude /uploads root@VPS:/srv/cantus/ cantus-backup/
```

This copies the nightly databases first and then all covers and music, so every
database finds its files. After the first time it only copies what is new. It
never deletes anything on your PC. The backup contains password hashes and all
of the music, so keep it private. Do not leave out `small`: it has the only copy
of every song whose original was not kept.

To make a copy of the database at any time:

```sh
docker compose exec server cantus-server backup
```

## 6. Going back to a backup

```sh
cd /opt/cantus
docker compose stop server
docker compose run --rm server restore              # lists the backups
docker compose run --rm server restore cantus-2026-01-10.db
docker compose up -d --no-build
```

Restoring checks the backup first and keeps the database it replaces, as
`before-restore-….db` in the same folder. Delete that one yourself when you no
longer need it. Everyone has to sign in again, and invite links that were still
open stop working. Albums added after the backup are gone from the library.

**On a new machine**, follow steps 1 to 3 and create `.env`. Then copy the backup
there from your **PC**:

```sh
rsync -av cantus-backup/ root@VPS:/srv/cantus/
```

On the VPS, run `chown -R 10001:10001 /srv/cantus`, then restore the newest
database as above. It reports any music that is missing. Practise this once
before you need it.

## 7. Updating

Behind nginx, from clones of both repositories, [`update.sh`](../README.md#updating)
does all of this. Otherwise, first keep the old version within reach:

```sh
docker tag cantus-server cantus-server:previous
```

Then repeat step 3 and run `docker compose up -d --no-build` in `/opt/cantus`.

### Going back to the old version

If an update changes the database, the server first saves it as
`before-update-….db`. The old version cannot use the changed database, so restore
that file too. In the folder with `.env`:

```sh
docker compose stop server
docker tag cantus-server:previous cantus-server
docker compose run --rm server restore                       # lists the backups
docker compose run --rm server restore before-update-….db    # only if there is a new one
docker compose up -d --no-build
```

### Security updates

Docker reuses earlier results, including Debian's packages and ffmpeg. Every
month or so, build with `docker build --pull --no-cache -t cantus-server
cantus-server` in step 3 to get their security updates. GitHub does this by itself on
the first of each month for the image that `update.sh` downloads.

Caddy updates separately: `docker compose pull caddy`, then
`docker compose up -d --no-build`.

## Music in a bucket

The music can be in a bucket at any provider with an S3-compatible interface,
such as Backblaze B2 or Cloudflare R2. The database and covers stay on the VPS,
which then needs little disk space: choose one for its processor, because it
converts music to Opus.

New songs are converted to Opus unless the uploader unticks that. **FLAC originals
are kept too, and MP3 and M4A originals are deleted**; the uploader can change
both for each album. Unticking "Keep the FLAC originals" saves the most space in
the bucket. Deleted originals cannot be brought back, so keep your own copy of
them. MP3 and M4A files up to 160 kbps are stored as they are, because converting
them would make them larger and worse. Songs from before you set up the bucket
keep their originals. iPhones and Macs need iOS 18.4 or Safari 18.4 to play Opus files.

1. Create a **private** bucket that only this server uses, and a key that may
   list, read, write and delete files in this bucket only.
2. Allow web pages to read from it (a CORS rule). Downloads for offline use and
   the search for duplicates need this. Allow the method `GET` from the origin
   `https://music.example`. If the web app is on another host than the server,
   allow the origin `*`: files still only open with a signed address.
3. Turn off versions of files, or let the bucket delete old versions after some
   days. Otherwise deleted music keeps costing money.
4. Make a copy of everything, as described under Backups.
5. Set the five `CANTUS_S3_` variables in `.env`. The provider shows the endpoint
   and region; for R2, the region is `auto`. Then run
   `docker compose up -d --no-build`.

### Backblaze B2

`setup.sh` does step 5 for you. In Backblaze's web console, the other steps are:

1. Create a **private** bucket that only Cantus uses.
2. In its lifecycle settings, choose **Keep only the last version**.
3. In its CORS rules, share files with one origin, `https://YOUR.DOMAIN`, and apply this to the **S3-compatible API**.
4. Create an application key that may **read and write** this bucket only. The master key does not work.

The script then asks for the two parts of the key, and finds the bucket and endpoint by itself:

| Question | What to enter |
|---|---|
| keyID | The long number, not the name of the key |
| applicationKey | Only shown once, right after creating the key. It stays hidden while you paste it |

Run `setup.sh` again to change the storage. It keeps everything else.

### How music moves there

New songs still go to the VPS first, which checks and converts them. Then they
move to the bucket in the background, as do all songs that are already there. A file is only deleted from the VPS when the
bucket has it. While the bucket cannot be reached, songs stay on the VPS and
the server tries again every five minutes. Problems are in
`docker compose logs server`.

To play a song, devices are sent to an address at the provider that works for 12
to 24 hours, even if the person signs out in the meantime.

**Backups:** the nightly copies of the database also go to the bucket, in the
folder `backups`, which keeps the newest 14. They contain password hashes, so keep
the bucket private. If a copy fails, the server tries again every five minutes and
says so in its log.

Covers are only on the VPS, and the bucket holds the only copy of the music. So keep using the `rsync` command above, and copy the bucket too, for
example with [rclone](https://rclone.org/s3/) on your **PC**:

```sh
rclone copy my-bucket:my-cantus-music cantus-backup --include '/music/**' --include '/small/**'
```

If the VPS is lost, follow "On a new machine" above and use the same variables in
`.env`. If the bucket has a newer database than your PC, get it before copying
everything to the VPS:

```sh
rclone copy my-bucket:my-cantus-music/backups cantus-backup/backups
```

Restoring a backup looks for music in the bucket as well.

**To stop using the bucket**, or to go back to a version of Cantus without this
feature, stop the server and copy the bucket's `music` and `small` folders into
`/srv/cantus`. Then run `chown -R 10001:10001 /srv/cantus`, remove the variables
and start again. Without the files, the server refuses to start.

## Behind nginx

If nginx already runs on the VPS for other sites, it can take Caddy's place. The
server and the web app are then in one container, which only nginx can reach.
The [short version](../README.md#install) does this with a script, `setup.sh`,
from a clone in any folder. Commands in this guide for `/opt/cantus` then belong in
its `cantus-server/deploy`. To do it by hand, follow the steps
above with these differences:

**Step 2:** also install nginx 1.25.1 or newer (Debian 13 has it) and Certbot:

```sh
apt install -y nginx certbot python3-certbot-nginx
```

**Step 3**, and every update, on the **PC**. There is no web app to copy on its own:

```sh
docker build -t cantus-server --target full --build-context web-source=cantus-web cantus-server
docker save cantus-server | gzip | ssh root@VPS docker load
rsync -av cantus-server/deploy/ root@VPS:/opt/cantus/ --exclude .env
```

For the monthly update, add `--pull --no-cache` to the first command.

**Step 4:** in `.env`, remove the `#` before `COMPOSE_FILE=compose.nginx.yaml`.
All `docker compose` commands in this guide then use that file. If something else
uses port 9097, choose another one with `CANTUS_PORT`, and change it in the nginx
file too. After starting Cantus, set up nginx:

```sh
sed 's/music.example/YOUR.DOMAIN/' /opt/cantus/nginx.conf > /etc/nginx/conf.d/cantus.conf
nginx -t && systemctl reload nginx
certbot --nginx --redirect -d YOUR.DOMAIN
```

Certbot adds HTTPS to that file and renews the certificate by itself. Do not
create your account before it is done: until then, passwords travel unprotected.

**If Caddy ran here before**, run `docker compose down` in `/opt/cantus` before
changing `.env`, because both need ports 80 and 443. The data stays.

If nginx runs in a container too, it cannot use `127.0.0.1`. Put both containers
in one Docker network and use `http://server:9097` in the nginx file.

### Rocky Linux

On Rocky Linux and its relatives, do this before setting up nginx. SELinux keeps nginx
from reaching Cantus otherwise, and Certbot comes from EPEL:

```sh
dnf install -y nginx epel-release && dnf install -y certbot python3-certbot-nginx
systemctl enable --now nginx
setsebool -P httpd_can_network_connect 1
firewall-cmd --permanent --add-service=http --add-service=https && firewall-cmd --reload
systemctl enable --now certbot-renew.timer
```

### Another port

If something else uses port 9097, `setup.sh` asks for another one. To change it later:

| Where | Default | Example for port 9000 |
|---|---|---|
| `cantus-server/deploy/.env` | `#CANTUS_PORT=9097` | `CANTUS_PORT=9000` |
| `/etc/nginx/conf.d/cantus.conf` | `proxy_pass http://127.0.0.1:9097;` | `proxy_pass http://127.0.0.1:9000;` |

Then run `docker compose up -d --no-build` in `cantus-server/deploy` and
`systemctl reload nginx`. Leave `CANTUS_LISTEN` alone: that is the port inside the
container. Do not open this port in the firewall: only 80 and 443 have to be reachable.

### If the image cannot be downloaded

`setup.sh` then builds it, which needs a few GB of memory, for example on an ARM VPS. For a
smaller one, build and copy the image on your **PC** as in step 3 above. For ARM, add
`--platform linux/arm64` to the first command. Then run
`cantus-server/deploy/setup.sh --no-build` on the VPS.

## Web app on another host

The web app can also be on a static host such as Cloudflare Pages. Give the
server its own domain, for example `api.music.example`, leave `CANTUS_WEB_PATH`
empty and set `CANTUS_CORS_ORIGINS` to the web app's address. People then enter
the server's address once, or use an invite link, which contains it.

## Images from GitHub

After each push to `main` in either repository, GitHub tests it, builds the image, and
publishes it as `ghcr.io/alexmealey/cantus`. Its tag names the commits of both
repositories. This needs some settings on GitHub, once:

1. Merge to `main` in `cantus-server`, and wait until its CI is done. That creates the
   package `cantus`, under Packages in your profile.
2. In the package's settings, make it **public**. Otherwise the VPS cannot download it.
3. There, under **Manage Actions access**, add `cantus-web` with the role **Write**.
   Before that, its CI cannot publish an image. Run it again if it failed.

GitHub turns off the monthly build in a repository without commits for 60 days. The
Actions page has a button to turn it on again.

For a fork, set `CANTUS_IMAGE=ghcr.io/YOUR-NAME/cantus` when running `update.sh`, and
change the owner in the CI of `cantus-web`.

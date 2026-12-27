#!/usr/bin/env bash
# Asks where the music goes, writes .env, and starts Cantus in one container.
# Run it again to change the storage: it keeps everything else in .env.
#
#   deploy/setup.sh              builds the image from this folder and ../cantus-web
#   deploy/setup.sh --no-build   uses an image that is here already
set -euo pipefail

build=(--build)
case "${1:-}" in
	'') ;;
	--no-build) build=(--no-build) ;;
	*) echo "Usage: $0 [--no-build]" >&2; exit 2 ;;
esac

cd "$(dirname "${BASH_SOURCE[0]}")"
fail() { echo "$*" >&2; exit 1; }
as_root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }

docker compose version >/dev/null 2>&1 || fail 'Install Docker with its Compose plugin first: https://docs.docker.com/engine/install/'
docker info >/dev/null 2>&1 || fail 'Docker does not answer. Is it running, and may you use it? Otherwise run this as root.'
if [ "${build[0]}" = --build ]; then
	[ -f ../Cargo.toml ] || fail 'The source code is not here. Clone cantus-server, or use --no-build.'
	[ -f ../../cantus-web/package.json ] || fail 'Clone cantus-web next to cantus-server first.'
fi

# The value of a variable in .env, without its quotes
saved() {
	[ -f .env ] || return 0
	local value
	value=$(sed -n "s/^$1=//p" .env | tail -n 1)
	case "$value" in
		\'*\') value=${value#\'}; value=${value%\'} ;;
		\"*\") value=${value#\"}; value=${value%\"} ;;
	esac
	printf '%s' "$value"
}

# ask <variable> <question> <default>
ask() {
	local answer
	read -rp "$2${3:+ [$3]}: " answer || fail 'Nothing was changed.'
	printf -v "$1" '%s' "${answer:-$3}"
}

# The same without showing the answer. An earlier one stays if someone presses Enter.
ask_secret() {
	local answer
	read -rsp "$2${3:+ [Enter keeps the current one]}: " answer || fail 'Nothing was changed.'
	echo
	printf -v "$1" '%s' "${answer:-$3}"
}

# Asks the bucket for a list of files. The key goes through a pipe, because
# everyone on this machine can see a program's arguments.
check_bucket() {
	local status
	status=$(printf 'user = "%s:%s"\n' "$access_key" "$secret_key" | curl --config - --silent --max-time 20 \
		--output /dev/null --write-out '%{http_code}' --aws-sigv4 "aws:amz:$region:s3" \
		"$endpoint/$bucket?list-type=2&max-keys=1") || true
	case "$status" in
		200) echo 'The bucket answers.'; return 0 ;;
		000 | '') echo "Cannot reach $endpoint. Check the endpoint." ;;
		403 | 401) echo 'The bucket refuses this key. Check the key, its secret, and that it may use this bucket.' ;;
		404) echo 'There is no such bucket at this endpoint.' ;;
		*) echo "The bucket answered with error $status." ;;
	esac
	return 1
}

storage='' sure='' again='' # Set by `ask`
endpoint=$(saved CANTUS_S3_ENDPOINT)
region=$(saved CANTUS_S3_REGION)
bucket=$(saved CANTUS_S3_BUCKET)
access_key=$(saved CANTUS_S3_ACCESS_KEY)
secret_key=$(saved CANTUS_S3_SECRET_KEY)
had_bucket=$bucket

echo 'Where should Cantus keep the music?'
echo '  1) Backblaze B2'
echo '  2) Another bucket with an S3-compatible interface'
echo '  3) On this machine'
while :; do
	ask storage 'Storage' 1
	case "$storage" in 1 | 2 | 3) break ;; esac
	echo 'Enter 1, 2 or 3.'
done

if [ "$storage" = 3 ]; then
	if [ -n "$had_bucket" ]; then
		echo "Songs that moved to the bucket \"$had_bucket\" have to be copied back first. See"
		echo '"To stop using the bucket" in deploy/README.md.'
		ask sure 'Are they all here (yes/no)' no
		[ "$sure" = yes ] || fail 'Nothing was changed.'
	fi
	endpoint='' region='' bucket='' access_key='' secret_key=''
else
	while :; do
		ask bucket 'Bucket name' "$bucket"
		if [ "$storage" = 1 ]; then
			case "$endpoint" in *.backblazeb2.com) ;; *) endpoint='' ;; esac
			ask endpoint 'Endpoint, from the page of the bucket (such as s3.eu-central-003.backblazeb2.com)' "${endpoint#https://}"
		else
			ask endpoint 'Endpoint' "$endpoint"
		fi
		case "$endpoint" in http://* | https://*) ;; *) endpoint=https://$endpoint ;; esac
		endpoint=${endpoint%/}
		if [ "$storage" = 1 ]; then
			if [[ ! $endpoint =~ ^https://s3\.([a-z0-9-]+)\.backblazeb2\.com$ ]]; then
				echo 'An endpoint of Backblaze looks like s3.eu-central-003.backblazeb2.com.'
				endpoint=''
				continue
			fi
			region=${BASH_REMATCH[1]}
			ask access_key 'keyID' "$access_key"
			ask_secret secret_key 'applicationKey (stays hidden)' "$secret_key"
		else
			ask region 'Region (for Cloudflare R2: auto)' "$region"
			ask access_key 'Access key' "$access_key"
			ask_secret secret_key 'Secret key (stays hidden)' "$secret_key"
		fi
		if [ -z "$bucket" ] || [ -z "$region" ] || [ -z "$access_key" ] || [ -z "$secret_key" ]; then
			echo 'All of these are needed.'
			continue
		fi
		if [[ "$endpoint$region$bucket$access_key$secret_key" =~ [[:space:]\'\"\\] ]]; then
			echo 'None of these can contain spaces, quotes or backslashes. Was something else copied too?'
			continue
		fi
		check_bucket && break
		ask again 'Enter them again (yes/no)' yes
		[ "$again" = yes ] || break
	done
fi

# Where the database and covers are. Only asked at first, because changing it later
# would look like losing everything.
data=$(saved CANTUS_DATA_PATH)
if [ ! -f .env ]; then
	while :; do
		ask data 'Folder for the database, the covers, and the music that stays here' /srv/cantus
		if [[ $data != /?* || $data =~ [[:space:]:\'\"\\] ]]; then
			echo 'Enter a path that starts with / and has no spaces, colons or quotes.'
		elif [ -e "$data" ] && [ ! -d "$data" ]; then
			echo 'That is a file.'
		elif [ -d "$data" ] && [ "$(stat -c %u "$data")" != 10001 ] && [ -n "$(ls -A "$data" 2>&1)" ]; then
			echo 'That folder has something else in it. Choose a new or empty one.'
		else
			break
		fi
	done
fi

# Writes .env anew in one step. It holds keys, so only its owner may read it.
umask 077
new=$(mktemp .env.XXXXXX)
trap 'rm -f "$new"' EXIT
if [ -f .env ]; then cp .env "$new"; else cp .env.example "$new"; fi
chmod 600 "$new"

# Replaces a variable where it is, also if it is commented out.
put() {
	local name=$1 value=$2 line found='' text=''
	while IFS= read -r line || [ -n "$line" ]; do
		if [[ $line == "$name="* || $line == "#$name="* ]]; then
			[ -z "$found" ] || continue
			found=1
			line="$name='$value'"
			[ -n "$value" ] || line="#$name="
		fi
		text+=$line$'\n'
	done <"$new"
	[ -n "$found" ] || [ -z "$value" ] || text+="$name='$value'"$'\n'
	printf '%s' "$text" >"$new"
}
# Someone who started with Caddy keeps it.
if [ ! -f .env ]; then
	put COMPOSE_FILE compose.nginx.yaml
	put CANTUS_DATA_PATH "$data"
fi
put CANTUS_S3_ENDPOINT "$endpoint"
put CANTUS_S3_REGION "$region"
put CANTUS_S3_BUCKET "$bucket"
put CANTUS_S3_ACCESS_KEY "$access_key"
put CANTUS_S3_SECRET_KEY "$secret_key"
mv "$new" .env
echo 'Saved in deploy/.env.'

# The container runs as this user.
if [[ $data == /* ]] && { [ ! -d "$data" ] || [ "$(stat -c %u "$data")" != 10001 ]; }; then
	echo "Preparing $data."
	as_root mkdir -p "$data"
	as_root chown 10001:10001 "$data"
fi

if ! docker compose up -d --wait "${build[@]}"; then
	docker compose logs --tail 20 server >&2 || true
	fail 'Cantus did not start.'
fi

echo
if [ "$(saved COMPOSE_FILE)" != compose.nginx.yaml ]; then
	echo "Cantus runs at https://$(saved CANTUS_DOMAIN)."
	exit
fi
port=$(saved CANTUS_PORT)
port=${port:-9090}
echo "Cantus runs on 127.0.0.1:$port, for this machine only."
echo 'If nginx is not in front of it yet, that is next: see README.md.'
# The log still has the token after someone used it.
about=$(curl --silent --max-time 5 "http://127.0.0.1:$port/api/v1/server") || true
if [[ $about == *'"setup_required":false'* ]]; then
	exit
fi
token=$(docker compose logs --no-log-prefix server | sed -n 's/.*setup token \([0-9a-f]*\).*/\1/p' | tail -n 1)
if [ -n "$token" ]; then
	echo "Setup token for your account: $token"
fi

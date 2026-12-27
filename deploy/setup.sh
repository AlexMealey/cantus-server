#!/usr/bin/env bash
# Asks where the music goes, writes .env, and starts Cantus in one container.
# Run it again to change the storage: it keeps everything else in .env.
#
#   deploy/setup.sh              downloads the image, or builds it if that is not possible
#   deploy/setup.sh --build      builds the image from this folder and ../cantus-web
#   deploy/setup.sh --no-build   uses an image that is here already
set -euo pipefail

image=download
case "${1:-}" in
	'') ;;
	--build) image=build ;;
	--no-build) image=here ;;
	*) echo "Usage: $0 [--build | --no-build]" >&2; exit 2 ;;
esac

cd "$(dirname "${BASH_SOURCE[0]}")"
fail() { echo "$*" >&2; exit 1; }
as_root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }

docker compose version >/dev/null 2>&1 || fail 'Install Docker with its Compose plugin first: https://docs.docker.com/engine/install/'
docker info >/dev/null 2>&1 || fail 'Docker does not answer. Is it running, and may you use it? Otherwise run this as root.'
if [ "$image" != here ]; then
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

# Runs curl with the key, which goes through a pipe because everyone on this machine
# can see a program's arguments. The reply is in $reply, and its status in $status.
with_key() {
	reply=$(printf 'user = "%s:%s"\n' "$access_key" "$secret_key" |
		curl --config - --silent --max-time 20 --write-out '\n%{http_code}' "$@") || true
	status=${reply##*$'\n'}
	reply=${reply%$'\n'*}
}

# Asks Backblaze what the key is for, and finds the endpoint and bucket that way.
check_backblaze() {
	local flat allowed
	with_key https://api.backblazeb2.com/b2api/v4/b2_authorize_account
	case "$status" in
		200) ;;
		401)
			echo 'Backblaze does not know this pair of keyID and applicationKey.'
			echo 'The keyID is a long number, not the name of the key. The applicationKey is only shown'
			echo 'once, right after creating it. If you did not copy it then, create a new key.'
			return 1
			;;
		000 | '') echo 'Cannot reach api.backblazeb2.com.'; return 1 ;;
		*) echo "Backblaze answered with error $status: $reply"; return 1 ;;
	esac
	if [[ $access_key =~ ^[0-9a-f]{12}$ ]]; then
		echo 'This is the master key, which does not work here. Create an application key for the bucket.'
		return 1
	fi
	flat=$(printf '%s' "$reply" | tr -d ' \t\r\n')
	if [[ ! $flat =~ \"s3ApiUrl\":\"(https://s3\.([a-z0-9-]+)\.backblazeb2\.com)\" ]]; then
		echo 'Backblaze did not say which endpoint to use.'
		return 1
	fi
	endpoint=${BASH_REMATCH[1]}
	region=${BASH_REMATCH[2]}
	for allowed in listFiles readFiles writeFiles deleteFiles; do
		if [[ $flat != *"\"$allowed\""* ]]; then
			echo "The key lacks the permission $allowed. Create one with read and write access."
			return 1
		fi
	done
	allowed=''
	if [[ $flat =~ \"buckets\":\[([^]]*)\] ]]; then
		allowed=$(printf '%s' "${BASH_REMATCH[1]}" | grep -o '"name":"[^"]*"' | cut -d '"' -f 4) || true
	fi
	if [ -n "$allowed" ] && [ "$(printf '%s\n' "$allowed" | wc -l)" = 1 ]; then
		bucket=$allowed
	else
		ask bucket 'Bucket name' "$bucket"
		if [ -n "$allowed" ] && [[ $'\n'$allowed$'\n' != *$'\n'"$bucket"$'\n'* ]]; then
			echo "The key is not for this bucket, but for: ${allowed//$'\n'/, }"
			return 1
		fi
	fi
	echo "Backblaze accepts the key. Bucket: $bucket, endpoint: $endpoint"
}

# Asks another provider's bucket for a list of files.
check_bucket() {
	local version
	version=$(curl --version | sed -n '1s/^curl \([0-9]*\)\.\([0-9]*\).*/\1 \2/p')
	# Older ones do not sign the request correctly.
	if [ "$((${version% *} * 1000 + ${version#* }))" -lt 7088 ]; then
		echo 'curl is too old here to try the key. If songs do not move, look at the log of the server.'
		return 0
	fi
	# The hash of nothing, which is what this request sends
	with_key --aws-sigv4 "aws:amz:$region:s3" "$endpoint/$bucket?list-type=2&max-keys=1" \
		--header 'x-amz-content-sha256: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'
	case "$status" in
		200) echo 'The bucket answers.'; return 0 ;;
		000 | '') echo "Cannot reach $endpoint. Check the endpoint." ;;
		401 | 403) echo 'The bucket refuses this key.' ;;
		404) echo 'There is no such bucket at this endpoint.' ;;
		*) echo "The bucket answered with error $status." ;;
	esac
	if [[ $reply =~ \<Message\>([^\<]*) ]]; then echo "It says: ${BASH_REMATCH[1]}"; fi
	return 1
}

storage='' sure='' again='' status='' reply=''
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
	command -v curl >/dev/null || fail 'Install curl first.'
	while :; do
		if [ "$storage" = 1 ]; then
			ask access_key 'keyID' "$access_key"
			ask_secret secret_key 'applicationKey (stays hidden)' "$secret_key"
		else
			ask bucket 'Bucket name' "$bucket"
			ask endpoint 'Endpoint' "$endpoint"
			case "$endpoint" in http://* | https://*) ;; *) endpoint=https://$endpoint ;; esac
			endpoint=${endpoint%/}
			ask region 'Region (for Cloudflare R2: auto)' "$region"
			ask access_key 'Access key' "$access_key"
			ask_secret secret_key 'Secret key (stays hidden)' "$secret_key"
		fi
		if [[ "$endpoint$region$bucket$access_key$secret_key" =~ [[:space:]\'\"\\] ]]; then
			echo 'None of these can contain spaces, quotes or backslashes. Was something else copied too?'
		elif [ -z "$access_key" ] || [ -z "$secret_key" ]; then
			echo 'Both parts of the key are needed.'
		elif [ "$storage" = 1 ]; then
			check_backblaze && [ -n "$bucket" ] && break
		elif [ -z "$bucket" ] || [ -z "$region" ]; then
			echo 'The bucket name and region are needed.'
		elif check_bucket; then
			break
		else
			ask again 'Enter them again (yes/no)' yes
			[ "$again" = yes ] || break
		fi
		echo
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

# Whether something answers at a port of this machine
in_use() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

port=$(saved CANTUS_PORT)
port=${port:-9097}
old_port=$port
# With Caddy, the port is not used on this machine. If Cantus runs, it uses it itself.
if { [ ! -f .env ] || [[ $(saved COMPOSE_FILE) == *nginx* ]]; } &&
	[ -z "$(docker compose ps --quiet --status running --status restarting 2>/dev/null)" ]; then
	while in_use "$port"; do
		echo "Something else uses port $port."
		ask port 'Port for Cantus' 9191
		[[ $port =~ ^[1-9][0-9]{1,4}$ ]] && [ "$port" -le 65535 ] || { echo 'That is not a port.'; port=9097; }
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
[ "$port" = "$old_port" ] || put CANTUS_PORT "$port"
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

build=(--no-build)
if [ "$image" = build ]; then
	build=(--build)
elif [ "$image" = download ] && [ "$(saved COMPOSE_FILE)" != compose.nginx.yaml ]; then
	# The image that GitHub builds is not meant for use with Caddy.
	build=(--build)
elif [ "$image" = download ] && ! ./update.sh --image-only; then
	echo 'Building it here instead. The first time takes several minutes.'
	build=(--build)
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
echo "Cantus runs on 127.0.0.1:$port, for this machine only."
echo 'If nginx is not in front of it yet, that is next: see README.md.'
[ "$port" = 9097 ] || echo "Use $port instead of 9097 there."
# The log still has the token after someone used it.
about=$(curl --silent --max-time 5 "http://127.0.0.1:$port/api/v1/server") || true
if [[ $about == *'"setup_required":false'* ]]; then
	exit
fi
token=$(docker compose logs --no-log-prefix server | sed -n 's/.*setup token \([0-9a-f]*\).*/\1/p' | tail -n 1)
if [ -n "$token" ]; then
	echo "Setup token for your account: $token"
fi

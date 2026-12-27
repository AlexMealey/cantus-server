#!/usr/bin/env bash
# Updates Cantus: gets the newest commits of cantus-server and cantus-web, downloads the
# image that GitHub built from them, and restarts the container. If the new version does
# not start, it returns to the old one where that is safe.
#
#   deploy/update.sh                downloads the image
#   deploy/update.sh --build        builds it here instead, which takes minutes
#   deploy/update.sh --image-only   only gets the image for the commits that are here
set -euo pipefail

mode=download
case "${1:-}" in
	'') ;;
	--build) mode=build ;;
	--image-only) mode=image ;;
	*) echo "Usage: $0 [--build | --image-only]" >&2; exit 2 ;;
esac

cd "$(dirname "${BASH_SOURCE[0]}")"
fail() { echo "$*" >&2; exit 1; }

# Where GitHub puts the images
registry=${CANTUS_IMAGE:-ghcr.io/alexmealey/cantus}
server=..
web=../../cantus-web

docker info >/dev/null 2>&1 || fail 'Docker does not answer. Is it running, and may you use it? Otherwise run this as root.'
git -C "$server" rev-parse HEAD >/dev/null || fail 'This is not a clone of cantus-server.'
git -C "$web" rev-parse HEAD >/dev/null || fail 'Clone cantus-web next to cantus-server first.'

if [ "$mode" != image ]; then
	[ -f .env ] || fail 'Cantus is not set up here yet. Run setup.sh first.'
	grep -Eq "^COMPOSE_FILE=[\"']?compose\.nginx\.yaml" .env ||
		fail 'This script is for Cantus behind nginx. With Caddy, see "Updating" in deploy/README.md.'
	if [ -z "${CANTUS_UPDATE_STARTED:-}" ]; then
		echo 'Getting the newest commits.'
		git -C "$server" pull --quiet --ff-only || fail 'Cannot update cantus-server. Nothing was changed.'
		git -C "$web" pull --quiet --ff-only || fail 'Cannot update cantus-web. Cantus still runs the old version.'
		# The pull may have replaced this script, so the new one continues.
		CANTUS_UPDATE_STARTED=$(date +%s) exec ./update.sh "$@"
	fi
fi

commit() { git -C "$1" rev-parse HEAD | cut -c 1-12; }
changed_here() { [ -n "$(git -C "$1" status --porcelain --untracked-files=no)" ]; }
image_id() { docker image inspect --format '{{.Id}}' "$1" 2>/dev/null || true; }
revision_of() { docker image inspect --format '{{index .Config.Labels "cantus.revision"}}' "$1" 2>/dev/null || true; }

revision=$(commit "$server")-$(commit "$web")
edited=''
if changed_here "$server" || changed_here "$web"; then edited=1; fi

download() {
	local answer waited=0 patience=900
	if [ -n "$edited" ]; then
		echo 'Files were changed here, and the image from GitHub would not have these changes.' >&2
		return 1
	fi
	case "$(uname -m)" in
		x86_64 | amd64) ;;
		*) echo 'GitHub only builds the image for x86-64 processors.' >&2; return 1 ;;
	esac
	# Only main is built by itself.
	if [ "$mode" = image ] ||
		[ "$(git -C "$server" branch --show-current)" != main ] ||
		[ "$(git -C "$web" branch --show-current)" != main ]; then
		patience=0
	fi
	echo "Downloading $registry:$revision."
	until answer=$(docker pull --quiet "$registry:$revision" 2>&1); do
		case "$answer" in
			*'not found'* | *'manifest unknown'*) ;;
			*) echo "$answer" >&2; return 1 ;;
		esac
		if [ "$waited" -ge "$patience" ]; then
			echo 'GitHub has no image for these commits. Look at the Actions of both repositories.' >&2
			return 1
		fi
		[ "$waited" != 0 ] || echo 'GitHub has not finished building it. Waiting for up to 15 minutes. Ctrl+C stops this, and Cantus keeps running.'
		sleep 15
		waited=$((waited + 15))
	done
	docker tag "$registry:$revision" cantus-server
	# Only the name goes. The image stays as cantus-server.
	docker image rm "$registry:$revision" >/dev/null
}

if [ "$mode" = image ]; then
	if [ -z "$edited" ] && [ "$(revision_of cantus-server)" = "$revision" ]; then
		echo 'The image for these commits is here already.'
		exit
	fi
	download || exit 1
	exit
fi

# Without a name, Docker could remove the image of the running version.
container=$(docker compose ps --quiet server)
running='' healthy=''
if [ -n "$container" ]; then
	[ "$(docker inspect --format '{{.State.Health.Status}}' "$container")" != healthy ] || healthy=1
	running=$(docker inspect --format '{{.Image}}' "$container")
	docker tag "$running" cantus-server:running
	trap 'docker image rm cantus-server:running >/dev/null 2>&1 || true' EXIT
fi

if [ "$mode" = build ]; then
	# With changes that are in no commit, the image must not claim to be this one.
	CANTUS_REVISION=${edited:+unknown}
	export CANTUS_REVISION=${CANTUS_REVISION:-$revision}
	docker compose build server || fail 'Cannot build it. Cantus still runs the old version.'
else
	download || fail 'Cantus still runs the old version. To build the new one here, run update.sh --build.'
fi

if [ -n "$healthy" ] && [ "$(image_id cantus-server)" = "$running" ]; then
	echo 'Cantus is up to date.'
	exit
fi

# Whether the old version can still use the database after the new one ran
same_database() {
	local old
	old=$(revision_of cantus-server:previous)
	[[ $old =~ ^[0-9a-f]{12}- ]] && [ -z "$edited" ] &&
		git -C "$server" diff --quiet "${old%%-*}" HEAD -- migrations 2>/dev/null
}

older=$(image_id cantus-server:previous)
# After an update that failed, the one before it is still the last that worked.
[ -z "$healthy" ] || docker tag "$running" cantus-server:previous

start() { docker compose up -d --no-build --wait --wait-timeout 180; }

echo 'Starting the new version.'
if ! start; then
	docker compose logs --tail 30 server >&2 || true
	[ -n "$(image_id cantus-server:previous)" ] || fail 'Cantus did not start.'
	if same_database; then
		echo 'The new version did not start. Returning to the old one.' >&2
		docker tag cantus-server:previous cantus-server
		start || fail 'The old version does not start either.'
		fail 'Cantus runs the old version again.'
	fi
	fail 'The new version did not start. It may have changed the database, so this script does not
return to the old version by itself. See "Going back to the old version" in deploy/README.md.'
fi

# The version before the previous one is no longer needed, unless it has another name.
if [ -n "$older" ] && [ "$(docker image inspect --format '{{len .RepoTags}}' "$older" 2>/dev/null)" = 0 ]; then
	docker image rm "$older" >/dev/null 2>&1 || true
fi
echo "Cantus was updated in $(($(date +%s) - CANTUS_UPDATE_STARTED)) seconds."

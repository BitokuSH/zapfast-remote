#!/usr/bin/env bash
# Starts the zapfast-server image the way contrib/server/compose.yaml does
# (an ordinary user, a read-only system, no capabilities), pairs, stops it,
# and checks it stopped cleanly. No account is linked and nothing is sent to
# WhatsApp.
#
# Usage: packaging/test-server-image.sh <image>
set -euo pipefail

image=${1:?Supply the image}
repo=$(dirname -- "$(dirname -- "$(realpath -- "${BASH_SOURCE[0]}")")")
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)
name="zapfast-server-test-$$"

cleanup() {
  docker rm --force --volumes "$name" >/dev/null 2>&1 || true
  docker volume rm "$name-data" "$name-keys" >/dev/null 2>&1 || true
}
trap cleanup EXIT

fail() {
  echo "$1" >&2
  docker logs "$name" >&2 || true
  exit 1
}

said=$(docker run --rm "$image" version)
echo "${said%%$'\n'*}"
if [[ "$said" != "zapfast-server $version ("* ]]; then
  echo "expected version $version" >&2
  exit 1
fi

docker run --detach --name "$name" --init --read-only --cap-drop ALL \
  --security-opt no-new-privileges:true --ulimit core=0 \
  --tmpfs /tmp:mode=1777,size=64m \
  --volume "$name-data:/data" --volume "$name-keys:/run/zapfast" "$image" >/dev/null
ready=
for _ in $(seq 60); do
  # /proc/net/tcp lists the port, 47130, in hexadecimal; 0A is listening.
  if docker exec "$name" grep -q ':B81A 00000000:0000 0A' /proc/net/tcp; then
    ready=1
    break
  fi
  sleep 0.5
done
[[ -n "$ready" ]] || fail "nothing listens on port 47130"

# The secret itself stays out of the log.
[[ "$(docker exec "$name" zapfast-server pair --address 127.0.0.1)" == *zapfast-remote:1:* ]] ||
  fail "no pairing secret"
docker exec "$name" zapfast-server status >/dev/null || fail "no status"

docker stop --time 30 "$name" >/dev/null
[[ "$(docker inspect --format '{{.State.ExitCode}}' "$name")" == 0 ]] ||
  fail "the server did not stop cleanly"
echo "the image starts, pairs and stops"

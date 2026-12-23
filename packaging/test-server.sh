#!/usr/bin/env bash
# Checks a static zapfast-server binary the way a release ships it: that it
# needs no library of the system, says the right version, starts on an empty
# folder, lets a desktop be paired, and stops on a signal. No account is
# linked and nothing is sent to WhatsApp.
#
# Usage: packaging/test-server.sh <binary> [emulator]
#   emulator  runs a binary of another processor, such as qemu-aarch64-static
set -euo pipefail

binary=$(realpath -- "$1")
emulator=${2:-}
repo=$(dirname -- "$(dirname -- "$(realpath -- "${BASH_SOURCE[0]}")")")
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)
port=47931
work=$(mktemp -d)
server=

cleanup() {
  [[ -z "$server" ]] || kill -KILL "$server" 2>/dev/null || true
  rm -rf -- "$work"
}
trap cleanup EXIT

fail() {
  echo "$1" >&2
  [[ ! -s "$work/log" ]] || cat "$work/log" >&2
  exit 1
}

run() {
  env -i ZAPFAST_DATA_DIR="$work/data" ZAPFAST_KEY_FILE="$work/keys/archive-keys" \
    ${emulator:+"$emulator"} "$binary" "$@"
}

file -- "$binary"
headers=$(readelf -ldW -- "$binary")
[[ "$headers" != *INTERP* ]] || fail "the binary asks for a dynamic loader"
[[ "$headers" != *NEEDED* ]] || fail "the binary needs shared libraries"

said=$(run)
echo "${said%%$'\n'*}"
[[ "$said" == "zapfast-server $version ("* ]] || fail "expected version $version"

mkdir -m 700 "$work/data" "$work/keys"
# Not through run(): the process to signal is the server's own.
env -i ZAPFAST_DATA_DIR="$work/data" ZAPFAST_KEY_FILE="$work/keys/archive-keys" \
  ${emulator:+"$emulator"} "$binary" run --listen "127.0.0.1:$port" >"$work/log" 2>&1 &
server=$!
for _ in $(seq 60); do
  (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && break
  kill -0 "$server" 2>/dev/null || fail "the server stopped while starting"
  sleep 0.5
done
(exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null || fail "nothing listens on port $port"

# The secret itself stays out of the log.
[[ "$(run pair --address "127.0.0.1:$port")" == *zapfast-remote:1:* ]] || fail "no pairing secret"
run status >/dev/null || fail "no status"
run devices >/dev/null || fail "no device list"

kill -TERM "$server"
wait "$server" || fail "the server did not stop cleanly"
server=
echo "starts, pairs and stops"

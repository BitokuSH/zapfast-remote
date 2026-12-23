#!/usr/bin/env bash
# Fails when a desktop build with remote mode can still update itself: it
# would do so to upstream's releases, which have no remote mode
# (src/updates.rs). A build without an updater does not hold the address the
# updater asks.
#
# Usage: packaging/test-no-updater.sh <executable>
set -euo pipefail

if ! grep -qa 'This build does not update itself' -- "$1"; then
  echo "$1 is not a build with remote mode" >&2
  exit 1
fi
if grep -qa 'api\.github\.com' -- "$1"; then
  echo "$1 holds the updater" >&2
  exit 1
fi
echo "no updater in $1"

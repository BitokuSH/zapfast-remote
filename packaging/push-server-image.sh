#!/usr/bin/env bash
# Pushes the saved zapfast-server images of both processors, and one tag that
# names them both. Used by .github/workflows/remote-release.yml.
#
# Usage: packaging/push-server-image.sh <image> <tag> <folder>
#   folder  holds image-x86_64.tar.gz and image-aarch64.tar.gz, each a
#           `docker save` of zapfast-server:<processor>
set -euo pipefail

image=$1
tag=$2
folder=$3

tags=()
for arch in x86_64 aarch64; do
  docker load --input "$folder/image-$arch.tar.gz"
  docker tag "zapfast-server:$arch" "$image:$tag-$arch"
  docker push "$image:$tag-$arch"
  tags+=("$image:$tag-$arch")
done
docker buildx imagetools create --tag "$image:$tag" "${tags[@]}"

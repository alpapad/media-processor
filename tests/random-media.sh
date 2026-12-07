#!/usr/bin/env bash
# Random media for tests/soak.py:  tests/random-media.sh <folder> [videos] [images] [seed]
# Uses Alpine's full FFmpeg (HEVC, VP8/VP9, AV1, Opus, ...) and ImageMagick, not the service's build.
set -euo pipefail
D=$(realpath -m "${1:?folder}"); mkdir -p "$D"
HERE=$(cd "$(dirname "$0")" && pwd)
docker run --rm -v "$D":/out -v "$HERE/random_media.py":/random_media.py:ro alpine:3.24 sh -ec "
apk add -q ffmpeg imagemagick imagemagick-heic imagemagick-jpeg imagemagick-webp libheif-x265 exiftool python3 >/dev/null
python3 -I /random_media.py /out ${2:-60} ${3:-80} ${4:-42}
chown -R $(id -u):$(id -g) /out"

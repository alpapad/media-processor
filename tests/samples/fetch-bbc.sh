#!/bin/sh
# BBC exoplayer-testing-samples (MIT): DASH streams joined into one MP4 per representation, plus two files with
# video and audio together. Needs git, python3 and the mmp-cstack image (ffmpeg, for the -c copy joins).
#   tests/samples/fetch-bbc.sh <media folder>
set -eu
MEDIA=$(realpath "${1:?media folder}")
HERE=$(cd "$(dirname "$0")" && pwd)
SRC="$MEDIA/../src/bbc"
[ -d "$SRC" ] || git clone -q --depth 1 https://github.com/bbc/exoplayer-testing-samples.git "$SRC"
python3 -I "$HERE/dash_join.py" "$SRC/app/src/androidTest/assets/streams/files" "$MEDIA/bbc"
B="$MEDIA/bbc"
docker run --rm --user "$(id -u):$(id -g)" -v "$B:$B" mmp-cstack sh -c "
  /opt/static/bin/ffmpeg -v error -y -i $B/bigbuckbunny-video-1604000.mp4 -i $B/bigbuckbunny-audio_eng-96000.mp4 \
    -map 0:v -map 1:a -c copy $B/bigbuckbunny-1604k-av.mp4 &&
  /opt/static/bin/ffmpeg -v error -y -i $B/redGreenVideo-pv2-86000.mp4 -i $B/redGreenVideo-pa1-32000.mp4 \
    -map 0:v -map 1:a -c copy $B/redGreenVideo-av.mp4"
# audio-only representations: .m4a, so manifest.py gives them the audio type
for f in "$B"/audio50hz-*.mp4 "$B"/bigbuckbunny-audio_eng-96000.mp4 "$B"/redGreenVideo-pa1-32000.mp4; do
  [ -e "$f" ] && mv "$f" "${f%.mp4}.m4a"
done
echo "done: $B"

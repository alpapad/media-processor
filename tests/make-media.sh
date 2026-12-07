#!/usr/bin/env bash
# Makes the test media of tests/e2e.sh in <folder>, with the FFmpeg of the cstack stage and Alpine's ImageMagick.
#   docker build --target cstack -t mmp-cstack . && tests/make-media.sh <folder>
set -euo pipefail
D=$(realpath "${1:?folder}")
mkdir -p "$D"
docker run --rm -v "$D":/d -w /d mmp-cstack sh -ec '
F="/opt/static/bin/ffmpeg -hide_banner -loglevel error -y"
$F -f lavfi -i testsrc2=size=1280x720:rate=30:duration=3 -f lavfi -i sine=frequency=440:duration=3:sample_rate=48000 -ac 2 -c:v libx264 -preset veryfast -pix_fmt yuv420p -c:a aac base.mp4
$F -display_rotation:v:0 90 -i base.mp4 -c copy rot90.mov
$F -i base.mp4 -f lavfi -i sine=frequency=880:duration=3:sample_rate=48000 -map 0:v -map 0:a -map 1:a -c:v copy -c:a:0 copy -c:a:1 ac3 two_audio.mp4
$F -f lavfi -i testsrc2=size=1280x720:rate=30:duration=2 -c:v libx264 -preset veryfast -pix_fmt yuv420p10le -bsf:v h264_metadata=colour_primaries=9:transfer_characteristics=18:matrix_coefficients=9 hlg.mp4
$F -f lavfi -i testsrc2=size=640x480:rate=25:duration=2 -f lavfi -i sine=duration=2 -c:v wmv2 -c:a wmav2 old.wmv
$F -f lavfi -i testsrc2=size=640x480:rate=25:duration=2 -f lavfi -i sine=duration=2 -c:v mpeg4 -c:a pcm_s16le old.avi
$F -f lavfi -i "color=c=red@0.5:size=400x200,format=rgba" -frames:v 1 overlay.png
$F -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 anim.gif
# AAC with a broken program config element: ffprobe prints decode_pce errors before its JSON (core'"'"'s bug).
$F -f lavfi -i testsrc2=size=640x360:rate=30:duration=4 -f lavfi -i sine=duration=4:sample_rate=48000 -c:v libx264 -preset veryfast -pix_fmt yuv444p -c:a aac -bsf:a aac_adtstoasc bad1.mp4 || true'
docker run --rm -v "$D":/d -w /d alpine:3.24 sh -ec '
apk add -q imagemagick imagemagick-heic imagemagick-jpeg libheif-x265 exiftool >/dev/null
magick -size 1600x1200 plasma:fractal -seed 7 -quality 90 orient6.jpg && exiftool -q -overwrite_original -Orientation=6 -n orient6.jpg
magick -size 800x600 xc:none -fill "rgba(255,0,0,0.5)" -draw "circle 400,300 400,50" alpha.png
magick -size 1200x900 plasma: -colorspace CMYK -quality 90 cmyk.jpg
magick -size 1024x768 plasma: -quality 60 photo.heic
chown -R '"$(id -u):$(id -g)"' /d'
echo "media in $D (bad1.mp4 here has no damaged audio: copy core's sample over it for the probe test)"

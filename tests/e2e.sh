#!/usr/bin/env bash
# End-to-end test of the image: every op, and the isolation (crash, memory, timeout, busy).
#
#   tests/e2e.sh <image> <folder with the test media>
#
# The test media folder needs: bad1.mp4 rot90.mov hlg.mp4 two_audio.mp4 old.wmv old.avi base.mp4 overlay.png
# anim.gif orient6.jpg alpha.png cmyk.jpg photo.heic (see tests/make-media.sh).
set -uo pipefail

IMAGE=${1:?image}
MEDIA=$(realpath "${2:?media folder}")
PORT=${PORT:-18086}
NAME=mmp-e2e-$$
OUT=$(mktemp -d)
chmod 777 "$OUT"
URL=http://127.0.0.1:$PORT
PASS=0
FAIL=0

cleanup() { docker rm -f "$NAME" >/dev/null 2>&1; rm -rf "$OUT"; }
trap cleanup EXIT

docker run -d --name "$NAME" -p 127.0.0.1:$PORT:8086 \
  -e MMP_ROOT=/data -e MMP_TEST_OPS=1 -e MMP_MAX_WORKERS=3 -e MMP_WORKER_MEMORY_MB=1024 -e MMP_MAX_TIMEOUT_SECS=20 \
  -v "$MEDIA":/data/in:ro -v "$OUT":/data/out "$IMAGE" >/dev/null || exit 1
for _ in $(seq 50); do curl -fs "$URL/health" >/dev/null && break; sleep 0.2; done

# check <name> <expected http status> <json body> <python expression on d (the response)>
check() {
  local name=$1 want=$2 body=$3 expr=$4 resp code
  resp=$(curl -s -o /tmp/mmp-e2e-$$.json -w '%{http_code}' -H 'content-type: application/json' -d "$body" "$URL/v1/process")
  code=$resp
  if [ "$code" = "$want" ] && python3 -c "import json,sys; d=json.load(open('/tmp/mmp-e2e-$$.json')); sys.exit(0 if ($expr) else 1)" 2>/dev/null; then
    PASS=$((PASS + 1)); printf 'PASS  %-34s %s\n' "$name" "$(python3 -c "import json; d=json.load(open('/tmp/mmp-e2e-$$.json')); print(d.get('elapsed_ms','-'),'ms')")"
  else
    FAIL=$((FAIL + 1)); printf 'FAIL  %-34s http %s\n' "$name" "$code"; head -c 1500 /tmp/mmp-e2e-$$.json; echo
  fi
}
r='d["results"]'

check "probe: damaged audio (core bug)" 200 '{"input":"/data/in/bad1.mp4","ops":[{"op":"probe"}]}' \
  "$r[0]['result']['video']['width']==640 and $r[0]['result']['duration_seconds']==4.0 and any('decode_pce' in l for l in d['log'])"
check "probe: rotation conventions" 200 '{"input":"/data/in/rot90.mov","ops":[{"op":"probe"}]}' \
  "$r[0]['result']['video']['rotation']==270 and $r[0]['result']['video']['matrix_rotation']==90 and $r[0]['result']['video']['display_width']==720"
check "probe: two audio streams" 200 '{"input":"/data/in/two_audio.mp4","ops":[{"op":"probe"}]}' \
  "[a['codec'] for a in $r[0]['result']['audio_streams']]==['aac','ac3'] and all(a['decodable'] for a in $r[0]['result']['audio_streams'])"
check "transcode: rotated phone video" 200 '{"input":"/data/in/rot90.mov","ops":[{"op":"transcode_mp4","output":"/data/out/rot.mp4","audio_stream":1}]}' \
  "$r[0]['result']['output_info']['width']==720 and $r[0]['result']['output_info']['height']==1280 and $r[0]['result']['output_info']['audio_codec']=='aac'"
check "transcode: HLG tonemap + cap 540" 200 '{"input":"/data/in/hlg.mp4","ops":[{"op":"transcode_mp4","output":"/data/out/hdr.mp4","max_short_side":540}]}' \
  "'tonemap' in $r[0]['result']['filter'] and $r[0]['result']['output_info']['height']==540 and $r[0]['result']['output_info']['color_transfer']=='bt709'"
check "transcode: wmv2/wmav2" 200 '{"input":"/data/in/old.wmv","ops":[{"op":"transcode_mp4","output":"/data/out/wmv.mp4","audio_stream":1}]}' \
  "$r[0]['result']['output_info']['video_codec']=='h264' and $r[0]['result']['output_info']['audio_codec']=='aac'"
check "remux: copy video, aac from a:1" 200 '{"input":"/data/in/two_audio.mp4","ops":[{"op":"remux_mp4","output":"/data/out/remux.mp4","audio_stream":2,"reencode_audio":true}]}' \
  "$r[0]['result']['output_info']['audio_codec']=='aac' and $r[0]['result']['output_info']['video_codec']=='h264'"
check "story: overlay, crop" 200 '{"input":"/data/in/rot90.mov","ops":[{"op":"story_mp4","output":"/data/out/story.mp4","overlay":"/data/in/overlay.png","crop":{"left":0,"top":0.1,"width":1,"height":0.8},"audio_stream":1}]}' \
  "$r[0]['result']['canvas']=='720:1280' and $r[0]['result']['output_info']['width']==720"
check "video thumbnail at 1.5 s" 200 '{"input":"/data/in/base.mp4","ops":[{"op":"video_thumbnail","output":"/data/out/thumb.png","cover_time_ms":1500}]}' \
  "$r[0]['result']['frame']=='cover' and $r[0]['result']['output_info']['width']==320"
check "video thumbnail past the end" 200 '{"input":"/data/in/base.mp4","ops":[{"op":"video_thumbnail","output":"/data/out/thumb-end.png","cover_time_ms":99000}]}' \
  "$r[0]['result']['frame'] in ('last','first') and $r[0]['result']['bytes']>0"
check "first frame" 200 '{"input":"/data/in/base.mp4","ops":[{"op":"first_frame","output":"/data/out/first.png"}]}' \
  "$r[0]['result']['output_info']['width']==1280"
check "animated gif -> webp" 200 '{"input":"/data/in/anim.gif","ops":[{"op":"animated_webp","output":"/data/out/anim.webp","width":160,"quality":75}]}' \
  "$r[0]['result']['bytes']>1000"
check "decodes: damaged aac" 200 '{"input":"/data/in/bad1.mp4","ops":[{"op":"decodes","stream":"0:a:0"}]}' \
  "'decodes' in $r[0]['result']"
check "vips: header + thumbnail of EXIF-6 jpeg" 200 '{"input":"/data/in/orient6.jpg","ops":[{"op":"vips_header"},{"op":"thumbnail","output":"/data/out/o6.webp","width":600,"save":"Q=80,strip"}]}' \
  "$r[0]['result']['orientation']==6 and $r[1]['result']['width']==600 and $r[1]['result']['height']==800"
check "vips: heic (libheif + libde265)" 200 '{"input":"/data/in/photo.heic","ops":[{"op":"vips_header"},{"op":"thumbnail","output":"/data/out/heic.jpg","width":512,"save":"Q=85"}]}' \
  "$r[0]['result']['loader'].startswith('heif') and $r[1]['result']['width']==512"
check "vips: png alpha -> webp" 200 '{"input":"/data/in/alpha.png","ops":[{"op":"thumbnail","output":"/data/out/alpha.webp","width":400}]}' \
  "$r[0]['result']['has_alpha'] is True"
check "magick: cmyk jpeg -> sRGB png" 200 '{"input":"/data/in/cmyk.jpg","ops":[{"op":"magick_normalize","output":"/data/out/cmyk.png","cap":600}]}' \
  "$r[0]['result']['width']==600 and $r[0]['result']['height']==450 and $r[0]['result']['source_format']=='JPEG'"
check "magick: heic" 200 '{"input":"/data/in/photo.heic","ops":[{"op":"magick_normalize","output":"/data/out/heic-im.jpg","cap":4096}]}' \
  "$r[0]['result']['width']==1024 and d['versions']['imagemagick'].startswith('ImageMagick 7')"
check "image webp (ffmpeg)" 200 '{"input":"/data/in/alpha.png","ops":[{"op":"image_webp","output":"/data/out/ff.webp"}]}' \
  "$r[0]['result']['bytes']>0"
check "failed op skips the rest" 200 '{"input":"/data/in/base.mp4","ops":[{"op":"thumbnail","output":"/data/out/x.jpg","width":100},{"op":"probe"}]}' \
  "d['ok'] is False and $r[1].get('skipped') is True"
check "400: outside the root" 400 '{"input":"/mmp","ops":[{"op":"probe"}]}' "'outside MMP_ROOT' in d['error']"
check "400: unknown op" 400 '{"input":"/data/in/alpha.png","ops":[{"op":"rm_rf"}]}' "d['ok'] is False"
check "500: crash (SIGSEGV)" 500 '{"input":"/data/in/alpha.png","ops":[{"op":"test_crash"}]}' "'SIGSEGV' in d['error']"
check "memory limit (2 GB under 1 GB)" 200 '{"input":"/data/in/alpha.png","ops":[{"op":"test_alloc","mb":2048}]}' \
  "d['ok'] is False and 'allocation' in $r[0]['error']"
check "504: timeout kills the job" 504 '{"input":"/data/in/alpha.png","ops":[{"op":"test_sleep","secs":100}]}' "'timeout' in d['error']"

# busy: 3 slots; hold them, the 4th gets 503
for i in 1 2 3; do curl -s -o /dev/null -H 'content-type: application/json' \
  -d '{"input":"/data/in/alpha.png","ops":[{"op":"test_sleep","secs":3}]}' "$URL/v1/process" & done
sleep 0.5
check "503: all workers busy" 503 '{"input":"/data/in/alpha.png","ops":[{"op":"probe"}]}' "'busy' in d['error']"
wait

# parallel: 3 transcodes at the same time
for i in 1 2 3; do curl -s -o "$OUT/par$i.json" -w '%{http_code}\n' -H 'content-type: application/json' \
  -d "{\"input\":\"/data/in/base.mp4\",\"ops\":[{\"op\":\"transcode_mp4\",\"output\":\"/data/out/par$i.mp4\"}]}" "$URL/v1/process" & done | sort | uniq -c
wait

leftover=$(find "$OUT" -name '.mmp-*' | wc -l)
if [ "$leftover" = 0 ]; then PASS=$((PASS + 1)); echo "PASS  no temporary outputs left"; else FAIL=$((FAIL + 1)); echo "FAIL  $leftover temporary outputs left"; fi
curl -s "$URL/metrics" | grep -E '^mmp_'
echo "server process (pid, threads, rss kB): $(docker top "$NAME" -o pid,nlwp,rss | sed -n 2p)"
echo "== $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]

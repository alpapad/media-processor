# media-processor (PoC)

An HTTP service for the media work of the core backend. **FFmpeg, libvips and ImageMagick 7 are linked into one
static executable** (`static-pie`, musl). The image is `FROM scratch` with that one file: no shared libraries,
no other programs.

- **A pool of worker processes.** The server (axum/tokio) never starts a media library. At start it runs its own
  executable again `MMP_MAX_WORKERS` times as `worker`, each in its own process group with `RLIMIT_AS` and no core
  files. A worker takes one job per JSON line on stdin and answers one JSON line on stdout; the libraries start once
  per worker. Each job gets a CPU-time budget (`RLIMIT_CPU`, set again by the worker for each job).
- **Isolation and recycling.** A crash, an out-of-memory or a timeout ends only one worker: the server answers 500
  or 504, kills the worker's process group and starts a new worker. A worker is also replaced after
  `MMP_WORKER_MAX_JOBS` jobs or when its RSS is above `MMP_WORKER_MAX_RSS_MB`. The libvips operation cache is off,
  so a worker keeps no images between jobs and never answers for an older file at the same path. The worker moves
  its stdout away from fd 1, so no library can print into the protocol.
- **Clean output.** FFmpeg's warnings are in `log`, never mixed with the result (the bug of core's
  `FfmpegRunner.probeDimensionsAndRotation`).
- **No half-written files.** A job writes `.mmp-<pid>-<name>` and renames it when the op succeeds. The server
  removes the temporary files of a killed job. When the caller goes away (its own timeout), the job still runs to
  its end in its own task, so it is not killed half-way.
- **No metadata in outputs.** As core's `-map_metadata -1 -map_chapters -1`: no location, title, chapters or
  stream tags (tested).
- **One copy of each C library.** The Dockerfile builds x264, zimg, dav1d, FFmpeg 8.1.4, libffi, libexif,
  libheif (HEIC with libde265, AVIF with the same dav1d), libvips 8.18.2 (no modules) and ImageMagick 7.1.2
  (static, configuration built in, no OpenMP) into `/opt/static`, with Alpine `-static` packages for the rest.
- **FFmpeg pipeline:** [ez-ffmpeg](https://github.com/YeautyYE/ez-ffmpeg) (pinned, used only in `src/ff.rs`) runs
  FFmpeg's own pipeline: auto-rotate, audio framing, timestamps, faststart. The probe reads the structs with
  `ffmpeg-sys-next` in one pass.

## Build and run

```shell
docker build -t media-processor .
docker run -p 8086:8086 -e MMP_ROOT=/data -v "$PWD/data:/data" media-processor

# tests: the cstack image gives the FFmpeg/ffprobe that make the test media and check the outputs
docker build --target cstack -t mmp-cstack .
tests/make-media.sh /tmp/media && tests/e2e.sh media-processor /tmp/media

# soak / leak test: random media (Alpine's full FFmpeg: HEVC, AV1, VP8/9, ProRes, ...; damaged copies too)
tests/random-media.sh /tmp/random 60 80 42
MMP_ROOT=/tmp/random MMP_WORKER_MAX_JOBS=0 MMP_WORKER_MAX_RSS_MB=0 ./media-processor serve &
python3 tests/soak.py http://127.0.0.1:8086 /tmp/random 6000 4 1 $!
```

## API

`GET /health` → `{"ok":true,"pid":..,"busy":..,"max_workers":..}` · `GET /metrics` (Prometheus text)

`POST /v1/process`: one input file and 1 to 16 ops, run in order. When an op fails, the next ops are skipped.

```json
{
  "input": "/data/in/video.mov",
  "ops": [
    {"op": "probe"},
    {"op": "transcode_mp4", "output": "/data/out/video.mp4", "crf": 23, "preset": "veryfast", "audio_stream": 1, "max_short_side": 1080},
    {"op": "video_thumbnail", "output": "/data/out/video.png", "cover_time_ms": 1500}
  ]
}
```

| op | Library | core method | Fields |
|---|---|---|---|
| `probe` | FFmpeg | `probeDimensionsAndRotation`, `probeVideo`, `decodableAudioCodecs` | — |
| `decodes` | FFmpeg | `decodes` | `stream` (`0:a:0`) |
| `transcode_mp4` | FFmpeg | `transcodeToMp4` | `output`, `crf` (23), `preset` (veryfast), `include_audio` (true), `audio_stream`, `max_short_side` |
| `story_mp4` | FFmpeg | `transcodeStoryToMp4` | the same + `overlay` (PNG), `crop` (`left`,`top`,`width`,`height` as fractions) |
| `remux_mp4` | FFmpeg | `remuxToMp4` | `output`, `audio_stream`, `reencode_audio`, `audio_channels` |
| `video_thumbnail` | FFmpeg | `makeVideoThumbnailPng` | `output`, `cover_time_ms` |
| `first_frame` | FFmpeg | `extractFirstFramePng` | `output` |
| `animated_webp` | FFmpeg | `transcodeAnimatedToWebp` | `output`, `width`, `quality` (75) |
| `image_webp` | FFmpeg | `transcodeImageToWebp` | `output` |
| `vips_header` | libvips | `vipsheader` | — |
| `thumbnail` | libvips | `vips thumbnail` | `output`, `width`, `save` (`Q=80,strip`), `import_srgb` |
| `magick_normalize` | ImageMagick 7 | `MagickRunner` | `output`, `cap`, `jpeg_size` |

The colour filter of `transcode_mp4` and `story_mp4` is chosen from the probe, as core's `buildVideoColorFilter`
does (HLG/PQ: zscale + tonemap; any unknown tag: `colorspace=all=bt709:iall=bt709`; else `colorspace=bt709`).

`probe` gives every stream (codec, profile, level, `decodable`, size, pixel format, colour tags, fps, sample rate,
channels), `audio_streams`, and `video` (the first video stream). `video.rotation` is clockwise, as core's
`readRotation`; `video.matrix_rotation` is the display-matrix angle, as core's `probeVideo`. `display_width` and
`display_height` are after rotation.

`/health` lists the workers with what each one reported after its last job (jobs, RSS, threads, open files);
`/metrics` has `mmp_worker_rss_bytes`, `mmp_workers_started_total`, `mmp_workers_recycled_total` and
`mmp_workers_lost_total`.

Response: `ok`, `pid` of the worker, `worker` (`jobs`, `rss_kb`, `threads`, `fds` after this job), `elapsed_ms`, `versions` of the started libraries, `results` (one for each op:
`ok`, `ms`, `result` or `error`; an op with an output adds `output`, `bytes` and, for FFmpeg outputs,
`output_info`) and `log`.

Status: 200 (see `ok` of each op), 400 (bad request or path), 500 (the job crashed), 503 (all workers busy:
retry; `Retry-After: 1`), 504 (timeout: the job's process group was killed).

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `MMP_LISTEN` | `0.0.0.0:8086` | Address |
| `MMP_MAX_WORKERS` | `4` | Jobs at the same time. One more request gets 503 at once. |
| `MMP_WORKER_THREADS` | `2` | Threads of each stage of a job: decoder, filter graph (FFmpeg's CPU count), x264, libvips concurrency. The stages run at the same time, so one 4K HEVC transcode at 2 uses about 4 cores. Limit the CPU of the pod, not of a worker. |
| `MMP_WORKER_MEMORY_MB` | `3072` | Address space of a worker (`RLIMIT_AS`); 0 = no limit |
| `MMP_WORKER_MAX_JOBS` | `500` | A worker is replaced after this many jobs (0 = never) |
| `MMP_WORKER_MAX_RSS_MB` | `1024` | A worker is replaced when its RSS after a job is above this (0 = never) |
| `MMP_MAX_TIMEOUT_SECS` | `1800` | Upper limit of a request. Each op has core's limit (transcode 20 min, remux 5 min, thumbnails 2 min); the request gets their sum. |
| `MMP_ROOT` | none | When set, every input and output must be inside this folder |
| `MMP_MAGICK_MEMORY_MB`, `MMP_MAGICK_MAP_MB` | `256`, `512` | ImageMagick resource limits |
| `MMP_TEST_OPS` | `0` | `1` adds `test_crash`, `test_sleep` and `test_alloc` |

Size a pod as `MMP_MAX_WORKERS × MMP_WORKER_MEMORY_MB` plus a small margin, and
`terminationGracePeriodSeconds` as the longest job: on SIGTERM the server stops taking requests and waits for
the running jobs.

## Soak and leak test result (2026-12-07)

7,500 random requests (1 to 3 ops each, 4 at a time) on 164 random files (70 videos in 8 containers and 15 codecs,
80 images in 15 kinds, 24 damaged copies), 4 workers, no recycling:

- All 7,500 answers were HTTP 200: no worker crashed and no job timed out, damaged files included.
- Worker RSS: about 20 MB at start, about 40 MB after 50 jobs (warm-up), then flat at 40-43 MB up to about 2,000
  jobs per worker. Threads after a job: 7-11, back to 1 when idle. Open files: 5, flat.
- Server: 11.2 -> 11.6 MB, 3 threads, open files back to 26, no zombie processes.
- One job in one process: peak RSS for 10 and for 60 repeats of each op is the same (within 1 MB).

Errors on clean files, all expected or inherited from core:
- `remux_mp4` of codecs that MP4 cannot hold by stream copy (VP8, FLV1, H.263, WMV, ProRes). core remuxes only
  H.264 (VideoRemuxPolicy).
- Animated WebP as input: FFmpeg cannot decode it (core has the same limit; libvips can read it).
- `story_mp4` with a crop on a 4:2:2 or 4:4:4 source: core's graph crops to an odd size and the scale fails
  ("Invalid odd size"). The ffmpeg CLI fails the same way with core's graph: a bug in core (round the crop to even).
- One random AV1 file that the encoder made broken (Alpine's dav1d and libaom reject it too).

## Differences from core (on purpose)

Found with `tests/verify.py` (outputs checked against the source, 2026-12-08):

- **Square pixels.** Every video output and every picture has square pixels. The pixel aspect ratio comes from
  the probe (stream, else codec); FFmpeg's frames do not carry a ratio that is only in the container, and before
  this fix a 4:3 source with 3:4 pixels became 16:9. core keeps non-square pixels, and its thumbnails ignore them.
- **Scale before colour.** The short-side cap (transcode) and the canvas scale (story) run before the colour
  filter. core's order fails with "Invalid odd size" on odd sizes (an odd source, or a story crop), and converts
  the colour of an 8K source at 8K: a 4K HLG transcode now takes 35 s instead of 78 s, peak RSS 596 MB instead
  of 966 MB.
- **HDR pictures.** `video_thumbnail` and `first_frame` use the HDR tonemap of the video ops. core's pictures of
  HDR video have pale, wrong colours.
- **No empty outputs.** transcode, story and remux fail when the output has no video stream (for example an
  input with no frames). Before, remux of an init segment gave "ok" and an empty MP4.
- **Decoder threads** are `MMP_WORKER_THREADS`, not FFmpeg's "auto" (cores + 1).

Known gap: **Dolby Vision profile 5** (IPT colour space, no HDR10 base layer) gets wrong colours (purple and green),
the same as core. Upstream FFmpeg has no CPU path for it; libplacebo needs Vulkan. Profiles 8.1 and 8.4 are correct.

## Licence note

x264 is GPL and is linked statically, so this binary is under the GPL when it is given to others. An internal
service is not distribution.

## Not in the PoC, or not verified

- Input and output by presigned URLs (the paths are local now), the `vips stats` and `flatten` steps, aarch64.
- `magick_normalize` gives ImageMagick the raw path. core's `MagickRunner` reads the magic bytes and sets the
  coder first (for example `heic:` for HEIC with a generic `ftyp` brand). Not ported yet.
- AVIF: libheif has the dav1d decoder, but no AVIF file was tested.
- Threads differ from core: core passes `-threads N` before `-i`, which sets the decoder threads only, so core's
  x264 uses all CPUs of the host. Here every stage has `MMP_WORKER_THREADS` threads, x264 included.
- The output files are visually equal to the ffmpeg CLI's, not byte-identical (PSNR 42.9 dB, size -3 %; see the
  spike).
`spikes/ez-ffmpeg/RESULTS.md` has the first spike and its comparison with the ffmpeg CLI.

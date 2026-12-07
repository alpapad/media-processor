# media-processor (PoC)

An HTTP service for the media work of the core backend. **FFmpeg, libvips and ImageMagick 7 are linked into one
static executable** (`static-pie`, musl). The image is `FROM scratch` with that one file: no shared libraries,
no other programs.

- **One process per job.** The server (axum/tokio) never starts a media library. For each request it runs its own
  executable again as `job`, in a new process group with `RLIMIT_AS`, `RLIMIT_CPU` and no core files, sends the
  request on stdin and reads one JSON object from stdout. A crash, an out-of-memory or a timeout ends only that job:
  the server answers 500 or 504 and kills the whole process group.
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

Response: `ok`, `pid` of the job, `elapsed_ms`, `versions` of the started libraries, `results` (one for each op:
`ok`, `ms`, `result` or `error`; an op with an output adds `output`, `bytes` and, for FFmpeg outputs,
`output_info`) and `log`.

Status: 200 (see `ok` of each op), 400 (bad request or path), 500 (the job crashed), 503 (all workers busy:
retry; `Retry-After: 1`), 504 (timeout: the job's process group was killed).

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `MMP_LISTEN` | `0.0.0.0:8086` | Address |
| `MMP_MAX_WORKERS` | `4` | Jobs at the same time. One more request gets 503 at once. |
| `MMP_WORKER_THREADS` | `2` | CPUs of a job: FFmpeg's CPU count (also the filter graph), x264 threads, libvips concurrency |
| `MMP_WORKER_MEMORY_MB` | `3072` | Address space of a job (`RLIMIT_AS`); 0 = no limit |
| `MMP_MAX_TIMEOUT_SECS` | `1800` | Upper limit of a request. Each op has core's limit (transcode 20 min, remux 5 min, thumbnails 2 min); the request gets their sum. |
| `MMP_ROOT` | none | When set, every input and output must be inside this folder |
| `MMP_MAGICK_MEMORY_MB`, `MMP_MAGICK_MAP_MB` | `256`, `512` | ImageMagick resource limits |
| `MMP_TEST_OPS` | `0` | `1` adds `test_crash`, `test_sleep` and `test_alloc` |

Size a pod as `MMP_MAX_WORKERS × MMP_WORKER_MEMORY_MB` plus a small margin, and
`terminationGracePeriodSeconds` as the longest job: on SIGTERM the server stops taking requests and waits for
the running jobs.

## Licence note

x264 is GPL and is linked statically, so this binary is under the GPL when it is given to others. An internal
service is not distribution.

## Not in the PoC, or not verified

- Input and output by presigned URLs (the paths are local now), the `vips stats` and `flatten` steps, aarch64.
- `magick_normalize` gives ImageMagick the raw path. core's `MagickRunner` reads the magic bytes and sets the
  coder first (for example `heic:` for HEIC with a generic `ftyp` brand). Not ported yet.
- AVIF: libheif has the dav1d decoder, but no AVIF file was tested.
- Threads differ from core: core passes `-threads N` before `-i`, which sets the decoder threads only, so core's
  x264 uses all CPUs of the host. Here FFmpeg's CPU count is `MMP_WORKER_THREADS` for every stage, x264 included.
- The output files are visually equal to the ffmpeg CLI's, not byte-identical (PSNR 42.9 dB, size -3 %; see the
  spike).
`spikes/ez-ffmpeg/RESULTS.md` has the first spike and its comparison with the ffmpeg CLI.

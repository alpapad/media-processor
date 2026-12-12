# API reference

This page is the low-level op API (`/v1/process`). The caller's main API is [media-api.md](media-api.md)
(`/v1/media/check` and `/v1/media/process`, one call for each file).

The source of truth is the code: `src/job.rs` (request, ops, time limits, path checks), `src/server.rs`
(endpoints, status codes, metrics), `src/worker.rs` (response), `src/ff.rs`, `src/vips.rs`, `src/magick.rs` (op
results), `src/config.rs` (settings).

## Endpoints

| Method and path | Answer |
|---|---|
| `POST /v1/process` | Runs one job: one input file and 1 to 16 ops. See below. |
| `POST /v1/media/check` | The upload check of one file. See [media-api.md](media-api.md). |
| `POST /v1/media/process` | All the outputs of one file. See [media-api.md](media-api.md). |
| `GET /health` | `{"ok": true, "version", "pid", "busy", "max_workers", "workers": [{"pid", "last": {"jobs", "rss_kb", "threads", "fds"}}]}`. `last` is what each worker reported after its last job. |
| `GET /metrics` | Prometheus text. See [Metrics](#metrics). |

There is no authentication. The service is for the internal network only: put it behind the cluster network
policy, and set `MMP_ROOT`.

## Request

```json
{
  "input": "/data/in/video.mov",
  "ops": [
    {"op": "probe"},
    {"op": "transcode_mp4", "output": "/data/out/video.mp4", "crf": 28, "preset": "veryfast", "include_audio": true,
     "audio_stream": 1, "max_short_side": 1080},
    {"op": "video_thumbnail", "output": "/data/out/video.png", "cover_time_ms": 1500, "width": 320}
  ]
}
```

- `input`: an absolute path to a file. The server makes it canonical (symbolic links resolved). With `MMP_ROOT`,
  it must be inside that folder.
- `ops`: 1 to 16 ops, run in order on the same input. When an op fails, the next ops are skipped
  (`"skipped": true`).
- `output` (ops that write a file): an absolute path. The folder must exist (and be inside `MMP_ROOT`). The file
  name must not start with `.`. Two ops must not write the same file, and no op can write the input. The format
  comes from the file extension.
- Unknown fields are an error (400): a typing error in a field name never goes through silently.

A job writes each output as `.mmp-<worker pid>-<name>` in the same folder and renames it when the op succeeds. A
failed or killed op leaves no file under the real name.

## Ops

Time limit: the request gets the sum of the limits of its ops, at most `MMP_MAX_TIMEOUT_SECS`. The limits are core's
(`FfmpegRunner`).

### Video (FFmpeg)

The caller's settings (CRF, preset, widths, quality, save options) are **required**: the service has no default for
them. An optional field is shown with "optional".

| op | core method | Fields | Limit |
|---|---|---|---|
| `probe` | `probeDimensionsAndRotation`, `probeVideo`, `decodableAudioCodecs` | — | 15 s |
| `decodes` | `decodes` | `stream` (FFmpeg stream specifier, for example `0:a:0`) | 5 min |
| `transcode_mp4` | `transcodeToMp4` | `output`, `crf`, `preset`, `include_audio`, `max_short_side` (0 = no cap), `audio_stream` (optional), `crop` (optional), `trim` (optional, `start_ms`, `end_ms`) | 20 min |
| `story_mp4` | `transcodeStoryToMp4` | as `transcode_mp4`, plus `overlay` (optional, path of a PNG); `crop` (optional) is `left`, `top`, `width`, `height`, fractions 0..1 | 20 min |
| `remux_mp4` | `remuxToMp4` | `output`, `audio_stream` (optional), `reencode_audio` (optional, false), `audio_channels` (optional; above 2 gives a stereo downmix when re-encoded) | 5 min |
| `video_thumbnail` | `makeVideoThumbnailPng` | `output`, `width`, `cover_time_ms` (optional) | 2 min |
| `first_frame` | `extractFirstFramePng` | `output` | 2 min |
| `animated_webp` | `transcodeAnimatedToWebp` | `output`, `width` (0 = source width), `quality` | 5 min |
| `image_webp` | `transcodeImageToWebp` | `output`, `quality` | 2 min |

**`probe`** result:
- `format_name`, `duration_seconds`, `bit_rate`;
- `streams`: every stream, with `index`, `type`, `codec`, `profile`, `level`, `decodable` (FFmpeg has a decoder),
  `bit_rate`, `nb_frames`; for video also `width`, `height`, `display_width`, `display_height` (after rotation),
  `rotation`, `matrix_rotation`, `sar` (`"num:den"`), `pix_fmt`, `color_range`, `color_space`, `color_transfer`,
  `color_primaries`, `fps`, `attached_pic`, and `dolby_vision` (`profile`, `level`, `bl_compatibility_id`,
  `el_present`) when the stream has a Dolby Vision configuration record; for audio also `sample_rate`, `channels`;
- `video`: the first video stream (core's `-select_streams v:0`), or null;
- `audio_streams`: all audio streams;
- `find_stream_info_error` when FFmpeg could not read all stream information.

Two rotation fields, because core has two conventions: `rotation` is clockwise (core's `readRotation`: the `rotate`
tag, else the negated display matrix); `matrix_rotation` is the display matrix angle (core's `probeVideo`).

**`transcode_mp4`**: H.264 (libx264), yuv420p, BT.709 tags, AAC audio from `audio_stream` (when `include_audio`),
faststart, no metadata or chapters. The video filter is:

1. square pixels and an even size;
2. the short-side cap (`max_short_side`; core's `shortEdgeCapFilter`), never an upscale;
3. the colour filter (core's `buildVideoColorFilter`): HLG or PQ → `zscale` linearize, `tonemap=hable`, BT.709;
   any unknown colour tag → `colorspace=all=bt709:iall=bt709`; else `colorspace=bt709`.

Steps 1 and 2 before 3 is a difference from core: see [decisions.md](decisions.md). FFmpeg auto-rotates. Result:
`filter` (the filter string), `dolby_vision_p5` (true when the profile 5 conversion ran), and the common output
fields.

**`story_mp4`**: core's story graph: crop (fractions of the displayed picture), scale into the story canvas (9:16;
core's `storyCanvas`), the colour filter, pad with black, then the PNG `overlay` on top. Result: `canvas` (`W:H`),
`filter_complex`.

**`remux_mp4`**: video stream copy into MP4 (faststart, no metadata); audio copied, or re-encoded to AAC. Only codecs
that MP4 can hold by stream copy work (H.264, HEVC, AV1; core remuxes only H.264). Fails when the output has no
video stream.

**`video_thumbnail`**: a PNG 320 pixels wide, at `cover_time_ms`; after the end of the video, the last frame; when
that fails, the first frame (core's order). Square pixels; HDR sources tonemapped. Result: `frame` = `cover`,
`last` or `first`.

**`first_frame`**: the first frame as PNG, full size, square pixels, HDR tonemapped.

**`animated_webp`**: core's `-vf scale=W:-1 -an -vsync 0 -c:v libwebp -loop 0 -q:v Q -compression_level 6`.
FFmpeg cannot decode animated WebP as input (as core).

**`image_webp`**: core's `-c:v libwebp -q:v 80`.

**Dolby Vision profile 5** (no backward compatible base layer): `transcode_mp4`, `story_mp4`, `video_thumbnail` and
`first_frame` convert each frame to HDR10 first (from the RPU of the frame), then use the HDR path above. Other
profiles (8.1, 8.4) use their HDR10 or HLG base layer directly. Details and limits:
[architecture.md](architecture.md#dolby-vision-profile-5).

### Images

| op | Library | core | Fields | Limit |
|---|---|---|---|---|
| `vips_header` | libvips | `vipsheader` | — | 15 s |
| `thumbnail` | libvips | `vips thumbnail` | `output`, `width`, `save` (save options, for example `Q=80,keep=none`; can be empty), `import_srgb` | 2 min |
| `magick_normalize` | ImageMagick 7 | `MagickRunner` | `output`, `cap`, `jpeg_size` (a `jpeg:size` read hint) | 2 min |

- **`vips_header`**: `width`, `height`, `bands`, `has_alpha`, `orientation` (EXIF, when present), `loader`.
- **`thumbnail`**: `vips thumbnail <in> <out>[<save>] <width> --height 10000000 --size down [--import-profile srgb]
  --export-profile srgb`: shrink only, auto-rotate, sRGB. Result: as `vips_header`, for the output.
- **`magick_normalize`**: read, auto-orient, shrink into `cap` × `cap` (never upscale), sRGB, strip metadata,
  write. Result: `source_format`, `source_width`, `source_height`, `width`, `height`.

### Test ops

Only with `MMP_TEST_OPS=1` (else 400): `test_crash` (SIGSEGV), `test_sleep` (`secs`), `test_alloc` (`mb`). They show
the isolation: the e2e test uses them.

## Response

HTTP 200 when the job ran, also when an op failed (see `ok`):

```json
{
  "ok": true,
  "pid": 4711,
  "elapsed_ms": 2210,
  "versions": {"ffmpeg": "n8.1.4"},
  "results": [
    {"op": "probe", "ok": true, "ms": 12, "mem": {...}, "result": {...}},
    {"op": "transcode_mp4", "ok": true, "ms": 2150, "mem": {"rss_before_kb": 39000, "peak_rss_kb": 596000,
     "rss_after_kb": 41000, "cpu_ms": 8300},
     "result": {"filter": "...", "output": "/data/out/video.mp4", "bytes": 1234567,
                "output_info": {"format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration_seconds": 10.0,
                                "width": 1080, "height": 1920, "video_codec": "h264", "pix_fmt": "yuv420p",
                                "color_transfer": "bt709", "audio_codec": "aac"}}}
  ],
  "log": ["WARN ..."],
  "worker": {"pid": 4711, "jobs": 37, "rss_kb": 41000, "threads": 1, "fds": 5}
}
```

- `ok`: all ops succeeded.
- `results`: one entry for each op: `op`, `ok`, `ms`; `result` or `error`; `skipped` after a failed op.
  - `mem`: `rss_before_kb`, `peak_rss_kb` (the kernel's peak RSS of this op: reset through `/proc/self/clear_refs`
    before the op), `rss_after_kb`, `cpu_ms` (user + system CPU of all threads during the op).
  - An op with an output adds `output`, `bytes`, and for FFmpeg outputs `output_info` (a probe of the output).
- `log`: FFmpeg and library warnings and errors of this job (at most 500 lines), never mixed with the result.
- `versions`: the libraries this worker has started.
- `worker`: the worker after this job.

## Status codes

| Status | When |
|---|---|
| 200 | The job ran. See `ok` of each op. |
| 400 | Bad JSON, an unknown field, a bad path, a path outside `MMP_ROOT`, a test op when they are off. |
| 500 | The worker died: a crash, an out-of-memory under `RLIMIT_AS` (often SIGSEGV or SIGABRT), or the CPU-time budget (SIGXCPU). `error` names the signal; `log` has the end of the worker's stderr. Also when no worker could start. The server starts a new worker. |
| 503 | All workers are busy. `Retry-After: 1`. The caller retries; the server never queues. |
| 504 | The job went past its time limit. The server killed the worker's process group and starts a new worker. The body has `error`, `pid` and `elapsed_ms`, but no `log`. |

The 500 and 504 bodies have `"ok": false` and no `results`: the outputs of the ops that completed before the crash
are not reported (their files exist; the temporary file of the op that was running is removed).

**CPU-time budget.** Each job gets `RLIMIT_CPU` = job time limit × `MMP_WORKER_THREADS` + 30 s. A job uses more
cores than `MMP_WORKER_THREADS` (the stages run at the same time; a 4K HEVC transcode at 2 threads uses about 4.3
cores), so a long job can get SIGXCPU (500) before its time limit (504). At 4.3 cores, a 20 min transcode budget
ends after about 9.5 min of wall time. This is a known limit: see [decisions.md](decisions.md#known-gaps).

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `MMP_LISTEN` | `0.0.0.0:8086` | Listen address. |
| `MMP_MAX_WORKERS` | `4` | Workers, = jobs at the same time. One more request gets 503 at once. |
| `MMP_WORKER_THREADS` | `2` | Threads of each stage of a job: decoder, filter graph (FFmpeg's CPU count), x264, the Dolby Vision filter, libvips concurrency. The stages run at the same time: one 4K HEVC transcode at 2 uses about 4 cores. |
| `MMP_WORKER_MEMORY_MB` | `3072` | Address space of a worker (`RLIMIT_AS`). 0 = no limit. |
| `MMP_WORKER_MAX_JOBS` | `500` | A worker is replaced after this many jobs. 0 = never. |
| `MMP_WORKER_MAX_RSS_MB` | `1024` | A worker is replaced when its RSS after a job is above this. 0 = never. |
| `MMP_MAX_TIMEOUT_SECS` | `1800` | Upper limit of one request. |
| `MMP_ROOT` | none | When set, every input, output and overlay must be inside this folder. |
| `MMP_MAGICK_MEMORY_MB`, `MMP_MAGICK_MAP_MB` | `256`, `512` | ImageMagick resource limits. |
| `MMP_TEST_OPS` | `0` | `1` enables the test ops. |

## Metrics

`GET /metrics`: `mmp_workers_busy`, `mmp_workers_max`, `mmp_requests_total`,
`mmp_responses_total{status="200|400|500|503|504"}`, `mmp_workers_started_total`, `mmp_workers_recycled_total`,
`mmp_workers_lost_total` (crashed or killed), `mmp_worker_rss_bytes{pid}` (RSS after the last job).

## Command line

```
media-processor [serve]   the HTTP server (default)
media-processor worker    one job per JSON line on stdin, one answer per line on stdout
media-processor version   the library versions
```

`worker` also takes a bare request, which is useful from a shell:

```shell
echo '{"input":"/data/a.mp4","ops":[{"op":"probe"}]}' | MMP_ROOT=/data media-processor worker
```

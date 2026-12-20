# media-processor

An HTTP service that converts and inspects media files: probe videos, transcode to MP4, make 9:16 story videos,
remux, take video thumbnails, make animated WebP, and make image thumbnails and normalized images.

The caller's main API is **one call for each upload**, `POST /v1/media/run` ([docs/media-api.md](docs/media-api.md)):
the service downloads the file (a signed URL, or a path), checks it, makes every output, uploads them (signed URLs,
or paths) and answers once. Every rule is in the request: the plans by type, the limits, the edits, the outputs and
their settings. The service has no business rule; core's rules as a request are in
[docs/media-run-core.md](docs/media-run-core.md). `POST /v1/process` is the low-level op API below.

**FFmpeg 8.1.4, libvips 8.18.2 and ImageMagick 7.1.2 are linked into one static executable** (`static-pie`, musl).
The container image is `FROM scratch` with that one file: no shared libraries, no shell, no other programs.

- **Isolated jobs.** Each job runs in a worker process with a memory limit. A crash, an out-of-memory or a timeout
  ends only that worker; the server answers with an error and starts a new worker.
- **No half-written files.** An output is written under a temporary name and renamed when the op succeeds.
- **Clean results.** Each answer is JSON: the result of each op, its peak memory and CPU time, and the library log
  in a separate field.
- **HDR to SDR.** HLG, HDR10 and Dolby Vision (profiles 5, 8.1 and 8.4) are tonemapped to BT.709. Dolby Vision
  profile 5 is converted on the CPU: no GPU is needed.
- **No metadata in outputs.** No location, title, chapters or stream tags.

Status: proof of concept. The ops, the isolation, leaks, memory use and output quality are tested (see
[docs/results.md](docs/results.md)). It is not yet used in production.

---

## Contents

- [Quick start](#quick-start)
- [How it works](#how-it-works)
- [API](#api)
  - [Endpoints](#endpoints)
  - [Request](#request)
  - [Video ops](#video-ops)
  - [Image ops](#image-ops)
  - [Response](#response)
  - [Status codes and errors](#status-codes-and-errors)
- [Supported formats](#supported-formats)
- [Configuration](#configuration)
- [Deployment](#deployment)
- [Monitoring](#monitoring)
- [Command line](#command-line)
- [Limits and known problems](#limits-and-known-problems)
- [Build from source](#build-from-source)
- [Tests](#tests)
- [Licence](#licence)
- [More documentation](#more-documentation)

---

## Quick start

No image is published. Build it (the first build compiles all C libraries and takes some time):

```shell
docker build -t media-processor .
```

The service reads and writes files by path. Put the input files in a folder, and give the service that folder:

```shell
mkdir -p data/out && chmod 777 data/out          # the service runs as user 10001
cp my-video.mov data/

docker run --rm -p 8086:8086 -e MMP_ROOT=/data -v "$PWD/data:/data" media-processor
```

Send a job:

```shell
curl -s localhost:8086/v1/process -H 'content-type: application/json' -d '{
  "input": "/data/my-video.mov",
  "ops": [
    {"op": "probe"},
    {"op": "transcode_mp4", "output": "/data/out/video.mp4", "crf": 23, "preset": "veryfast",
     "include_audio": true, "audio_stream": 1, "max_short_side": 720},
    {"op": "video_thumbnail", "output": "/data/out/thumb.png", "cover_time_ms": 1500, "width": 320}
  ]}'
```

`audio_stream` is the stream index of the audio track. Get it from `probe` (`audio_streams[].index`). Leave it out
for no audio.

---

## How it works

```
             HTTP                            one JSON line in, one JSON line out
 client ───► media-processor serve ───────► worker 1   (the same executable, "worker")
               - checks the request         worker 2   own process group, memory limit,
               - free worker, or 503        ...        CPU-time limit for each job
               - time limit, kill, restart  worker N
```

- At start, the server runs its own executable again `MMP_MAX_WORKERS` times as a worker. A worker starts the
  libraries once and then runs one job after the other.
- A request is **one input file and 1 to 16 ops**, run in order on that file. The server gives the request to a free
  worker. When all workers are busy, the server answers **503 at once**. It has no queue: the client retries, or a
  load balancer sends the request to another replica.
- The server kills a worker that goes past the time limit (504), and replaces a worker that crashes (500). It also
  replaces a worker after `MMP_WORKER_MAX_JOBS` jobs, or when the worker's memory after a job is above
  `MMP_WORKER_MAX_RSS_MB`.
- When the client closes the connection before the end, the job still runs to its end, and its outputs are
  complete.
- Files go in and out **by path**. The client and the service must share a file system (for example a volume in
  Kubernetes). There is no upload or download over HTTP.

Details: [docs/architecture.md](docs/architecture.md).

---

## API

There is **no authentication**. Run the service only on an internal network, and set `MMP_ROOT` so that it can only
read and write inside one folder.

### Endpoints

| Method and path | Use |
|---|---|
| `POST /v1/media/run` | One file, one call: the checks, every output and the uploads, with every rule in the request. See [docs/media-api.md](docs/media-api.md). |
| `POST /v1/process` | Run one job of ops. Body: a JSON request (at most 1 MB). |
| `GET /health` | Liveness and state: `{"ok": true, "version", "pid", "busy", "max_workers", "workers": [{"pid", "last": {"jobs", "rss_kb", "threads", "fds"}}]}` |
| `GET /metrics` | Prometheus metrics. See [Monitoring](#monitoring). |

### Request

```json
{
  "input": "/data/in/video.mov",
  "ops": [
    {"op": "probe"},
    {"op": "transcode_mp4", "output": "/data/out/video.mp4", "crf": 23, "preset": "veryfast", "include_audio": true,
     "audio_stream": 1, "max_short_side": 1080},
    {"op": "video_thumbnail", "output": "/data/out/video.png", "cover_time_ms": 1500, "width": 320}
  ]
}
```

Rules (a broken rule gives 400):

- `input`: an absolute path to an existing file. Symbolic links are resolved. With `MMP_ROOT`, the real path must be
  inside that folder.
- `ops`: 1 to 16 ops. They run in order on the same input. **When an op fails, the next ops do not run** (their
  result has `"skipped": true`).
- `output`: an absolute path. The folder must exist and be writable by the service (user 10001 in the image), and be
  inside `MMP_ROOT`. The file name must not start with `.`. An output must not be the input or the output of another
  op in the same request. An existing file is replaced.
- **The output format comes from the file extension** (`.mp4`, `.png`, `.webp`, `.jpg`, ...).
- Unknown fields are an error. A misspelt field name never goes through silently.
- **The caller's settings have no default** (CRF, preset, widths, quality, save options): a missing one is a 400.
  The tables mark the fields that can be left out as "optional".

Time limit of a request: the sum of the limits of its ops (in the tables below), at most `MMP_MAX_TIMEOUT_SECS`.

### Video ops

| op | Does | Fields | Limit |
|---|---|---|---|
| `probe` | Reads the container and all streams | — | 15 s |
| `decodes` | Decodes one stream to the end. Result: `decodes` (true or false) and `error`. The op itself stays `ok` | `stream`: FFmpeg stream specifier, for example `0:a:0` | 5 min |
| `transcode_mp4` | MP4: H.264 + AAC | `output`; `crf`; `preset`; `include_audio`; `max_short_side` (0 = no limit); `audio_stream` (optional; none = no audio); `crop`, `trim` (optional) | 20 min |
| `story_mp4` | 9:16 story MP4, with an optional crop and a PNG overlay | as `transcode_mp4`, plus `overlay` (optional, path of a PNG) | 20 min |
| `remux_mp4` | MP4 by stream copy (no video re-encode) | `output`; `audio_stream`, `reencode_audio`, `audio_channels` (all optional) | 5 min |
| `video_thumbnail` | PNG, `width` pixels wide | `output`; `width`; `cover_time_ms` (optional; none = first frame) | 2 min |
| `first_frame` | PNG of the first frame, full size | `output` | 2 min |
| `animated_webp` | Animated WebP from an animated GIF or a short video | `output`; `width` (0 = source width); `quality` | 5 min |
| `image_webp` | WebP from an image, with FFmpeg | `output`; `quality` | 2 min |

**`probe`** result:

- `format_name`, `duration_seconds`, `bit_rate`;
- `video`: the first video stream, or null; `audio_streams`: all audio streams; `streams`: all streams;
- each stream: `index`, `type`, `codec`, `profile`, `level`, `decodable` (this build has a decoder for it),
  `bit_rate`, `nb_frames`;
- video streams also: `width`, `height`, `display_width` and `display_height` (after rotation), `rotation` (clockwise
  degrees, from the `rotate` tag or the display matrix), `matrix_rotation` (the display matrix angle), `sar`
  (`"num:den"`), `pix_fmt`, `color_range`, `color_space`, `color_transfer`, `color_primaries`, `fps`,
  `attached_pic`, and `dolby_vision` (`profile`, `level`, `bl_compatibility_id`, `el_present`) when present;
- audio streams also: `sample_rate`, `channels`;
- `find_stream_info_error` when FFmpeg could not read all stream information.

Real example (a 1080p H.264 file, `streams` left out):

```json
{
  "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration_seconds": 29.95, "bit_rate": 3018957,
  "audio_streams": [],
  "video": {
    "index": 0, "type": "video", "codec": "h264", "profile": "High", "level": 40, "decodable": true,
    "width": 1920, "height": 1080, "display_width": 1920, "display_height": 1080,
    "rotation": null, "matrix_rotation": null, "sar": "1:1", "pix_fmt": "yuv420p",
    "color_range": "tv", "color_space": "bt709", "color_transfer": "unknown", "color_primaries": "bt709",
    "fps": 60.0, "nb_frames": 1797, "bit_rate": 3016612, "attached_pic": false
  }
}
```

**`transcode_mp4`** gives H.264 (x264, `crf` and `preset` as x264's), `yuv420p`, BT.709 colour tags, AAC audio from
`audio_stream` (when `include_audio` is true), `moov` at the start of the file (faststart), and no metadata or
chapters. The video is:

1. turned upright (rotation applied);
2. scaled to square pixels and an even size;
3. scaled down so that the short side is at most `max_short_side` (never scaled up);
4. converted to BT.709: HLG and PQ (HDR10) sources are tonemapped (`zscale` + `tonemap=hable`); Dolby Vision
   profile 5 is first converted to HDR10 on the CPU.

Result: `filter` (the FFmpeg filter string), `dolby_vision_p5` (true when the profile 5 conversion ran), and the
[output fields](#response).

**`story_mp4`** makes a 9:16 video for a story. The canvas is the smallest 9:16 box that holds the source, at most
1080 × 1920 (and at most `max_short_side` wide when it is set). The steps:

1. crop: `crop` is `{"left", "top", "width", "height"}` as fractions (0 to 1) of the upright picture;
2. scale into the canvas (never stretched);
3. colour conversion as in `transcode_mp4`;
4. pad with black to the canvas;
5. the `overlay` PNG (for example text and stickers) is scaled to the canvas and laid on top. A one-frame PNG stays
   to the end of the video.

Result: `canvas` (`"W:H"`), `filter_complex`, and the output fields.

**`remux_mp4`** copies the video stream into MP4 (faststart, no metadata). Audio from `audio_stream` is copied, or
re-encoded to AAC with `reencode_audio`; `audio_channels` above 2 gives a stereo downmix when it is re-encoded. Only
codecs that MP4 can hold by stream copy work (for example H.264, HEVC, AV1). It fails when the output has no video
stream.

**`video_thumbnail`** takes the frame at `cover_time_ms`. When that time is after the end, it takes the last frame;
when that fails, the first frame. Square pixels; HDR sources are tonemapped. Result: `frame` = `"cover"`, `"last"` or
`"first"`.

**`first_frame`**: the first frame as PNG, full size, square pixels, HDR tonemapped.

**`animated_webp`**: `scale=width:-1`, no audio, `libwebp`, endless loop, `quality` 0 to 100. Animated WebP cannot be an
input of this op (FFmpeg cannot decode it).

**`image_webp`**: one image to WebP, quality 80, with FFmpeg.

### Image ops

| op | Library | Does | Fields | Limit |
|---|---|---|---|---|
| `vips_header` | libvips | Reads the image header | — | 15 s |
| `thumbnail` | libvips | Shrinks to a width, auto-rotates, converts to sRGB | `output`; `width`; `save` (save options, for example `Q=80,keep=none`; can be empty); `import_srgb` | 2 min |
| `magick_normalize` | ImageMagick | Reads, auto-orients, shrinks into a square box, sRGB, strips metadata, writes | `output`; `cap` (box size in pixels); `jpeg_size` (read hint for big JPEGs, for example `"4096x4096"`) | 2 min |

- **`vips_header`** result: `width`, `height`, `bands`, `has_alpha`, `orientation` (EXIF, or null), `loader`.
- **`thumbnail`**: like `vips thumbnail <in> <out>[<save>] <width> --size down --export-profile srgb` (plus
  `--import-profile srgb` with `import_srgb`). Never scales up. The height follows the aspect ratio. Result: the
  `vips_header` fields of the output, and the output fields.
- **`magick_normalize`**: the image fits in `cap` × `cap` (never scaled up). Result: `source_format`,
  `source_width`, `source_height`, `width`, `height`, and the output fields. Use it for images that libvips cannot
  read (for example BMP).

Real example (a 3024 × 4032 HEIC photo):

```json
{"op": "vips_header", "ok": true, "result": {"width": 3024, "height": 4032, "bands": 3, "has_alpha": false, "orientation": null, "loader": "heifload"}}
{"op": "thumbnail", "ok": true, "result": {"width": 1080, "height": 1440, "bytes": 120270, "output": "/data/out/thumb.webp", ...}}
{"op": "magick_normalize", "ok": true, "result": {"source_format": "HEIC", "source_width": 3024, "source_height": 4032, "width": 1536, "height": 2048, "bytes": 718981, "output": "/data/out/norm.jpg"}}
```

### Response

HTTP 200 when the job ran, **also when an op failed**. Always check `ok`.

Real example (probe left out):

```json
{
  "ok": true,
  "pid": 1,
  "elapsed_ms": 102613,
  "versions": {"ffmpeg": "n8.1.4"},
  "results": [
    {"op": "probe", "ok": true, "ms": 4, "mem": {...}, "result": {...}},
    {"op": "transcode_mp4", "ok": true, "ms": 27234,
     "mem": {"rss_before_kb": 18364, "peak_rss_kb": 120456, "rss_after_kb": 23748, "cpu_ms": 133309},
     "result": {"filter": "...", "dolby_vision_p5": false, "output": "/data/out/video.mp4", "bytes": 59645377,
                "output_info": {"format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration_seconds": 596.48,
                                "width": 960, "height": 540, "video_codec": "h264", "pix_fmt": "yuv420p",
                                "color_transfer": "bt709", "audio_codec": "aac"}}},
    {"op": "video_thumbnail", "ok": true, "ms": 42, "mem": {...},
     "result": {"frame": "cover", "output": "/data/out/thumb.png", "bytes": 29284, "output_info": {...}}}
  ],
  "log": ["WARN FFmpeg: ..."],
  "worker": {"pid": 1, "jobs": 1, "rss_kb": 25116, "threads": 1, "fds": 5}
}
```

| Field | Meaning |
|---|---|
| `ok` | All ops succeeded. |
| `results[]` | One entry for each op, in order: `op`, `ok`, `ms` (wall time), and `result` or `error`. `skipped: true` for ops after a failed op. |
| `results[].mem` | `rss_before_kb`, `peak_rss_kb` (peak memory of this op), `rss_after_kb`, `cpu_ms` (CPU time of all threads during the op). |
| Output fields | Every op that writes a file adds `output`, `bytes`, and for FFmpeg outputs `output_info` (a probe of the output). |
| `log` | Warnings and errors of the libraries for this job (at most 500 lines). Never mixed into `result`. |
| `versions` | The libraries that this worker has started. |
| `worker` | The worker after this job: `pid`, `jobs` done, `rss_kb`, `threads`, `fds` (open files). |
| `pid`, `elapsed_ms` | The worker's process id and the wall time of the whole job. |

Example of a failed op (`audio_stream` names a stream that does not exist):

```json
{
  "ok": false,
  "results": [
    {"op": "probe", "ok": true, "...": "..."},
    {"op": "transcode_mp4", "ok": false, "ms": 11, "error": "setup: Open output error: Stream map '0:1' matches no streams;"},
    {"op": "video_thumbnail", "ok": false, "skipped": true}
  ],
  "log": ["WARN Stream map '0:1' matches no streams. ..."]
}
```

### Status codes and errors

| Status | When | What the client does |
|---|---|---|
| 200 | The job ran. | Check `ok` and each `results[].ok`. |
| 400 | Bad JSON, an unknown field, a bad or missing path, a path outside `MMP_ROOT`, 0 or more than 16 ops, a duplicate output. `error` says what. | Fix the request. Do not retry. |
| 500 | The worker died: a crash, out of memory (often SIGSEGV or SIGABRT), or the CPU-time limit (SIGXCPU; a backstop at the time limit × the CPUs + 30 s). `error` names the signal; `log` has the last lines of the worker's error output. | The input is probably too big or damaged. Retry at most once. |
| 503 | All workers are busy. Header `Retry-After: 1`. | Retry after a short wait (with backoff), or send to another replica. |
| 504 | The job went past its time limit, and the worker was killed. | Do not retry the same job without a change (it will time out again). |

The 500 and 504 bodies have `"ok": false`, `error`, `pid` and `elapsed_ms`, and no `results`. Every non-200 body
also has `status` (`bad_request` for a 400, `retry` for the others) and `retryable`; a 500 has `reason:
"WORKER_DIED"` and a 504 `reason: "TIMEOUT"`. Outputs of ops that
completed before the failure stay on disk; the temporary file of the op that was running is removed.

---

## Supported formats

What this build can read and write. Other formats fail with an error in the op result.

| | Read | Write |
|---|---|---|
| Video (FFmpeg) | The FFmpeg 8.1 native decoders: H.264, HEVC (including 10 bit and Dolby Vision 5, 8.1, 8.4), VVC, VP8, VP9, AV1 (dav1d), MPEG-1/2/4, ProRes, DNxHD, MJPEG, DV, Theora, WMV, FLV, H.263 and others; containers MP4, MOV, MKV, WebM, AVI, TS, OGG, FLV, raw streams and others | MP4 (H.264 + AAC), PNG, WebP, animated WebP |
| Audio (FFmpeg) | AAC, MP3, Opus, Vorbis, FLAC, AC-3, E-AC-3, PCM, ALAC and others (native decoders) | AAC (in MP4) |
| Images (libvips) | JPEG, PNG, WebP, GIF, HEIC and AVIF (libheif), PPM/PGM/PFM | JPEG, PNG, WebP |
| Images (ImageMagick) | JPEG, PNG, WebP, GIF, HEIC, BMP and the other built-in ImageMagick formats | JPEG, PNG, WebP |

Not in this build: TIFF, JPEG XL, JPEG 2000, AVIF image sequences (`.avifs`) in libvips, writing HEIC or AVIF, and
decoding animated WebP with FFmpeg. AVIF still images are not tested.

---

## Configuration

Environment variables:

| Variable | Default | Meaning |
|---|---|---|
| `MMP_LISTEN` | `0.0.0.0:8086` | Listen address. |
| `MMP_ROOT` | none | When set, every input, output and overlay must be inside this folder. **Set it in production.** |
| `MMP_MAX_WORKERS` | `4` | Number of workers = jobs at the same time. One more request gets 503. |
| `MMP_WORKER_THREADS` | `2` | Threads of each stage of a job (decoder, filters, encoder, libvips). The stages run at the same time, so one job uses more cores than this: a 4K HEVC transcode at 2 threads uses about 4 cores. |
| `MMP_WORKER_MEMORY_MB` | `3072` | Memory limit of each worker (address space, `RLIMIT_AS`). 0 = no limit. |
| `MMP_WORKER_MAX_JOBS` | `500` | A worker is replaced after this many jobs. 0 = never. |
| `MMP_WORKER_MAX_RSS_MB` | `1024` | A worker is replaced when its memory after a job is above this. 0 = never. |
| `MMP_MAX_TIMEOUT_SECS` | `3600` | Upper limit of the time of one request (`time_limit_seconds` of a media call). |
| `MMP_MAGICK_MEMORY_MB`, `MMP_MAGICK_MAP_MB` | `256`, `512` | ImageMagick memory limits. |
| `MMP_WORK_DIR` | `TMPDIR` (`/tmp`) | The work folders of `/v1/media/run`: the downloaded input and the outputs before their upload. Size it for the largest input plus its outputs, for each worker. |
| `MMP_CA_FILE` | none | A PEM file of root certificates that replaces the built-in Mozilla roots, for a private CA. Put the public roots in it too when both are needed. |
| `MMP_TEST_OPS` | `0` | `1` turns on the test ops `test_crash`, `test_sleep` (`secs`) and `test_alloc` (`mb`). For tests only. |

---

## Deployment

**Resources.** Set the memory to `MMP_MAX_WORKERS × MMP_WORKER_MEMORY_MB` plus about 100 MB (default: 4 × 3 GB).
Set a CPU limit on the container: a worker cannot be limited to a number of cores, so the pod limit is the real
limit. Measured on a 16-core machine (mixed 720p to 4K videos, transcode to 1080): 4 workers × 2 threads used 96 % of
the CPU; more workers gave little more and used much more memory. A good start: **1 worker for each 4 cores**.

**Memory of one op** (measured peaks): a transcode to 1080 needs up to about 130 MB for 720p sources, 500 MB for
1080p, 900 MB for 4K and 1.4 GB for 8K. Full-size outputs of 8K HDR sources can need more than 3 GB and then fail
(see [Limits](#limits-and-known-problems)).

**Throughput** (same measurement): about 15 minutes of mixed video converted for each core and hour. Short 720p files
are much cheaper; 4K files are much more expensive. Measure on your own nodes with `tests/throughput.py`.

**Shutdown.** On SIGTERM the server stops taking requests and lets the running requests end. Set
`terminationGracePeriodSeconds` to the longest job you expect.

Kubernetes example:

```yaml
apiVersion: apps/v1
kind: Deployment
metadata: {name: media-processor}
spec:
  replicas: 2
  selector: {matchLabels: {app: media-processor}}
  template:
    metadata: {labels: {app: media-processor}}
    spec:
      terminationGracePeriodSeconds: 1200
      securityContext: {runAsUser: 10001, runAsGroup: 10001, fsGroup: 10001, runAsNonRoot: true}
      containers:
        - name: media-processor
          image: registry.example.com/media-processor:0.2.0
          ports: [{containerPort: 8086}]
          env:
            - {name: MMP_ROOT, value: /data}
            - {name: MMP_MAX_WORKERS, value: "4"}
            - {name: MMP_WORKER_THREADS, value: "2"}
          resources:
            requests: {cpu: "8", memory: 12Gi}
            limits: {cpu: "16", memory: 13Gi}
          readinessProbe: {httpGet: {path: /health, port: 8086}, periodSeconds: 5}
          livenessProbe: {httpGet: {path: /health, port: 8086}, periodSeconds: 10}
          securityContext: {readOnlyRootFilesystem: true, allowPrivilegeEscalation: false, capabilities: {drop: [ALL]}}
          volumeMounts:
            - {name: media, mountPath: /data}
            - {name: tmp, mountPath: /tmp}
      volumes:
        - {name: media, persistentVolumeClaim: {claimName: media}}
        - {name: tmp, emptyDir: {}}
```

Add a network policy so that only your backend can reach port 8086: the service has no authentication.

---

## Monitoring

`GET /metrics` (Prometheus text format):

| Metric | Meaning |
|---|---|
| `mmp_workers_busy`, `mmp_workers_max` | Busy workers, and the number of workers |
| `mmp_requests_total` | Requests received |
| `mmp_responses_total{status}` | Answers by status: 200, 400, 500, 503, 504 |
| `mmp_workers_started_total` | Workers started (at start, and to replace lost or recycled workers) |
| `mmp_workers_recycled_total` | Workers replaced after `MMP_WORKER_MAX_JOBS` or `MMP_WORKER_MAX_RSS_MB` |
| `mmp_workers_lost_total` | Workers that crashed or were killed |
| `mmp_worker_rss_bytes{pid}` | Memory of each worker after its last job |

Alert on a rise of `mmp_responses_total{status="500"}`, `{status="504"}` and `mmp_workers_lost_total`. Many 503
answers mean that there are too few workers or replicas.

The server writes its own log and the error output of the workers (prefixed `[worker <pid>]`) to stderr.

---

## Command line

```
media-processor [serve]   the HTTP server (default)
media-processor worker    one job for each JSON line on stdin, one answer for each line on stdout
media-processor version   the library versions, as JSON
```

The worker mode is useful in scripts and for tests, with no server:

```shell
echo '{"input":"/data/a.mp4","ops":[{"op":"probe"}]}' \
  | docker run --rm -i -e MMP_ROOT=/data -v "$PWD/data:/data" media-processor worker
```

---

## Limits and known problems

- **No authentication**, and files only by path (no HTTP upload or download, no presigned URLs).
- **8K at full size** (transcode with no `max_short_side`, `first_frame`) of HDR sources needs more than 3 GB and fails
  with a memory error. A transcode to 1080 of the same files works.
- **Dolby Vision profile 5 is slow**: about 5 × the video length for 1080p. A 1080p profile 5 video longer than about
  3 minutes does not finish in the limits.
- `remux_mp4` works only for codecs that MP4 can hold by stream copy.
- x86_64 only. aarch64 is not tested.

All gaps, with the measurements: [docs/decisions.md](docs/decisions.md#known-gaps).

---

## Build from source

Everything builds in Docker; you need no local toolchain:

```shell
docker build -t media-processor .                 # the image: /mmp in FROM scratch
docker build --target cstack -t mmp-cstack .      # the C libraries and the ffmpeg/ffprobe CLI (for the tests)

# the executable alone
id=$(docker create media-processor) && docker cp "$id":/mmp ./media-processor && docker rm "$id"
```

The Dockerfile builds x264, zimg, dav1d, FFmpeg, libffi, libexif, libheif, libvips and ImageMagick from source into
one prefix, then the Rust program (axum, ez-ffmpeg) for `x86_64-alpine-linux-musl`. The build runs the unit tests.
Versions, flags and notes: [docs/build.md](docs/build.md).

---

## Tests

The service was tested with **565 real-world sample files (4.4 GB)** from public test collections (PhotoPrism,
Jellyfin, the Kodi samples page, Android, BBC), and with 164 random files with damaged copies:

- **409 videos**: H.264 (108), HEVC (63), VP9 (43), VP8 (36), AV1 (32), VVC (20), and Theora, MPEG-1/2/4, AVS2,
  MagicYUV, DV, H.261, H.263 and others, in MP4, WebM, MKV, MOV, AVI, TS, OGG and raw streams. From 40 × 23 to 8K;
  8 and 10 bit, 4:2:0, 4:2:2 and 4:4:4; rotated and non-square pixels; HDR10, HDR10+ and Dolby Vision 5, 8.1 and 8.4;
  also damaged, truncated and frame-less files.
- **149 images** in about 25 formats: JPEG, PNG, WebP, HEIC, AVIF, GIF, BMP, TIFF, JPEG XL, JPEG 2000, PSD, EXR and
  others, up to 12,000 × 6,000.
- **7 audio files**: AAC and MP3.

Most samples are short test clips (median 2.7 s); the Jellyfin clips are 30 s at 1080p, 4K and 8K. The files are
not in the repository: [docs/samples.md](docs/samples.md) lists the sources and how to download them.

On these files: 9,500 soak requests (one worker crash, on an 8K file, fixed since; no leak), a memory and CPU measurement of 3,802 ops, a
throughput test, and an output check (codec, size, aspect ratio, colour, duration, SSIM against the source) on the
most difficult videos. Results: [docs/results.md](docs/results.md).

Run the tests:

```shell
docker build --target cstack -t mmp-cstack .
tests/make-media.sh /tmp/media                      # small test files with known traits
tests/e2e.sh media-processor /tmp/media             # every op, plus crash, memory, timeout and busy handling
tests/objstores.sh up /tmp/stores                   # MinIO and a GCS fake, with TLS
python3 tests/media_run.py media-processor /tmp/media /tmp/stores   # /v1/media/run with signed URLs
tests/objstores.sh down
```

Soak (leak) test, memory test, throughput test and output-quality check: [docs/testing.md](docs/testing.md).

---

## Licence

The executable links x264 (GPL 2 or later) and libheif and libde265 (LGPL 3) statically. So **the executable is
under the GPL 3 or later** when you give it to other parties. Running it as an internal service is not distribution.
The Dolby Vision profile 5 code is a port of libplacebo (LGPL 2.1 or later). All library licences:
[docs/build.md](docs/build.md#libraries).

---

## More documentation

| Document | Content |
|---|---|
| [docs/architecture.md](docs/architecture.md) | Process model, worker, filters, Dolby Vision profile 5, threads, memory, source map |
| [docs/api.md](docs/api.md) | The API reference in more detail |
| [docs/build.md](docs/build.md) | Dockerfile stages, library versions and licences, static-link notes |
| [docs/testing.md](docs/testing.md) | All tests and how to run them |
| [docs/samples.md](docs/samples.md) | The test media: sources, counts, codecs, formats, how to download them |
| [docs/results.md](docs/results.md) | Measured results: leaks, crashes, memory, CPU, throughput, output quality |
| [docs/decisions.md](docs/decisions.md) | Assumptions, design decisions, known gaps, open questions |
| [spikes/ez-ffmpeg/RESULTS.md](spikes/ez-ffmpeg/RESULTS.md) | The first spike: ez-ffmpeg in a static binary, compared with the `ffmpeg` CLI |

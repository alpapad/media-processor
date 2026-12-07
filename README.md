# media-processor

An HTTP service for the media work of the core backend: probe, transcode to MP4, story video, remux, video
thumbnails, animated WebP, image thumbnails and image normalization.

**FFmpeg 8.1.4, libvips 8.18.2 and ImageMagick 7.1.2 are linked into one static executable** (`static-pie`, musl).
The container image is `FROM scratch` with that one file: no shared libraries, no shell, no other programs.

Status: proof of concept on branch `static-binary`. It does all of core's media ops, with tests for isolation,
leaks, memory and output quality. Not in production yet.

## How it works, in short

- The server (axum) keeps a pool of worker processes: the same executable, run again as `worker`. Each worker has
  its own process group and a memory limit (`RLIMIT_AS`).
- A request is one input file and 1 to 16 ops. The server gives it to a free worker as one JSON line. The worker
  runs the ops with the linked libraries and answers one JSON line: the result of each op, its peak memory and CPU
  time, and the library log.
- A crash, an out-of-memory or a timeout ends only that worker (500 or 504). The server starts a new one. When all
  workers are busy, the server answers 503 at once (no queue).
- Outputs are written under a temporary name and renamed when the op succeeds: no half-written files.
- Video filters are core's, with some fixes: square pixels, scale before the colour conversion, HDR tonemap for
  pictures, and Dolby Vision profile 5 converted on the CPU (no GPU needed).

## Quick start

```shell
docker build -t media-processor .
docker run -p 8086:8086 -e MMP_ROOT=/data -v "$PWD/data:/data" media-processor

curl -s localhost:8086/v1/process -H 'content-type: application/json' -d '{
  "input": "/data/in/video.mov",
  "ops": [
    {"op": "probe"},
    {"op": "transcode_mp4", "output": "/data/out/video.mp4", "audio_stream": 1, "max_short_side": 1080},
    {"op": "video_thumbnail", "output": "/data/out/video.png", "cover_time_ms": 1500}
  ]}'
```

Pod sizing: memory = `MMP_MAX_WORKERS × MMP_WORKER_MEMORY_MB` (default 4 × 3 GB) plus a small margin; limit the CPU
of the pod (one job uses more cores than `MMP_WORKER_THREADS`); `terminationGracePeriodSeconds` = the longest job.

## Documentation

| Document | Content |
|---|---|
| [docs/architecture.md](docs/architecture.md) | What it is and why, process model, worker, the ops and filters, Dolby Vision profile 5, threads, memory, source map |
| [docs/api.md](docs/api.md) | Endpoints, request, every op with its fields and defaults, response, status codes, settings, metrics, command line |
| [docs/build.md](docs/build.md) | Dockerfile stages, libraries with versions and licences, static-link notes, licence |
| [docs/testing.md](docs/testing.md) | Unit, end-to-end, soak, memory, throughput and output-check tests; sample media |
| [docs/results.md](docs/results.md) | Test results with dates and commits: leaks, crashes, memory, CPU, output quality, profile 5 |
| [docs/decisions.md](docs/decisions.md) | Assumptions, design decisions, differences from core, known gaps, open questions |
| [spikes/ez-ffmpeg/RESULTS.md](spikes/ez-ffmpeg/RESULTS.md) | The first spike: ez-ffmpeg in a static binary, compared with the `ffmpeg` CLI |

## Licence note

x264 (GPL 2 or later) and libheif and libde265 (LGPL 3) are linked statically, so the executable is under the GPL 3
or later when it is given to other parties. An internal service is not distribution. Details: [docs/build.md](docs/build.md#licence).

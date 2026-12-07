# media-processor (PoC)

An HTTP server for the media work of the core backend. ffmpeg (libavformat/libavcodec/libavutil), libvips and
ImageMagick 6 (MagickWand) are **linked** into one binary, and **each request runs in its own forked process**.

- **No crates.** Only the Rust standard library and the system C libraries. `build.rs` runs `pkg-config` and `cc`
  itself. `src/shim.c` is the only C code: it reads the ffmpeg structs, so Rust never depends on their layout,
  and it keeps the ffmpeg log in a buffer.
- **Fork per request.** The server process has one thread and never starts a media library. It accepts a
  connection and forks; the child starts the libraries it needs, does the work, writes the JSON response and
  ends. A crash, an out-of-memory or a timeout ends only that child; the server answers 500 or 504.
- **Clean output.** The result is JSON on the socket. The ffmpeg warnings are in `log`, never mixed with the
  data (the bug of `FfmpegRunner.probeDimensionsAndRotation`).

## Build and run

```shell
docker build -t media-processor:poc .
docker run -p 8086:8086 -e MMP_ROOT=/data -v "$PWD/data:/data" media-processor:poc
```

The image is Ubuntu 24.04, as the core backend: ffmpeg 6.1.1, libvips 8.15.1, ImageMagick 6.9.12.

## API

`GET /health` → `{"ok":true,"pid":..}`

`POST /v1/process`: one input file, 1 to 16 operations in order.

```json
{
  "input": "/data/photo.jpg",
  "ops": [
    {"op": "probe"},
    {"op": "vips_header"},
    {"op": "thumbnail", "output": "/data/out/photo-1080.webp", "width": 1080, "save": "Q=80,strip", "import_srgb": false},
    {"op": "magick_normalize", "output": "/data/out/photo.png", "cap": 4096, "jpeg_size": "2016x1512"}
  ]
}
```

| op | Library | What it does |
|---|---|---|
| `probe` | libavformat | Container (format, duration, bit rate) and every stream (codec, size, rotation, pixel format, colour transfer and primaries, frames, frame rate, sample rate, channels). `video` has the fields of core's `probeDimensionsAndRotation`. |
| `vips_header` | libvips | Width, height, bands, alpha, EXIF orientation, loader. Reads the header only. |
| `thumbnail` | libvips | core's `vips thumbnail`: shrink-on-load, auto-orient, never upscale, export profile sRGB (import sRGB optional), saved with the `save` options. |
| `magick_normalize` | MagickWand | core's ImageMagick fallback: `-auto-orient -resize CxC> -colorspace sRGB -strip`, with the memory and map limits and the optional `jpeg:size` hint. |

Response: `ok`, `pid` of the worker, `elapsed_ms`, `versions` of the started libraries, `results` (one for each op,
with `ok`, `ms` and `result` or `error`) and `log` (ffmpeg warnings and errors).

Status: 200 (see `ok` of each op), 400 (bad request or path), 500 (the worker crashed or ran out of memory),
504 (timeout: the worker and its process group were killed).

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `MMP_LISTEN` | `0.0.0.0:8086` | Address |
| `MMP_MAX_WORKERS` | `4` | Workers at the same time; more connections wait |
| `MMP_TIMEOUT_SECS` | `120` | Time of a request, then the worker is killed |
| `MMP_WORKER_MEMORY_MB` | `2048` | Address space of a worker (`RLIMIT_AS`); 0 = no limit |
| `MMP_WORKER_CPU_SECS` | `300` | CPU time of a worker (`RLIMIT_CPU`) |
| `MMP_ROOT` | none | When set, every input and output must be inside this folder |
| `MMP_VIPS_CONCURRENCY` | `2` | libvips threads (a request can set `vips_concurrency`) |
| `MMP_MAGICK_MEMORY_MB`, `MMP_MAGICK_MAP_MB` | `256`, `512` | ImageMagick resource limits |
| `MMP_TEST_OPS` | `0` | `1` adds `test_crash`, `test_sleep` and `test_alloc`, to show the isolation |

## Not in the PoC

Video transcoding (libavcodec/libavfilter), HEIC test files, the `vips stats` and `flatten` steps, metrics,
keep-alive connections, aarch64 checks of the hand-written system call values.

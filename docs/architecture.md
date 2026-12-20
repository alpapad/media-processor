# Architecture

## What this is

media-processor is an HTTP service that does the media work of the core backend: probe, transcode to MP4,
story video, remux, video thumbnails, animated WebP, image thumbnails and image normalization.

The core backend does this work today with external programs (`ffmpeg`, `ffprobe`, `vips`, `vipsheader`, `magick`),
one process for each command. This service does the same work with the libraries linked into **one static
executable**:

- FFmpeg 8.1.4 (with x264, zimg, dav1d, libwebp), through [ez-ffmpeg](https://github.com/YeautyYE/ez-ffmpeg) and
  `ffmpeg-sys-next`;
- libvips 8.18.2 (with libheif, libde265, libexif, lcms2, libjpeg-turbo, libpng, libwebp);
- ImageMagick 7.1.2 (MagickWand).

The executable is `static-pie`, linked against musl. The container image is `FROM scratch` with that one file and an
empty `/tmp`. There are no shared libraries, no shell and no other programs in the image.

Why:

- **One artifact.** The library versions are fixed at build time. The image is small, and it has no package
  manager, shell or programs that an attacker can use.
- **Isolation.** A crash, an out-of-memory or a hang in a media library ends only one worker process. The server
  stays up.
- **Clean results.** The library logs go into `log`. They never mix with the JSON result (core's
  `FfmpegRunner.probeDimensionsAndRotation` parses a stdout that can contain warnings).
- **Measurements.** Each op reports its peak memory and CPU time.

## Process model

```
            HTTP (axum, tokio)                     JSON lines on stdin / stdout
 caller ──► media-processor serve ─────────► worker 1  (same executable, "worker")
                │  - validates the request          worker 2     own process group
                │  - takes a free worker or 503     ...          RLIMIT_AS, RLIMIT_CORE = 0
                │  - time limit, kill, restart      worker N     RLIMIT_CPU set for each job
                └─ /health, /metrics
```

- At start, the server runs its own executable again `MMP_MAX_WORKERS` times with the argument `worker`. Each
  worker runs in its own process group, with `RLIMIT_AS` = `MMP_WORKER_MEMORY_MB` and no core files. The limits are
  set between `fork` and `exec` (only `setrlimit`, which is async-signal-safe).
- The server never calls a media library. It only does HTTP, JSON and process control.
- **No queue.** When all workers are busy, the server answers 503 with `Retry-After: 1` at once. The caller retries,
  or the load balancer sends the request to another replica.
- **One job, one worker.** The server writes the job as one JSON line to the worker's stdin, and reads one JSON line
  from the worker's stdout.
- **Time limit.** The request gets the sum of the time limits of its ops (core's limits), at most
  `MMP_MAX_TIMEOUT_SECS`. After that time, the server kills the worker's whole process group (FFmpeg, libvips and
  ImageMagick threads included), answers 504, and starts a new worker.
- **Crash.** When the worker closes stdout with no answer, the server reads its exit status, answers 500 with the
  signal name and the last lines of the worker's stderr, and starts a new worker.
- **Recycling.** After each job the worker reports its job count, RSS, threads and open files. The server replaces
  the worker after `MMP_WORKER_MAX_JOBS` jobs, or when its RSS is above `MMP_WORKER_MAX_RSS_MB`. The old worker gets
  EOF on stdin and exits.
- **Caller goes away.** The job runs in its own tokio task. When the caller closes the connection (for example its
  own HTTP timeout), axum drops the handler, but the job runs to its end, renames its outputs and gives the worker
  back. Nothing half-written stays behind.
- **Shutdown.** On SIGTERM or Ctrl-C, the server stops taking new connections and waits for the open requests
  (axum graceful shutdown). Then it closes the idle workers. Set Kubernetes' `terminationGracePeriodSeconds` to the
  longest job. Not verified: a job whose caller already went away has no open request, so the shutdown does not
  wait for it.

## Inside a worker

`src/worker.rs`:

1. It duplicates fd 1 for the protocol and points fd 1 to stderr. A library that prints to stdout cannot break the
   protocol.
2. It installs the log capture (`src/logcap.rs`): FFmpeg's messages (through ez-ffmpeg and the `log` crate) and the
   service's own warnings go into a buffer of at most 500 lines. The job returns them as `log`.
3. FFmpeg starts at once. libvips and ImageMagick start when the first op needs them. They then stay started for
   the life of the worker.
4. For each job:
   - it sets `RLIMIT_CPU` to "CPU used so far + job time limit × `MMP_WORKER_THREADS` + 30 s";
   - for each op: it resets the kernel's peak RSS (`5` into `/proc/self/clear_refs`), runs the op, then reads
     `VmHWM` (peak) and `getrusage` (CPU time). This gives `mem` in each op result;
   - an op that writes a file writes `.mmp-<pid>-<name>`, and renames it to `<name>` only when the op succeeds;
   - when an op fails, the next ops are skipped.
5. It writes the answer with its own state (`jobs`, `rss_kb`, `threads`, `fds`).

The libvips operation cache is off (`vips_cache_set_max(0)`). A worker keeps no image between jobs, and never
answers with an older file at the same path.

## The ops

The ops copy core's commands. [api.md](api.md) lists each op, its fields and defaults, and the core method that it
replaces.

### FFmpeg (`src/ff.rs`)

- **Probe** reads the FFmpeg structs directly with `ffmpeg-sys-next` (`avformat_open_input`,
  `avformat_find_stream_info`) in one pass: streams, codecs, decoders, size, rotation (rotate tag and display
  matrix), sample aspect ratio, colour tags, frame rate, audio, and the Dolby Vision configuration record.
- **Transcode, story, remux, thumbnails, WebP** run FFmpeg's own pipeline through ez-ffmpeg
  (`FfmpegContext` with `Input`, `Output` and a filter string). FFmpeg does the auto-rotation, the audio framing,
  the timestamps and the faststart move, as the `ffmpeg` CLI does.
- The filter strings are built from the probe, as core builds them, with the changes in
  [decisions.md](decisions.md#differences-from-core).

Video filter order (transcode):

1. square pixels and an even size (`scale` by the sample aspect ratio of the probe, then `setsar=1`);
2. the short-side cap (`max_short_side`), never an upscale;
3. the colour filter: HLG or PQ → `zscale` to linear, `tonemap=hable`, BT.709; an unknown colour tag →
   `colorspace=all=bt709:iall=bt709`; else `colorspace=bt709`.

Story graph: square pixels, crop, scale into the canvas, colour, pad, `setsar=1`, `yuv420p`, then the PNG overlay.

Pictures (`video_thumbnail`, `first_frame`): square pixels, and for HDR sources the same tonemap as the video ops.

### libvips (`src/vips.rs`)

C calls to `vips_image_new_from_file`, `vips_thumbnail` and the save functions. `thumbnail` is core's `vips
thumbnail`: shrink on load, auto-rotate, ICC to sRGB, never upscale.

### ImageMagick (`src/magick.rs`)

MagickWand calls: read, auto-orient, shrink into `cap` × `cap`, sRGB, strip, write. The resource limits are
`MMP_MAGICK_MEMORY_MB` and `MMP_MAGICK_MAP_MB`. The configuration is built into the binary (no XML files). There are
no delegates that start other programs. `build.rs` reads the ImageMagick enum values from the real headers, so they
always agree with the linked version.

## Dolby Vision profile 5

Profile 5 has no backward compatible base layer. The decoded planes are IPT-PQ-c2, not Y'CbCr. Only the RPU (the
Dolby Vision metadata of each frame) converts them to normal colour. Without the conversion, the output has purple
and green colours. Upstream FFmpeg applies the RPU only in `vf_libplacebo`, which needs Vulkan (a GPU). The
production cluster has no GPU, so this service does the conversion on the CPU.

How (`src/dovi.rs`, `src/dovi_shim.c`):

1. The probe reads the stream's Dolby Vision configuration record (`AV_PKT_DATA_DOVI_CONF`). Only profile 5 turns
   on the conversion.
2. `open_video` adds an ez-ffmpeg frame filter (`Input::add_frame_pipeline`) between the decoder and the filter
   graph.
3. For each frame, the C shim reads `AV_FRAME_DATA_DOVI_METADATA` with FFmpeg's own headers (there are no Rust
   bindings for `dovi_meta.h`), and scales the values as libplacebo's `pl_map_dovi_metadata` does.
4. The Rust code is a port of libplacebo (commit 7454763) `pl_shader_dovi_reshape` and the Dolby Vision decode:
   - reshape each component: polynomial (order ≤ 2) or MMR (order ≤ 3) by pivot range;
   - YCC → L'M'S' matrix with offset;
   - PQ EOTF, then `LMS → BT.2020 × rgb_to_lms`, then the inverse PQ;
   - BT.2020 non-constant-luminance Y'CbCr, limited range, chroma averaged back to 4:2:0.

   It writes the result in place into the `yuv420p10le` frame, tags the frame BT.2020 / PQ, and removes the Dolby
   Vision side data. The filter graph then sees a normal HDR10 frame and uses the HDR tonemap.
5. Speed: lookup tables for the PQ curves and for the polynomial-only components; the frame is cut into bands that
   run on `MMP_WORKER_THREADS` threads.

Results: [results.md](results.md#dolby-vision-profile-5).

Limits (from the code):

| Case | What happens |
|---|---|
| Stream with no configuration record (for example a raw `.hevc` file) | Not detected. Wrong colours, as before. |
| Frame format not `yuv420p10le`, or `bl_bit_depth` not 10 | One warning in `log`; the frames are left as they are (wrong colours). |
| Frames before the first RPU | One warning; left as they are. After that, the last RPU is used for frames without an RPU. |
| RPU with no display-management metadata | Not verified. FFmpeg's fix for the default matrix in that case (commit 5986d30314) is not in n8.1.4. |
| Enhancement layer, NLQ | Not done. Profile 5 has no enhancement layer. |
| Chroma | Upsampled by nearest sample before the conversion (libplacebo interpolates). |
| Cost | Measured on a 30 s 1080p clip: 149 s wall and 373 s CPU, against 42 s and 171 s for the same clip as profile 8.1. The CPU budget is now wall time × CPUs + 30 s, so the step time limit (`time_limits.transcode`) stops a long profile 5 video first: inferred, after about 4 min of 1080p video at a 20 min limit (4.6 s of wall time for each second of video). |

## Threads

FFmpeg runs as a pipeline: demuxer, decoder, filter graph, encoder and muxer run at the same time.
`MMP_WORKER_THREADS` sets the threads of **each** stage: the decoder (`threads` codec option), the filter graph
(FFmpeg's CPU count), x264, the profile 5 filter, and libvips concurrency. So one job uses more cores than
`MMP_WORKER_THREADS`. Measured on a 4K HLG transcode at 2 threads: filter graph 1.6 cores, HEVC decoder 1.7, x264
1.0, total about 4.3 cores. The 8K to 1080 transcode used 443 s of CPU in 151.5 s (2.9 cores).

A hard CPU limit for each worker is not possible inside a pod (no cgroup for each process). Set the CPU limit of
the pod.

## Memory

- `RLIMIT_AS` limits the address space of each worker (default 3 GB). An op that needs more fails: most times with
  an error in the result, sometimes with a crash (x264 does not always check `malloc`), which gives a 500.
- Size a pod as `MMP_MAX_WORKERS × MMP_WORKER_MEMORY_MB` plus a small margin for the server (about 12 MB).
- An idle worker uses about 40 MB RSS after warm-up. The peak of each op is in its `mem.peak_rss_kb`. Numbers:
  [results.md](results.md).

## Source map

| File | Content |
|---|---|
| `src/main.rs` | Command line: `serve`, `worker`, `version`. |
| `src/config.rs` | Settings from the `MMP_*` environment variables. |
| `src/server.rs` | HTTP server, worker pool, time limits, kill and restart, recycling, `/health`, `/metrics`. |
| `src/job.rs` | Request and op types, defaults, validation, path checks, time limits, temporary output names. |
| `src/worker.rs` | Worker loop, CPU budget, per-op peak RSS and CPU time, output rename. |
| `src/ff.rs` | FFmpeg: probe, filter strings, transcode, story, remux, pictures, WebP, output checks. |
| `src/dovi.rs` | Dolby Vision profile 5 frame filter (port of libplacebo). |
| `src/dovi_shim.c` | C access to FFmpeg's Dolby Vision structs. |
| `src/vips.rs` | libvips: header, thumbnail. |
| `src/magick.rs` | ImageMagick: normalize. |
| `src/logcap.rs` | Log capture into the job's `log`. |
| `build.rs` | Static link of libvips and MagickWand, ImageMagick constants, the C shim. |
| `Dockerfile` | The C libraries, the Rust build, the `FROM scratch` image. See [build.md](build.md). |
| `tests/` | See [testing.md](testing.md). |
| `spikes/ez-ffmpeg/` | The first spike: ez-ffmpeg in a static binary, compared with the `ffmpeg` CLI. |

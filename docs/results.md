# Test results

Each result names the commit of the binary that made it. Machine: one x86_64 developer workstation, 16 logical
CPUs, other work running at the same time (so wall times are only approximate). The media are the samples of
`tests/samples/` unless the text says otherwise.

## `/v1/media/run` against the calls it replaced (2026-12-20, branch `single-call`, base 17295e0)

core's rules as one request (`tests/media_run.py`, the request of [media-run-core.md](media-run-core.md)) against
`/v1/media/check` + `/v1/media/process` of an image built from 17295e0 (before any change of this work), on the
same files, 3 workers each.

**Test media** (`tests/make-media.sh`, 17 cases with edits, story, HEIC, alpha, CMYK, HDR): every optimal file,
thumbnail and NSFW frame file the same bytes; the clean originals the same bytes (HEIC: the same JPEG). The NSFW
frames of an animated WebP differ on purpose (sampled over its length, as core's `NsfwFrameExtractor` now does).

**photoprism samples** (519 files, `SWEEP`):

| Result | Files |
|---|---|
| Rejected by both, the same check (type 158; size, length, both: 1 each) | 161 |
| Images done by both, every output the same bytes (JPEG 37, PNG/WebP 38, HEIC 14, GIF 2, animated GIF 2) | 93 |
| Videos done by both, every output the same bytes | 114 |
| The same, but the clean original differs from run to run in both (Matroska and WebM: random UIDs) | 68 |
| The same, but an output differs from run to run (`bear-320x240-v_frag-vp9-cenc.mp4`, `bear-640x360-v_frag-cenc.mp4`: encrypted) | 2 |
| Different in the sweep: `bear-320x240-live.webm` (WebM: its clean original also has random UIDs; see below) | 1 |
| Videos that both fail | 78 |
| Videos the old call answered `retry` (`PROBE_FAILED`), the new `failed`, `kind: media` | 2 |

The sweep ended with one difference, `bear-320x240-live.webm`. Three runs of each call in a fresh 1-worker
container: the new call gave A, A, A; the old call A, B, A. The old call's first result is the new one; its output
depends on the jobs its worker ran before (see [decisions.md](decisions.md#known-gaps)). Not a difference of the
new call.

Before the `upscale` field of `frame`, the thumbnails of 15 videos narrower than 320 px differed (core scales them
up; the new op did not).

**Stores:** MinIO (S3 signatures checked) and fake-gcs-server 1.56.1 (signatures not checked), TLS from a test CA
through `MMP_CA_FILE`: signed GET of the input, signed PUT of each output with its type, a signed `Content-Type`;
403 for a bad and an expired signature, 404 for a missing object, `too_large` above `max_input_bytes`, an upload
that fails after two others (`uploaded` lists them). No signed URL in the service logs. All 29 tests pass (with the
step timeout, the call timeout (504, nothing left in the destination or `MMP_WORK_DIR`), 503,
optional/required outputs and 400); `tests/e2e.sh` 33 of 33.

## Soak and leak test, random media (2026-12-07, 08d0628)

7,500 random requests (1 to 3 ops each, 4 at a time) on 164 random files (70 videos in 8 containers and 15 codecs,
80 images in 15 kinds, 24 damaged copies). 4 workers, no recycling.

- All 7,500 answers were HTTP 200: no worker crashed and no job timed out, damaged files included.
- Worker RSS: about 20 MB at start, about 40 MB after 50 jobs (warm-up), then flat at 40–43 MB up to about 2,000
  jobs for each worker. Threads after a job: 7–11, back to 1 when idle. Open files: 5, flat.
- Server: 11.2 → 11.6 MB, 3 threads, open files back to 26, no zombie processes.
- One job in one process: the peak RSS for 10 and for 60 repeats of each op is the same (within 1 MB).

Errors on clean files, all expected or the same as core:

- `remux_mp4` of codecs that MP4 cannot hold by stream copy (VP8, FLV1, H.263, WMV, ProRes). core remuxes only
  H.264 (`VideoRemuxPolicy`).
- Animated WebP as input: FFmpeg cannot decode it (core has the same limit; libvips can read it).
- `story_mp4` with a crop on a 4:2:2 or 4:4:4 source: core's graph crops to an odd size, and the scale fails. Fixed
  in 7991590 (scale before colour; see [decisions.md](decisions.md)).
- One random AV1 file that the encoder made broken (Alpine's dav1d and libaom reject it too).

## Soak test, real samples (2026-12-07, 08d0628)

2,000 random requests, 4 at a time, on the samples (Kodi, Jellyfin, PhotoPrism): 1,280 s.

- HTTP: 1,999 × 200, 1 × 500.
- The 500: an 8K Dolby Vision 8.1 file, `transcode_mp4` to 1080, preset `ultrafast`. x264 could not allocate
  memory under the 3 GB `RLIMIT_AS` (`malloc of size 172470464 failed`), and the worker stopped with SIGSEGV. The
  server answered 500 and started a new worker. The same request again gave a clean error, a SIGSEGV, or a very
  slow success. After the fix "scale before colour" (7991590), the same request succeeds: 151.5 s, peak RSS
  1,263 MB, output 1920×1080, 23.6 MB (1 run, a0ace0a).
- 623 ops on clean (not damaged) files had `ok: false`. The groups:
  - inputs with no video stream ("Stream map '0:v:0' matches no streams"; story: "Filter graph parse error");
  - streams that FFmpeg cannot decode ("decode error rate exceeded", "data in the frame is invalid");
  - remux of codecs that MP4 cannot hold;
  - image formats that the build does not have: JPEG XL, JPEG 2000, AVIF sequences (`.avifs`), some BMP variants;
  - 8K HDR sources: "Memory allocation error" under the 3 GB limit (decoder, filter graph or encoder);
  - 3 "No such file" errors: the test operator deleted `out/.mmp-*` files while the test ran (not a service
    error).
- Workers (no recycling): RSS after job 1 / 50 / 200 / last: 16–24 / 36–38 / 40–41 / 41–55 MB, after up to 793
  jobs. Max threads 8, max open files 5.
- Server: RSS 11.3 → 11.6 MB, threads 3, open files 26 → 27, no zombies.

## Output check (2026-12-08)

`tests/verify.py` on the 30 most difficult videos of the samples:

| Binary | Checks | Failed |
|---|---|---|
| e62a3f6 (before the fixes) | 939 | 55 |
| 7991590 (square pixels, scale before colour, HDR pictures, no empty outputs) | 961 | 23 |

The 23 failures after the fixes are expected:

- 4 files that FFmpeg cannot decode (damaged or truncated streams, for example a raw HEVC stream of 3 frames with
  no size): transcode, story, video_thumbnail and first_frame fail with an error (16 checks).
- 3 contact sheets that the check could not make for those files.
- 2 remux failures: codecs that MP4 cannot hold.
- 1 yuv420p check and 1 SSIM check on unusual sources (an SWF file: SSIM 0.893, limit 0.90).

Extra sets:

- Android samples (the 2 videos): 78 of 78 checks.
- BBC exoplayer-testing-samples (DASH joined to MP4; 3 files, among them a red/green colour test): 114 of 114
  checks. The
  red and green colours are correct.

## ByteDance HEVC demo files (2026-12-12)

The 59 files of `tests/samples/urls-bytedance.json` (9.95 GB: 2K to 8K, 8 to 12 bit, 4:0:0 to 4:4:4, HDR10, HLG,
Dolby Vision profiles 5 and 8.1, DJI and Bilibili files). One file at a time: download, `tests/verify.py`, delete
when every check passes. Binary: the source of 14b8c43, 2 workers. Murideo files are not in the list.

Result: **50 of 59 files pass every check.** The 9 failures:

| Files | Failed check | Cause | Status |
|---|---|---|---|
| 3 quick-brown-fox 4:0:0 files (8, 10, 12 bit) | transcode and story do not run ("Invalid argument provided to filter graph processing") | core's colour filter has no input matrix for grey frames | Fixed on the `single-call` branch (`iall=bt709`); 8, 10 and 12 bit tested, the output stays grey |
| `hevc_4k50P.mp4` (`yuv422p10le`, full range) | the output is `yuvj420p` | the full range went through to the output | Fixed on `single-call`: `yuv420p`, TV range, the same luma levels |
| 2 Dolby Vision profile 5 files (4K30P, 4K60P) | transcode and story stopped by SIGXCPU | the CPU limit was the time limit × `MMP_WORKER_THREADS` + 30 s | On `single-call` the CPU limit is the wall time × the CPUs + 30 s. The 4K60P file (178 s) now stops at the 1200 s transcode limit (`retry`, `TIMEOUT`); a 10 s trim of it takes 90 s and 229 s of CPU, with correct colours |
| `hevc_2K24P_rext_10bit_444_yuv444p10le_1.mp4`, `hevc_4k24P_main10_hdr10_3.mp4`, `hevc_4k60P_main10_pq10.mp4` | transcode SSIM Y 0.866, 0.880, 0.896 (limit 0.90) | the content: a plain `ffmpeg` command with the same filters and settings (CRF 23, `veryfast`) gives 0.866, 0.880, 0.897. The 4:4:4 file reaches only 0.876 at CRF 18 (heavy grain) | Not a defect. The 0.90 limit is too strict for these sources |

Found after the run, on `single-call`: the video clean original (a stream copy) lost the Dolby Vision configuration
record, so `process` did not convert profile 5 and the colours were purple and green. Fixed (17295e0): the MP4
muxer writes the record only with `strict=unofficial`.

## Dolby Vision profile 5

2026-12-08, a0ace0a.

Each clip exists as profile 5 and as profile 8.1 (which has an HDR10 base layer that is correct without the RPU).
SSIM of the transcoded profile 5 output (`transcode_mp4`, cap 1080) against the profile 8.1 output:

| Clip | Binary | Y | U | V |
|---|---|---|---|---|
| PhotoPrism `glass-blowing2-dolby-vision-profile-5-frag.mp4` | 7991590 (no conversion) | 0.951 | 0.854 | 0.943 |
| the same | a0ace0a | 0.982 | 0.985 | 0.986 |
| Jellyfin `Test_Jellyfin_1080p_DV_P5.mp4` (1920×1080, 30 s) | a0ace0a | 0.995 | 0.995 | 0.993 |

Cost, Jellyfin 1080p clip, 30 s: profile 5 149.4 s wall and 373 s CPU; the same clip as profile 8.1 41.8 s wall
and 171 s CPU. So the conversion adds about 3.6 s of wall time and 6.7 s of CPU for each second of 1080p video.
Peak RSS was the same (426 and 428 MB).

These numbers come from single commands in the session (the ffmpeg `ssim` filter in the `mmp-cstack` image). No
result file was kept, only the output videos and pictures.

## Memory (2026-12-08, 7991590)

`tests/memory.py`, 4 at a time, one op for each request, 4 workers, no recycling, `RLIMIT_AS` 3 GB. The binary has no
profile 5 conversion (that came in a0ace0a), so profile 5 files took the normal HDR path here.

3,802 ops on 550 files in 1,879 s. **All 3,802 answers were HTTP 200: no worker crashed.**

Inputs:

| Type | Files | File size mean / median | Width mean / median | Height mean / median | Duration mean / median |
|---|---|---|---|---|---|
| video | 400 (328 with a size in the probe) | 11.4 / 0.2 MB | 1,029 / 640 | 641 / 360 | 17.4 / 2.7 s (327 with a valid duration) |
| image | 149 (103 that libvips could read) | 2.4 / 0.2 MB | 2,041 / 1,204 | 1,632 / 1,024 | |
| audio | 1 | 1.0 MB | | | 59.3 s |

The size statistics come from the files that the service could read. The BBC samples were not in this run (they
came later). The samples are test files: most are small and short. Production uploads (phone videos, 1080p and 4K, 10–60 s) are
larger than the median here. Two files have a wrong duration in their header (an OGV and an IVF file); they are not
in the duration numbers.

Peak RSS of one op (MB):

| op | ok | p50 | p95 | max | file of the max |
|---|---|---|---|---|---|
| probe | 397 | 50 | 65 | 166 | VVC 3840×2160 |
| decodes | 400 | 61 | 155 | 996 | HEVC 8K Dolby Vision 5 |
| transcode 1080 | 284 | 71 | 434 | 1,407 | HEVC 8K Dolby Vision 8.4 |
| transcode full size | 281 | 71 | 462 | 2,934 (failed) | HEVC 8K Dolby Vision 8.4 |
| story | 281 | 107 | 450 | 1,267 | HEVC 8K Dolby Vision 8.4 |
| remux | 251 | 50 | 65 | 167 | VVC 3840×2160 |
| video_thumbnail | 291 | 61 | 175 | 2,897 | HEVC 8K Dolby Vision 8.4 |
| first_frame | 288 | 63 | 295 | 2,924 (failed) | HEVC 8K Dolby Vision 5 |
| animated_webp | 4 | 80 | 82 | 82 | GIF 591×639 |
| image_webp | 131 | 64 | 130 | 275 | JPEG 12000×6000 |
| vips_header | 103 | 56 | 63 | 63 | |
| thumbnail 1080 | 103 | 63 | 109 | 153 | HEIF 3024×4032 |
| magick_normalize 2048 | 118 | 66 | 332 | 607 | animated GIF 591×639 |

Peak RSS by video size (max MB): transcode full / transcode 1080 / story / first_frame

| Size | transcode full | transcode 1080 | story | first_frame |
|---|---|---|---|---|
| ≤ 720p | 128 | 129 | 309 | 90 |
| 1080p | 478 | 489 | 471 | 303 |
| 4K | 1,512 | 862 | 865 | 1,045 |
| 8K | 2,934 | 1,407 | 1,267 | 2,924 |

At 8K, these ops failed with a clean "Memory allocation" error under the 3 GB limit (HTTP 200, `ok: false`):
`transcode_mp4` at full size (3 files) and `first_frame` (3 files). `video_thumbnail` of 8K succeeded at 2.9 GB, close
to the limit. See [decisions.md](decisions.md#known-gaps).

CPU seconds for each second of video (ok ops, files with a valid duration of 1 s or more):

| op | ≤ 720p | 1080p | 4K | 8K | all |
|---|---|---|---|---|---|
| transcode 1080 | 0.22 | 1.75 | 4.85 | 16.9 | 1.14 |
| story | 0.33 | 1.29 | 3.86 | 13.7 | 1.01 |
| transcode full size | | | | | 1.42 |
| decodes | | | | | 0.34 |

Whole service (server + 4 workers, sampled every 0.2 s): max RSS 6,663 MB (4 jobs at the same time on the largest
files); 270–440 MB in the last samples, while the last jobs ran.

Leaks: the RSS of each worker after each op (no recycling):

| Worker | Ops | After op 1 | After op 50 | After op 200 | After op 500 | Last | Max |
|---|---|---|---|---|---|---|---|
| 1 | 884 | 15 MB | 33 | 38 | 40 | 42 | 42 |
| 2 | 943 | 15 | 30 | 36 | 39 | 42 | 42 |
| 3 | 963 | 15 | 44 | 56 | 59 | 60 | 60 |
| 4 | 1,012 | 15 | 48 | 59 | 62 | 63 | 63 |

A warm-up to about 40 MB, then flat: no leak. Workers 3 and 4 have a plateau about 20 MB higher: their 4th op was
an 8K transcode at full size, and the memory allocator keeps some of that memory. Recycling (`MMP_WORKER_MAX_RSS_MB`)
handles such a step.

Failed ops (869 of 3,802) are inputs, not the service: files with no video stream (47 for each video op), streams
that FFmpeg cannot decode ("decode error rate exceeded", 37 for each video op), image formats that the build does
not have (JPEG 2000, some BMP, AVIF sequences: 46 for each image op), and remux of codecs that MP4 cannot hold.

## Throughput

2026-12-08, a0ace0a, `tests/throughput.py`. The test started when the 1-minute load was 0.6. Machine: 16 logical
CPUs. 40 videos chosen over the sizes from 49 candidates (720p to 4K, 5 to 120 s, decodable, no profile 5): 29 up
to 1080p, 11 above; 14.5 min of video, 1.55 GB. Each job: `transcode_mp4`, short side capped at 1080 (core's upload
path), with audio.

| Workers × threads | Wall time | Jobs / hour | Video min / hour | CPU use of 16 cores | CPU s for each video s | Peak RSS of the service |
|---|---|---|---|---|---|---|
| 1 × 2 | 391 s | 350 | 132 | 34 % | 1.98 | 846 MB |
| 2 × 2 | 275 s | 497 | 187 | 66 % | 2.66 | 1,458 MB |
| 4 × 2 | 236 s | 580 | 218 | 96 % | 3.27 | 2,594 MB |
| 8 × 2 | 207 s | 661 | 248 | 100 % | 3.43 | 5,154 MB |
| 16 × 1 | 207 s | 661 | 248 | 96 % | 3.23 | 6,676 MB |

- 38 of 40 jobs succeeded at each level. The 2 failures are inputs: an init segment with no frames, and a WebM
  whose frame size changes (FFmpeg rejects the decode).
- 4 workers × 2 threads already use 96 % of 16 cores. More workers add about 14 %, and they use twice the memory.
  So for each pod: about 1 worker for each 4 cores, at 2 threads.
- On this mix, 16 cores convert about 250 minutes of video in an hour: about 15 video minutes for each core and
  hour. Short 720p files are much cheaper than this, 4K files much more expensive (see the CPU table of the memory
  test).
- Limit of the test: with only 40 jobs, the longest job (97 s of 4K VP9) decides the end of the run at 8 and 16
  workers. The numbers at 8 and 16 workers are therefore lower limits.
- Wall times are approximate: other work on the workstation can have run at the same time (the load at the end was
  34, most of it from this test).

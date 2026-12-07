# Test results

Each result names the commit of the binary that made it. Machine: one x86_64 developer workstation, 16 logical
CPUs, other work running at the same time (so wall times are only approximate). The media are the samples of
`tests/samples/` unless the text says otherwise.

## Soak and leak test, random media (2026-12-07, c626c1d)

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
  in 15ea7bb (scale before colour; see [decisions.md](decisions.md)).
- One random AV1 file that the encoder made broken (Alpine's dav1d and libaom reject it too).

## Soak test, real samples (2026-12-07, c626c1d)

2,000 random requests, 4 at a time, on the samples (Kodi, Jellyfin, PhotoPrism): 1,280 s.

- HTTP: 1,999 × 200, 1 × 500.
- The 500: an 8K Dolby Vision 8.1 file, `transcode_mp4` to 1080, preset `ultrafast`. x264 could not allocate
  memory under the 3 GB `RLIMIT_AS` (`malloc of size 172470464 failed`), and the worker stopped with SIGSEGV. The
  server answered 500 and started a new worker. The same request again gave a clean error, a SIGSEGV, or a very
  slow success. After the fix "scale before colour" (15ea7bb), the same request succeeds: 151.5 s, peak RSS
  1,263 MB, output 1920×1080, 23.6 MB (1 run, 8dcf506).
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
| 7bd8774 (before the fixes) | 939 | 55 |
| 15ea7bb (square pixels, scale before colour, HDR pictures, no empty outputs) | 961 | 23 |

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

## Dolby Vision profile 5

2026-12-08, 8dcf506.

The same clip exists as profile 5 and as profile 8.1 (which has an HDR10 base layer that is correct without the
RPU). SSIM of the transcoded profile 5 output against the profile 8.1 output:

| Clip | Y | U | V |
|---|---|---|---|
| Jellyfin 4K, before 8dcf506 (no conversion) | — | 0.854 | — |
| Jellyfin 4K, 8dcf506 | 0.982 | 0.985 | 0.986 |
| Jellyfin 1080p, 8dcf506 | 0.995 | 0.995 | 0.995 |

Cost: about 110 ms of CPU for each 1080p frame. A 30 s 1080p file takes 149 s instead of 42 s.

## Memory (2026-12-08, 15ea7bb)

`tests/memory.py`, 4 at a time, one op for each request, 4 workers, no recycling, `RLIMIT_AS` 3 GB. The binary has no
profile 5 conversion (that came in 8dcf506), so profile 5 files took the normal HDR path here.

3,802 ops on 550 files in 1,879 s. **All 3,802 answers were HTTP 200: no worker crashed.**

Inputs:

| Type | Files | File size mean / median | Width mean / median | Height mean / median | Duration mean / median |
|---|---|---|---|---|---|
| video | 400 (328 with a size in the probe) | 11.4 / 0.2 MB | 1,029 / 640 | 641 / 360 | 17.4 / 2.7 s (327 with a valid duration) |
| image | 103 | 2.4 / 0.2 MB | 2,041 / 1,204 | 1,632 / 1,024 | |
| audio | 1 | 1.0 MB | | | 59.3 s |

The samples are test files: most are small and short. Production uploads (phone videos, 1080p and 4K, 10–60 s) are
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

Whole service (server + 4 busy workers): max RSS 6,663 MB; 377 MB at the end.

Leaks: worker RSS after a job stays at about 40–60 MB; see the soak tests above.

Failed ops (869 of 3,802) are inputs, not the service: files with no video stream (47 for each video op), streams
that FFmpeg cannot decode ("decode error rate exceeded", 37 for each video op), image formats that the build does
not have (JPEG 2000, some BMP, AVIF sequences: 46 for each image op), and remux of codecs that MP4 cannot hold.

## Throughput

Not measured yet. `tests/throughput.py` needs a quiet machine. Until then, an estimate **inferred** from the CPU
time above (not measured): a 1080p `transcode_mp4` capped at 1080 costs about 1.75 CPU seconds for each second of
video, so one fully used CPU core converts about 34 minutes of 1080p video in an hour, and about 12 minutes of 4K
video. Memory, I/O and the pipeline stages that wait for each other make the real number lower.

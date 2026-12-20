# Tests

How we test media-processor: what each test checks, how to run it, and what a change needs. There is no
CI yet (the repository has no remote): all tests run by hand.


| Test | What it shows | Needs | Time |
|---|---|---|---|
| Unit tests (`cargo test`) | Filter strings match core's; square pixels; filter order; PQ curves and reshaping math | The `build` image | in the build |
| `tests/e2e.sh` | Every op on known media, and the isolation (crash, memory, timeout, busy, caller gone, recycling) | The image, `mmp-cstack` | about 1 min |
| `tests/media_run.py` | `/v1/media/run` with core's rules as a request: every check, the edits, the step time limit, 503, bad requests; signed URLs on MinIO (S3) and fake-gcs-server (GCS); with `OLD_IMAGE`, the same bytes as the calls it replaced; with `SWEEP`, that comparison on every file of a folder | The image, `tests/objstores.sh`, Python with `boto3` and `cryptography` | about 1 min; a sweep of the photoprism files about 40 min |
| `tests/soak.py` | Leaks and crashes: thousands of random requests on random or real media | A running server | 20 min and more |
| `tests/memory.py` | Peak memory and CPU of each op on each file | A running server, a media folder | about 30 min (550 files, 4 at a time) |
| `tests/throughput.py` | Jobs per hour at several worker counts | The binary, a media folder, a quiet machine | about 25 min (40 files, 5 levels) |
| `tests/verify.py` | Output quality on the most difficult files | A running server, `mmp-cstack` | 10–20 min |

The Python test scripts use only the Python standard library, except `media_run.py` (`boto3` signs the S3 URLs,
`cryptography` the GCS URLs). Run them with `python3 -I` when the media are downloaded files (untrusted data).

Results of the runs so far: [results.md](results.md).

## Unit tests

In `src/ff.rs` and `src/dovi.rs`. The Dockerfile `build` stage runs them (`cargo test --release`) before the
release build.

- `color_filter_matches_core`, `story_canvas_matches_core`, `short_edge_cap_matches_core`: the filter strings are
  core's (`buildVideoColorFilter`, `storyCanvas`, `shortEdgeCapFilter`).
- `square_pixels_and_even_size`, `story_graph_scales_before_colour`: the changes from core (see
  [decisions.md](decisions.md)).
- `pq_round_trip`, `piece_and_mmr`: the Dolby Vision math.

## End-to-end test

```shell
docker build -t media-processor . && docker build --target cstack -t mmp-cstack .
tests/make-media.sh /tmp/media                 # test media, made with the cstack FFmpeg and Alpine's ImageMagick
tests/e2e.sh media-processor /tmp/media # PORT=18086 by default
tests/objstores.sh up /tmp/stores             # MinIO and fake-gcs-server with TLS, on the network mmp-objtest
python3 tests/media_run.py media-processor /tmp/media /tmp/stores    # PORT=18397 by default
tests/objstores.sh down
```

`media_run.py` builds core's rules as a request (`python3 tests/media_run.py --core` prints it; it is the request of
[media-run-core.md](media-run-core.md)). The parity tests need an image that still has the two calls that
`/v1/media/run` replaced, for example the commit before their removal:

```shell
git worktree add /tmp/mmp-old 17295e0 && docker build -t media-processor:old /tmp/mmp-old
OLD_IMAGE=media-processor:old python3 tests/media_run.py media-processor /tmp/media /tmp/stores
SWEEP=/path/to/samples OLD_IMAGE=media-processor:old python3 -I tests/media_run.py media-processor /tmp/media /tmp/stores
```

A sweep calls both images on every file of the folder: the same answer (done, rejected with the same check, or
failed) and the same bytes of every output; `sweep.txt` in the output folder has one line for each file. A file
whose outputs differ is run again in both: outputs that change from run to run in either call are listed, not
failed.

`make-media.sh` makes small files with known traits: rotation 90, HLG, two audio streams, WMV, corrupted audio
(`noisy.mp4`), EXIF orientation 6, HEIC, CMYK JPEG, PNG with alpha, animated GIF, GPS and chapter metadata.
`tests/media/bad1.mp4` (damaged AAC) and `chapters.ffmeta` are in the repo.

`e2e.sh` starts the image with `MMP_TEST_OPS=1`, 3 workers, 1 GB each, a 20 s limit and recycling after 8 jobs, then
checks (33 checks):

- each op, with its result fields, and that the output files have no metadata (no GPS, title, chapter or tag);
- a failed op skips the next ops;
- 400 for a path outside `MMP_ROOT` and for an unknown op;
- 500 for `test_crash`, and the next request works;
- `test_alloc` of 2 GB under a 1 GB limit fails cleanly;
- 504 for `test_sleep` past the limit;
- 503 when all workers are busy;
- 3 transcodes at the same time;
- a caller that goes away after 0.5 s: the job still completes and renames its output;
- no `.mmp-*` temporary files stay;
- workers are recycled, and crashed or timed-out workers are replaced (`/metrics`).

## Soak and leak test

```shell
tests/random-media.sh /tmp/random 60 80 42      # 60 videos, 80 images, seed 42 (Alpine's full FFmpeg)
MMP_ROOT=/tmp/random MMP_WORKER_MAX_JOBS=0 MMP_WORKER_MAX_RSS_MB=0 ./mmp serve & 
python3 -I tests/soak.py http://127.0.0.1:8086 /tmp/random 6000 4 1 $!
#                        <url>                  <media>     <jobs> <parallel> <seed> <server pid>
```

- `random_media.py` makes videos in 8 containers and about 15 codecs (H.264, HEVC 8/10 bit, AV1, VP8, VP9, MPEG-4,
  ProRes, MJPEG, FFV1, FLV, WMV, ...), with random size, frame rate, duration, rotation, colour tags and audio; and
  images in about 15 formats, with depth, alpha, EXIF orientation. About 20 % get a damaged copy (bytes flipped, or
  cut short). It writes `manifest.json`.
- `soak.py` sends random requests (1 to 3 random ops). It records the RSS, threads and open files of each worker
  after each job, and samples the server. It also checks the structure of each output (`output_problems`: codec,
  pixel format, even size, audio).
- Turn recycling off (`MMP_WORKER_MAX_JOBS=0 MMP_WORKER_MAX_RSS_MB=0`) to see the raw growth of a worker.
- The report gives the HTTP status counts, the op errors on clean and on damaged files, the RSS of each worker after
  job 1, 10, 50, 100, 200 and last, and the server RSS, threads, open files and zombies.

## Memory test

```shell
MMP_ROOT=<media> MMP_WORKER_MAX_JOBS=0 MMP_WORKER_MAX_RSS_MB=0 ./mmp serve & 
python3 -I tests/memory.py http://127.0.0.1:8086 <media> 4 $!
```

One op for each request, so each peak belongs to one op. For each video: probe, decodes, transcode 1080, transcode
at full size, story, remux, video_thumbnail, first_frame. For each image: vips_header, thumbnail 1080,
magick_normalize 2048, image_webp (plus animated_webp for animated files). For each audio file: probe, decodes.

The report gives the input statistics (file size, width, height, duration), the cost of each op (wall time, CPU
time, CPU seconds for each second of video), the peak RSS of each op (p50, p95, max), the peak by video size, the 15
highest peaks, and the RSS of the whole service (server + workers, sampled every 0.2 s). It writes
`<media>/memory-result.json`. The wall times are valid only on a quiet machine.

## Throughput test

```shell
python3 -I tests/throughput.py ./mmp <media> 40 1x2,2x2,4x2,8x2,16x1
#                              <binary> <media> <files> <workers x threads, ...>
```

For each level it starts its own server on port 18091 and runs the same `transcode_mp4` jobs (short side capped at
1080, core's upload path) on videos from 720p to 4K and 5 to 120 s (Dolby Vision profile 5 left out: its conversion is much slower). It gives jobs per hour, video minutes per hour,
machine CPU use and the peak RSS of the service. It writes `<media>/throughput-result.json`. Run it on a quiet
machine, on the same CPU type as production.

## Output check

```shell
docker build --target cstack -t mmp-cstack .
[VERIFY_FILES=a.mp4,b/c.mov] python3 -I tests/verify.py http://127.0.0.1:8086 <media> <media>/verify [max files] [max pixels]
```

It selects the most difficult videos of the media folder by trait, in priority order: 4:2:2 and 4:4:4, rotation,
non-square pixels, odd size, high frame rate, several or surround audio tracks, no audio, audio that cannot be
decoded, very short files, unusual codecs, HDR, Dolby Vision. `VERIFY_FILES` adds named files.

For each file it runs transcode, story, remux, video_thumbnail and first_frame, and checks:

- MP4 outputs: H.264, yuv420p, even size, BT.709 tags, no rotation, AAC when the source has decodable audio,
  duration near the source (skipped when the source duration is unknown), moov before mdat (faststart), a full
  decode of video and audio with no error;
- transcode: short side ≤ cap and ≤ source, the aspect ratio of the displayed source (rotation and pixel aspect
  applied), SSIM (luma) ≥ 0.90 against the source scaled to the same size (tonemapped the same way when the source
  is HDR);
- story: the canvas size; remux: the same video codec as the source;
- pictures: they open, with the aspect ratio of the displayed source.

It also makes a contact sheet for each file (`<out>/sheets/*.jpg`: 4 source frames on top, tonemapped like core
when HDR, and the same 4 frames of the transcode below, at 10, 35, 60 and 85 % of the video) to look at. It writes `<out>/verify-result.json`. The outputs stay in `<out>`; delete them after.

## Sample media

The sources, counts and types of the sample files: [samples.md](samples.md).

The real-world samples are not in the repo. `tests/samples/` has the tools to get them:

| File | Use |
|---|---|
| `urls.json` | 548 URLs with their sizes (4.06 GB): Jellyfin test files, PhotoPrism samples, Kodi sample links, Android samples. |
| `fetch.py <urls.json> <dest>` | Downloads smallest first, into a folder for each source. Stops at 6 GB, or when the disk has less than 50 GB free. Refuses files above 300 MB. Never opens or runs the files. |
| `fetch-bbc.sh <media>` | BBC exoplayer-testing-samples (MIT): needs a clone in `<media>/../src/bbc`. Joins each DASH representation into one MP4 (`dash_join.py`), and makes two files with video and audio together. |
| `manifest.py <root>` | Writes `<root>/manifest.json` (type and size of each file, from the extension) for the soak, memory and verify tests. Skips `out/` and `verify*/`. |

The overlay PNG for the story op goes in `<media>/overlay/` (kind `png-alpha` in the manifest).

Disk use: keep the media outside the repo. The tests delete their outputs, except `verify.py`. A full run of the
samples needs about 5 GB for the files and 1–2 GB for the outputs.

## What a change needs

| Change | Run |
|---|---|
| Any Rust change | `docker build -t media-processor .` (runs the unit tests), then `tests/e2e.sh` and `tests/media_run.py` |
| The media call (`src/run.rs`, `src/net.rs`, `src/rules.rs`, `src/clean.rs`) | the above, then a `SWEEP` of the photoprism samples against the last image (all files the same, see [results.md](results.md)) |
| Filter strings, colour, scale, crop, pictures (`src/ff.rs`) | the above, then `tests/verify.py` on the samples; compare the failed checks with the last result in [results.md](results.md) |
| Dolby Vision (`src/dovi.rs`, `src/dovi_shim.c`) | the above, then the profile 5 / profile 8.1 SSIM comparison of [results.md](results.md#dolby-vision-profile-5) |
| Worker pool, limits, recycling (`src/server.rs`, `src/worker.rs`) | `tests/e2e.sh`, then `tests/soak.py` (at least 2,000 requests, no recycling) |
| A library version (Dockerfile) | everything above, then `tests/memory.py`; update [build.md](build.md) and [results.md](results.md) |
| Before pod sizing | `tests/throughput.py` on the production node type |

Write the new numbers into [results.md](results.md) with the date and the commit of the binary.

## Gaps

- No CI: nothing runs on its own.
- `tests/e2e.sh` uses small generated files. The real-world checks (`verify.py`, `memory.py`, the soak on samples)
  need the sample media, which are not in the repository (about 5 GB to download).
- No test compares the outputs with the core backend's outputs for the same input. The filters are compared as
  strings (unit tests), and the outputs are checked against the source (`verify.py`).
- Profile 5 has no throughput measurement, and no automatic check (the SSIM comparison is a manual command).
- The memory test last ran on 7991590, before the profile 5 conversion.


# Decisions, assumptions and known gaps

Each claim about core or about the service has a tag:

- **measured**: a test in this repo showed it (see [results.md](results.md));
- **inferred**: read from the code or from core's command line, not tested;
- **not verified**: an assumption.

## Assumptions

| Assumption | Tag |
|---|---|
| The callers and the service share a file system (a volume): requests carry local paths. Presigned URLs are not done. | not verified (production layout) |
| The service runs on the internal network only. There is no authentication; `MMP_ROOT` limits the paths. | not verified |
| Production runs on Kubernetes. | from the user |
| The production nodes are x86_64 and have no GPU. So no Vulkan, no libplacebo, no hardware encoders. | not verified |
| Production uploads are mostly phone videos: H.264 or HEVC, 1080p or 4K, some HDR (HLG, Dolby Vision 8.4), 10–60 s. | not verified |
| The ops and their filter strings are core's: they are ported from the commands of `FfmpegRunner`, `VipsRunner` and `MagickRunner`. | inferred (ported command; unit tests compare the strings) |
| The outputs are equal to the `ffmpeg` CLI's outputs for the same command, to the eye. | measured in the spike: PSNR 42.9 dB, size −3 %, not byte-identical (`spikes/ez-ffmpeg/RESULTS.md`) |
| core sets only the decoder threads: it passes `-threads N` before `-i`, so its x264 uses all CPUs of the host. | inferred (core's command) |

## Design decisions

- **Libraries, not programs.** One static executable, `FROM scratch`. No shell or program in the image; the library
  versions are fixed at build time.
- **One copy of each C library.** The Dockerfile builds all C libraries into one prefix, so FFmpeg, libvips and
  ImageMagick share one zlib, one libwebp, one dav1d (no duplicate symbols).
- **A pool of long-lived workers** (08d0628). The first version (d40bccf) ran a new process for each request. A pool
  starts the libraries once for each worker; recycling (job count, RSS) limits the effect of a leak. A worker is
  a separate process, so a crash or an out-of-memory ends only that worker.
- **No queue.** The server answers 503 when all workers are busy. The queue is the caller's (or the load
  balancer's): a request never waits in a pod that may be stopped.
- **The libvips operation cache is off.** A worker keeps no images between jobs, and never answers with an older
  file at the same path.
- **ez-ffmpeg for the FFmpeg pipeline, pinned to 0.20.0.** It runs FFmpeg's own `ffmpeg` pipeline code (auto-rotate,
  audio framing, timestamps, faststart), so the behaviour is the CLI's. It is 0.x with breaking minor releases, so
  it is pinned, and only `src/ff.rs` and `src/dovi.rs` use it.
- **Dolby Vision profile 5 on the CPU, in the service** (a0ace0a). The options were: drop profile 5; Vulkan
  (`vf_libplacebo`, needs a GPU); jellyfin-ffmpeg's `tonemapx` filter (a CPU path, but patches to FFmpeg, so a
  fork of FFmpeg to maintain); or a port of libplacebo's math as a frame filter. The port is in two small files and
  the build keeps upstream FFmpeg. Upstream FFmpeg has no CPU path up to 2026-12-07, and its new swscale path
  rejects the IPT colour space.
- **Temporary output names** (`.mmp-<pid>-<name>`, then rename). A failed or killed op leaves no file under the
  real name.

## Differences from core

All on purpose. Found with `tests/verify.py` (2026-12-08, 7991590, except where the text says otherwise).

| Difference | Why | Tag |
|---|---|---|
| **Square pixels.** Every video output and every picture has square pixels. The pixel aspect ratio comes from the probe (stream, else codec). | FFmpeg's frames do not carry a ratio that is only in the container. Before this fix, a 4:3 source with 3:4 pixels became 16:9. core keeps non-square pixels, and its thumbnails ignore them. | measured |
| **Scale before colour.** The short-side cap (transcode) and the canvas scale (story) run before the colour filter. | core's order fails with "Invalid odd size" on odd sizes (an odd source, or a story crop), and converts the colour of an 8K source at 8K. A 4K HLG transcode now takes 35 s instead of 78 s, peak RSS 596 MB instead of 966 MB. | measured |
| **HDR pictures.** `video_thumbnail` and `first_frame` use the HDR tonemap of the video ops. | core's pictures of HDR video have pale, wrong colours. | measured (contact sheets) |
| **No empty outputs.** transcode, story and remux fail when the output has no video stream. | Before, remux of an init segment gave `ok` and an empty MP4. | measured |
| **Decoder threads** are `MMP_WORKER_THREADS`, not FFmpeg's "auto" (cores + 1). | A predictable CPU use for each job. | measured (thread count) |
| **x264 threads** are `MMP_WORKER_THREADS`. core's x264 uses all CPUs of the host. | The same. | inferred for core |
| **Dolby Vision profile 5** is converted (a0ace0a). core gives purple and green colours. | | measured |
| **Logs** are in `log`, never in the result. | core's `probeDimensionsAndRotation` parses stdout, which can contain warnings. | inferred for core |

The same as core (tested): no metadata in the outputs (no GPS, title, chapter or stream tags; core's
`-map_metadata -1 -map_chapters -1`); `decodes` is false for a stream with corrupted audio; core's time limits for
each op.

## The media calls (`/v1/media/check`, `/v1/media/process`)

The caller sends every setting and plan limit ([media-api.md](media-api.md#limits-and-options-come-from-the-caller)).
These **fixed rules** stay in the service as constants, ported from core:

| Constant | Value | core source |
|---|---|---|
| Remux: H.264 level | at most 4.2 | `VideoRemuxPolicy` |
| Remux: frame rate | at most 60.5 fps | `VideoRemuxPolicy` |
| Remux: audio | AAC-LC copied; another decodable codec is re-encoded | `VideoRemuxPolicy` |
| Crop: smallest side; tolerance | 0.01; 1e-6 | `VideoCrop` |
| Trim: end tolerance; shortest span | 200 ms; 100 ms | `VideoTrim` |
| Overlay: PNG, largest side; ratio | 4096; 9:16 ± 2 % | the story overlay check |
| Lossless WebP | only a PNG or WebP source with real alpha (a band minimum below the opaque value) | `WebpEncoding` |
| Wide gamut | an ICC profile wider than sRGB (Display P3 and wider) | `IccGamut` |
| JPEG, PNG, WebP, GIF metadata | the chunks and segments that each format keeps | `JpegMetadataStripper` and the PNG/WebP/GIF rules |
| NSFW frames | 224 × 224 RGB, bilinear; 10 seek frames in the middle of 10 slots, else one each N s; plus the cover | `NsfwFrameExtractor` |
| Clean original: largest file read into memory | 256 MiB | — (a limit of the service) |

**Differences from core** (on purpose):

| Difference | Why | Tag |
|---|---|---|
| `check` takes the type from the bytes of the file (`declared_type` is only a hint). `process` trusts its `type` field (the type that `check` gave): it does not sniff again. | A wrong extension or MIME type cannot choose the decoder at upload. A wrong `type` in `process` can: a PNG sent as `video/mp4` gives a one-frame MP4. | tested (100 files; the PNG as `video/mp4` case) |
| Animated GIF: the frames are counted from the blocks of the file. core asks ffprobe for `nb_frames`. | The same answer without a probe. | tested (4 GIFs) |
| Animated WebP: libvips makes the animated WebP (FFmpeg cannot decode one), and the NSFW frame is the thumbnail. ffprobe gives `nb_frames=N/A` for it, so core does not find the animation. | The animation stays. | measured (ffprobe); what core then outputs is inferred |
| An animated WebP is never larger than the source, and its thumbnail is `thumbnail_width` wide. | No upscale. | |
| Animated WebP: width × height × frames must be within `max_megapixels`, else `TOO_MANY_PIXELS`. | libvips holds all the frames as one image. | |
| The flatten colour is the opaque white of the band format (255 for 8 bits, 65535 for 16 bits). core uses 255. | For a 16-bit image, 255 is almost black. | inferred |
| Greyscale (4:0:0) video: the colour filter uses `iall=bt709`. | With core's filter, transcode and story fail ("Invalid argument provided to filter graph processing") on `gray`, `gray10le` and `gray12le` sources. | measured with core's filter in this service (3 quick-brown-fox files); fixed: 8, 10 and 12 bit tested, the output stays grey; inferred for core |
| A full-range source (`yuvj420p`, `pc` range) gives a limited-range `yuv420p` output. | With core's filter the output was `yuvj420p` (full range). Players that expect TV range show it with wrong levels. | measured (hevc_4k50P, MVI_1724: now `yuv420p`, `tv`, the same luma levels as the source) |
| The optimal WebP of a wide-gamut photo keeps its ICC profile with libvips `keep=icc`. core embeds the profile itself (`WebpIcc`). | The same result, less code. | tested (HEIC: ICCP chunk present) |
| The video clean original and `remux_mp4` keep the Dolby Vision configuration record (MP4 muxer `strict=unofficial`). | Without the record, `process` does not see profile 5 in the clean original, and the colours are purple and green. | measured (hevc_4K60P profile 5: lost before the fix, kept after; correct colours) |
| The megapixel limit is also checked at upload (`TOO_MANY_PIXELS`). | The upload is refused at once, not later in the job. | |
| CPU limit (RLIMIT_CPU) is a backstop: wall time × the CPUs of the worker + 30 s. The step limits and the wall time stop a slow job. | Before, a long 4K job could stop with SIGXCPU before its time limit. | |
| HEIC/HEIF/AVIF clean original: a new JPEG (`clean.heic_to`, `clean.quality`), turned upright, with the ICC profile only. | HEIC metadata cannot be removed without a re-encode. core keeps the HEIC with its metadata (GPS). | tested (57 keys → 0) |

## Known gaps

| Gap | Effect | Tag | Possible fix |
|---|---|---|---|
| **8K at full size needs more than 3 GB.** | `transcode_mp4` with no cap and `first_frame` of 8K HDR fail with "Memory allocation error" (a clean error, HTTP 200). `video_thumbnail` of 8K works at 2.9 GB, close to the limit. Before 7991590, x264 could also crash (SIGSEGV, HTTP 500). | measured | Scale before the tonemap for pictures; cap the size of full-size outputs; or a larger `MMP_WORKER_MEMORY_MB` for fewer workers. |
| **Profile 5 is slow.** 1080p: about 3.6 s of wall time and 6.7 s of CPU more for each second of video. 4K60P: 9 s of wall time and 23 s of CPU for each second of video (10 s trim of hevc_4K60P profile 5, 2026-12-13). | A long profile 5 video stops at the transcode time limit (`retry`, `TIMEOUT`): at a 1200 s limit, after about 2 min of 4K60P video (the 178 s hevc_4K60P file stopped at 1200 s). The caller's attempts then end in a failure. | measured | A 3D lookup table for each scene (the RPU changes rarely); or a larger `time_limits.transcode` for profile 5. |
| **Profile 5 edge cases.** No configuration record, not `yuv420p10le`, RPU with no display-management metadata. | Wrong colours, with a warning (see [architecture.md](architecture.md#dolby-vision-profile-5)). | inferred | |
| **Image formats not in the build:** JPEG XL, JPEG 2000, AVIF sequences (`.avifs`) in libvips, some BMP variants. | `vips_header` and `thumbnail` fail for them. | measured | Add the loaders if core needs them (not verified what core's hosts have). |
| **Shutdown** does not wait for a job whose caller already went away. | That job can stop at shutdown; its temporary output stays as `.mmp-*`. | inferred; not tested | Track the job tasks and wait for them. |
| **Not pinned:** x264 (`stable` branch) and the Alpine `-static` packages. | Two builds at different times can have different versions. | inferred | Pin x264 to a commit; use a dated Alpine image digest. |
| **Not done:** presigned URLs, aarch64. The admin port (health and metrics on a port of their own) is not decided. | | | |
| **libvips and ImageMagick steps have no step limit** in `/v1/media/process`. They cannot be stopped inside the worker. | A slow image step stops only at `time_limit_seconds` (504, the worker is killed). | inferred | Run them on a thread and retire the worker at the step limit. |
| **Not verified:** AVIF still images through libheif and dav1d (only `.avifs` sequences were in the samples, and they fail in libvips). | | not verified | |
| **Throughput** was measured on a workstation, not on the production nodes. | | | Run `tests/throughput.py` on a production node type. |

## Open questions

- core's story graph crops to an odd size on 4:2:2 and 4:4:4 sources and then fails. This service fixes it (scale
  before colour). Fix it in the core backend too? (No answer yet.)
- How many workers and how much memory for each pod? This depends on the throughput test and on the production
  video sizes.
- Must the service handle 8K sources at full size? If not, cap the size of full-size outputs.

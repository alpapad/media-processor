# Media API: `check` and `process`

Two calls for each uploaded file. The caller sends the file path and all the limits and options. The service does
the rest and writes the results to a folder that the caller gives.

| Call | When | What it does |
|---|---|---|
| `POST /v1/media/check` | In the upload request, before the caller stores the file | Finds the real file type. Checks the type, the size, the length, the pixels, the overlay, the crop and the trim. Writes a **clean original** (no metadata). |
| `POST /v1/media/process` | In the caller's background job | Makes the **optimal** file and the **thumbnail**, and the **NSFW frames** when asked. Chooses the path itself (remux, transcode, story, still image, animated image). |

The low-level `POST /v1/process` (one input and a list of ops, see [api.md](api.md)) stays. The test scripts use it.

## Rules for both calls

### Files

- All paths are absolute and must be inside `MMP_ROOT`, the folder that the caller and the service share (a
  ReadWriteMany volume in Kubernetes). The service does not read or write object storage.
- `output_dir` must exist. The service writes only fixed names into it (see each call). It writes each file as
  `.mmp-<pid>-<name>` first and renames it at the end. If a call fails, the service deletes the files that it wrote
  for that call. The caller deletes `output_dir` when it has copied the files.
- The input is never changed.

### Limits and options come from the caller

Each value that is a **setting or a plan limit** in the caller is a **required** field of the request. The service
has no default for these. A missing field is a `400`. Examples: the file size limit, the video length limit, the
CRF, the WebP quality, the widths, the megapixel limits, the ImageMagick limits and the time limits.

A **fixed rule** of the file formats stays in the service as a constant. Examples: the remux rules (H.264 level 4.2,
60.5 fps, AAC-LC), the crop and trim tolerances, the 9:16 overlay ratio, the largest overlay side (4096).
[decisions.md](decisions.md) lists each constant and where it comes from.

### Time

- `time_limit_seconds` (required) is the wall time for the whole call, at most `MMP_MAX_TIMEOUT_SECS` (default
  3600; a larger value is a `400`). When it ends, the server kills the worker and answers `504`
  (`retryable: true`, `reason: "TIMEOUT"`).
- In `process`, each FFmpeg step also has its own limit (`time_limits`: `remux`, `transcode`, `thumbnail`, `nsfw`).
  A step that is too slow stops, and the answer is `status: "retry"` with `reason: "TIMEOUT"`. The worker then
  exits, and the server starts a new one. The libvips and ImageMagick steps cannot be stopped inside the worker:
  only `time_limit_seconds` limits them.
- The CPU limit of a worker (RLIMIT_CPU) is only a backstop: wall time × the number of CPUs + 30 s. It cannot stop
  a job before the wall time ends.
- **The caller's HTTP timeout must be longer than `time_limit_seconds`.** If the caller stops waiting first and
  starts the job again, two jobs write into the same `output_dir`.

### Capacity

- The server has `MMP_MAX_WORKERS` workers. `MMP_CHECK_WORKERS` of them (default 1) are kept for `check`:
  `process` and `/v1/process` can use at most `MMP_MAX_WORKERS - MMP_CHECK_WORKERS` workers. So two long video
  jobs cannot stop the uploads.
- When no worker is free, the answer is `503` with `Retry-After: 1` at once. There is no queue in the service.

### Answer

HTTP status:

| Status | When | `retryable` |
|---|---|---|
| `200` | The call ran. The result is in the body (`status`), also when the file is refused or failed. | from the body |
| `400` | The request is not correct (JSON, a missing field, a path outside `MMP_ROOT`). `status: "bad_request"`. Do not send it again. | false |
| `503` | No free worker. `status: "retry"`. | true |
| `504` | `time_limit_seconds` ended; the worker was killed. `status: "retry"`, `reason: "TIMEOUT"`. | true |
| `500` | The worker died (crash, out of memory, CPU limit) or did not answer. `status: "retry"`, `reason: "WORKER_DIED"`. The caller's attempt count stops a file that kills a worker each time. | true |

Body of a `200`:

```json
{
  "status": "ok",
  "code": "OPTIMIZATION_SUCCESS",
  "retryable": false,
  "reason": null,
  "message": null,
  "...": "the fields of each call"
}
```

- `status`: `ok`, `rejected` (`check` only: the caller must refuse the upload), `failed` (permanent) or `retry`
  (transient: send the same call again later).
- `code`: the caller's result code. These are the names of the caller's own codes, so the caller can pass them on
  without a map.
- `reason`: a short machine name for a failure (for example `NO_VIDEO_TRACK`, `TOO_MANY_PIXELS`, `TIMEOUT`), or null.
- `message`: text for the logs, never for the end user.
- Every body also has `elapsed_ms`, `steps` (`name`, `ms` of each step), `mem` (`peak_rss_kb`, `cpu_ms` of the
  call), `versions` and `log` (FFmpeg and library warnings).

## `POST /v1/media/check`

### Request

```json
{
  "input": "/data/up/7f3c.bin",
  "declared_type": "image/heic",
  "output_dir": "/data/up/7f3c",
  "overlay": null,
  "crop": null,
  "trim": {"start_ms": 1200, "end_ms": null},
  "cover_time_ms": 3000,
  "time_limit_seconds": 60,
  "limits": {
    "image_types": ["image/png", "image/jpeg", "image/webp", "image/gif", "image/heic", "image/heif"],
    "video_types": ["video/mp4", "video/quicktime", "video/x-msvideo", "video/webm", "video/x-matroska",
                    "video/x-flv", "video/x-ms-wmv", "video/3gpp", "video/x-m4v"],
    "max_file_bytes": 524288000,
    "max_video_seconds": 180,
    "max_overlay_bytes": 10485760,
    "max_megapixels": 100,
    "max_megapixels_jpeg": 256
  },
  "clean": {"heic_to": "image/jpeg", "quality": 90}
}
```

| Field | Required | Meaning |
|---|---|---|
| `input` | yes | The uploaded file. |
| `declared_type` | no | The type that the client sent. Only for the answer (`type_mismatch`); the service uses the type that it finds in the file. |
| `output_dir` | yes | Where the clean original goes. |
| `overlay` | no | A story overlay PNG. Only for a video. |
| `crop` | no | `left`, `top`, `width`, `height`: fractions (0..1) of the upright video. Only for a video. |
| `trim` | no | `start_ms`, `end_ms` (each may be null). Only for a video. |
| `cover_time_ms` | no | The thumbnail time, in the trimmed video. |
| `limits.image_types`, `limits.video_types` | yes | The allowlists. Exact types; `image/jpg` is read as `image/jpeg`. |
| `limits.max_file_bytes` | yes | The plan's file size limit, in bytes. |
| `limits.max_video_seconds` | yes | The plan's length limit; null = no limit. |
| `limits.max_overlay_bytes` | yes | The size limit of the overlay. |
| `limits.max_megapixels`, `limits.max_megapixels_jpeg` | yes | Images above this are refused at once, before any decode. |
| `clean.heic_to` | yes | The type of a clean HEIC/HEIF original: `image/jpeg` or `image/webp`. |
| `clean.quality` | yes | The quality of that re-encode (1..100). |

### Order of the checks

The first check that fails gives the answer (`status: "rejected"`). The order and the codes are the caller's:

| # | Check | Code |
|---|---|---|
| 1 | The file is empty. | `EMPTY_FILE` |
| 2 | The real type is not on an allowlist, or the service cannot find the type. | `UNSUPPORTED_FILE_TYPE` |
| 3 | An overlay with a file that is not a video. | `OVERLAY_NOT_ALLOWED` |
| 4 | The overlay is empty, larger than `max_overlay_bytes`, not a PNG, larger than 4096 px a side, or not 9:16 ± 2 %. | `INVALID_OVERLAY` |
| 5 | A crop with a file that is not a video. | `CROP_NOT_ALLOWED` |
| 6 | A crop that is not finite, has a side under 0.01, or goes outside the video (tolerance 1e-6). | `INVALID_CROP` |
| 7 | A trim with a file that is not a video. | `TRIM_NOT_ALLOWED` |
| 8 | A trim on a video with no known length, a negative start or end, an end more than 200 ms after the end, or a span under 100 ms. | `INVALID_TRIM` |
| 9 | The file is larger than `max_file_bytes`. | `FILE_TOO_LARGE` |
| 10 | The video (the trimmed span when there is a trim) is longer than `max_video_seconds`; whole seconds, rounded down. When the length is not known, the check passes and `warnings` has `LENGTH_UNKNOWN`. | `VIDEO_TOO_LONG` |
| 11 | An image above `max_megapixels` (`max_megapixels_jpeg` for JPEG). This check is new: the caller made it only in the background job. | `TOO_MANY_PIXELS` |

### Answer

```json
{
  "status": "ok", "code": "OK", "retryable": false,
  "kind": "image",
  "type": "image/heic",
  "type_mismatch": false,
  "animated": false,
  "width": 3024, "height": 4032,
  "duration_seconds": null,
  "trim": null,
  "cover_time_ms": null,
  "clean_original": {"path": "/data/up/7f3c/clean.jpg", "type": "image/jpeg", "bytes": 2140221,
                     "width": 3024, "height": 4032, "changed": true},
  "clean_original_code": null,
  "warnings": []
}
```

- `type`: the real type. The caller stores this type, not `declared_type`.
- `width`, `height`: the display size (after the EXIF orientation of an image, after the rotation of a video).
- `trim`: the trim to store, with both ends set; null when the trim keeps the whole video.
- `cover_time_ms`: null when it is 0 or less; else at most the length (of the trimmed span).
- `clean_original`: the file to store as the original, or null. `changed: false` means that the file had no
  metadata to remove; the caller can store the input as it is.
- `clean_original_code`: why there is no clean original: `CLEAN_NOT_SUPPORTED` (no rule for this type) or
  `CLEAN_FAILED` (the file could not be read; `clean_original_error` says why). The upload is still `ok`; the caller
  stores the input and serves it only when `process` makes the optimal file.

### The clean original

| Type | What the service does | Name |
|---|---|---|
| JPEG | Removes the APP segments except JFIF, ICC and Adobe, and the comments. Keeps the EXIF orientation as a one-tag EXIF block. No re-encode. (Core's `JpegMetadataStripper`.) | `clean.jpg` |
| PNG and APNG | Keeps the chunks that the picture needs (IHDR, PLTE, IDAT, IEND, tRNS, cHRM, gAMA, iCCP, sBIT, sRGB, cICP, mDCV, cLLI, pHYs, acTL, fcTL, fdAT). Removes the others (tEXt, zTXt, iTXt, eXIf, tIME, and private chunks). No re-encode. | `clean.png` |
| WebP | Keeps VP8, VP8L, VP8X, ALPH, ANIM, ANMF and ICCP. Removes EXIF and XMP and private chunks, and sets the VP8X flags and the RIFF size again. | `clean.webp` |
| GIF | Removes comment and plain-text extensions and application extensions other than the loop (NETSCAPE2.0 and ANIMEXTS1.0). | `clean.gif` |
| HEIC, HEIF | Decodes with libvips and encodes to `clean.heic_to` at `clean.quality`. The orientation goes into the pixels. The ICC profile stays (so a Display P3 photo stays P3). All other metadata goes. The type changes, so the answer gives the new `type`. | `clean.jpg` or `clean.webp` |
| Video | Copies the video and audio streams into the same container type (no re-encode). Removes container and stream metadata (GPS, device), chapters, and data, subtitle and attachment streams. Keeps the rotation. When this container cannot take a stream copy, the answer is `CLEAN_FAILED`. | `clean.<ext of the type>` |

## `POST /v1/media/process`

### Request

```json
{
  "input": "/data/job/7f3c/original.mov",
  "type": "video/quicktime",
  "output_dir": "/data/job/7f3c/out",
  "overlay": "/data/job/7f3c/overlay.png",
  "crop": null,
  "story_crop": null,
  "trim": {"start_ms": 1200, "end_ms": 9000},
  "cover_time_ms": 3000,
  "nsfw": {"frames": 10, "interval_seconds": 3, "size": 224},
  "time_limit_seconds": 2700,
  "time_limits": {"remux": 300, "transcode": 1200, "thumbnail": 120, "nsfw": 120},
  "thumbnail_width": 320,
  "webp_quality": 80,
  "video": {"crf": 28, "preset": "veryfast", "max_short_side": 1080, "remux_max_bitrate": 8000000},
  "image": {"optimal_width": 1920, "max_megapixels": 100, "max_megapixels_jpeg": 256, "magick_max_side": 3840},
  "magick": {"memory_mb": 1024, "map_mb": 1024, "area_mp": 128, "max_side": 20000, "disk_mb": 2048}
}
```

| Field | Required | Meaning |
|---|---|---|
| `input` | yes | The original (the clean original when there is one). |
| `type` | yes | The `type` from `check`. It chooses image or video; GIF and WebP can be animated. The service does not read the type from the file again: send the `type` that `check` gave. |
| `output_dir` | yes | Where the outputs go. |
| `overlay` | no | The story overlay PNG. With an overlay or a `story_crop`, the video goes to the story canvas. |
| `crop` | no | A feed post crop (fractions). Forces a transcode at the video's own size. |
| `story_crop` | no | A story crop (fractions). Forces the story transcode. |
| `trim` | no | Both ends set, as `check` gave them. Forces a transcode. |
| `cover_time_ms` | no | The thumbnail time in the output video. |
| `nsfw` | no | Make NSFW frames: `frames` (at most this many seek frames from a video), `interval_seconds` (the step when the length is not known), `size` (square side). Null = none. |
| `time_limit_seconds` | yes | The wall time of the call. |
| `time_limits` | yes | The limit of each FFmpeg step, in seconds: `remux` (also the animated WebP), `transcode`, `thumbnail`, `nsfw` (all the NSFW runs together). |
| `thumbnail_width` | yes | The width of every thumbnail. |
| `webp_quality` | yes | The quality of every lossy WebP: the photo variants, the animated WebP, the video thumbnail. |
| `video.*` | yes for a video | CRF, x264 preset, short-side cap (0 = none), the remux bitrate limit. |
| `image.*` | yes for an image | The optimal width, the megapixel limits, the ImageMagick resize cap. |
| `magick.*` | yes for an image | ImageMagick resource limits for this call. |

### Video path

The same order as the caller's `MediaOptimizationService.writeOptimalMp4`:

1. Probe. No video stream: `failed`, `reason: "NO_VIDEO_TRACK"`. The probe cannot be read: `retry`.
2. With `overlay` or `story_crop`: the story transcode (9:16 canvas, overlay on top, trim).
3. Else with `crop` or `trim`: the edited transcode (crop, trim, short-side cap).
4. Else the remux rules (`VideoRemuxPolicy`): `remux`, `remux_reencode_audio`, or `transcode`. When the remux fails,
   the transcode runs.
5. A transcode that fails with audio is done again with no audio, but only when the audio stream does not decode
   (for example xHE-AAC).
6. The thumbnail is cut **from the output MP4** at `cover_time_ms` (else the last frame when the time is after the
   end, else the first frame), `thumbnail_width` wide, WebP at `webp_quality`.

### Image path

The same order as `MediaOptimizationService.optimizeImage`:

1. GIF or WebP with more than one frame (core asks ffprobe for `nb_frames`; the service counts the frame blocks of
   the file, which needs no decode): an animated WebP, `optimal_width` wide (never larger than the source), and a thumbnail from the
   first frame, `thumbnail_width` wide.
2. The megapixel limit: `failed`, `reason: "TOO_MANY_PIXELS"`.
3. An ICC profile with a gamut wider than sRGB: a Display P3 master; else sRGB.
4. The master with libvips (shrink-on-load, auto-orient); if libvips cannot read the file, ImageMagick (with the
   `magick.*` limits), then libvips. Both fail: `failed`, `reason: "DECODE_FAILED"`.
5. PNG or WebP whose alpha is really used: lossless WebP. Else lossy WebP, and an alpha band is put on white.
6. The thumbnail (`thumbnail_width`, always sRGB) and the optimal (`optimal_width`, P3-tagged for a P3 master). Never
   larger than the master.

### Answer

```json
{
  "status": "ok", "code": "OPTIMIZATION_SUCCESS", "retryable": false, "reason": null,
  "kind": "video",
  "path": "transcode", "path_reason": "story_overlay",
  "audio": "kept",
  "optimal": {"path": "/data/job/7f3c/out/optimal.mp4", "type": "video/mp4", "bytes": 4183221,
              "width": 1080, "height": 1920, "duration_seconds": 7.8},
  "thumbnail": {"path": "/data/job/7f3c/out/thumbnail.webp", "type": "image/webp", "bytes": 14210,
                "width": 320, "height": 568, "frame": "cover"},
  "nsfw_frames": {"path": "/data/job/7f3c/out/nsfw.rgb", "count": 11, "width": 224, "height": 224,
                  "format": "rgb24"},
  "nsfw_error": null
}
```

- `path`: `remux`, `remux_reencode_audio`, `transcode`, `animated`, `still`. `path_reason`: why (the first remux
  rule that failed, `story_overlay`, `story_crop`, `post_crop`, `trim`, `remux_failed`, `compliant`).
- `audio`: `kept`, `dropped` (the audio did not decode, so the video has no sound), or `none`.
- `optimal.width`, `optimal.height`: the display size of the output (rotation included). Null for an animated WebP,
  as in the caller.
- Image answers also have `encoding` (`lossy` or `lossless`), `gamut` (`srgb` or `display-p3`) and `decoder`
  (`vips` or `magick`).
- A thumbnail is required: when it fails, the call fails and the optimal is deleted.
- The NSFW frames are not required: when they fail, `status` stays `ok`, `nsfw_frames` is null and `nsfw_error`
  says why. `nsfw.rgb` holds `count` frames one after the other, each raw RGB, `size × size × 3` bytes (as core's
  `NsfwFrameExtractor` gives them to the model). A video: up to `frames` seek frames from the optimal MP4, then the
  thumbnail. An animated GIF: `frames` frames over its length. A still photo: its thumbnail.

### Status and code

| Case | `status` | `code` | `reason` |
|---|---|---|---|
| Done | `ok` | `OPTIMIZATION_SUCCESS` | — |
| No video stream | `failed` | `OPTIMIZATION_FAILED` | `NO_VIDEO_TRACK` |
| Too many pixels | `failed` | `OPTIMIZATION_FAILED` | `TOO_MANY_PIXELS` |
| libvips and ImageMagick cannot decode | `failed` | `OPTIMIZATION_FAILED` | `DECODE_FAILED` |
| FFmpeg failed (not a timeout) | `failed` | `OPTIMIZATION_FAILED` | `FFMPEG_FAILED` |
| No thumbnail | `failed` | `OPTIMIZATION_FAILED` | `THUMBNAIL_FAILED` |
| libvips cannot encode the WebP | `failed` | `OPTIMIZATION_FAILED` | `ENCODE_FAILED` |
| The outputs cannot be renamed into `output_dir` | `failed` | `OPTIMIZATION_FAILED` | `OUTPUT_FAILED` |
| The probe cannot read the file | `retry` | `OPTIMIZATION_TRANSIENT_FAILURE` | `PROBE_FAILED` |
| A step was too slow | `retry` | `OPTIMIZATION_TRANSIENT_FAILURE` | `TIMEOUT` |

The caller keeps its own attempt count. A `retry` after the last attempt is a failure for the caller.

A `400`, `500`, `503` or `504` has no `code`: use its `status` and `retryable` (see [Answer](#answer)).

# Media API: one call, `POST /v1/media/run`

One request for each uploaded file. The caller sends where the file is, every rule and every option, and where
each result goes. The service checks the file against the caller's limits, makes the results, stores them and
answers with the facts that it found and what it made. The caller needs no second call and no step in between.

**The service holds no business rule.** It knows how to decode, convert, encode, strip metadata and move bytes.
Which types are allowed, the limits of a plan, when a video may be copied instead of encoded, the sizes, the
qualities, the story canvas, how NSFW frames are sampled, what is required and what may fail: all of it is in the
request. A missing field is a `400`; the service has no default for any of it.

The low-level `POST /v1/process` (one input and a list of ops, see [api.md](api.md)) stays for the test scripts.

## The flow of a call

1. **Download** the input (and the overlay) into a work folder of the worker. More than `max_input_bytes` stops
   the download.
2. **Facts.** The real type (from the bytes, never from a name or a header) and the size; for a video the probe
   (length, display size, codecs, colour tags, audio streams); for an image the header (size, frames).
3. **Plan.** The first plan whose `when` matches the facts. An empty file or no plan: `rejected`.
4. **Checks.** Every limit and edit of the plan is checked, and **every** failure is listed (`violations`), in no
   order of importance. Any failure: `rejected`, nothing is made.
5. **Outputs**, in the order of the request. An output can use an earlier one (`from`).
6. **Upload** each output that has a destination, after all outputs are made. When a required output failed,
   nothing is uploaded.
7. The work folder is deleted.

## Files: sources and destinations

A **source** is one of:

```json
{"url": "https://s3.example/bucket/key?X-Amz-...", "headers": {}}
{"path": "/data/in/7f3c.mov"}
```

A **destination** is one of:

```json
{"url": "https://storage.googleapis.com/bucket/key?X-Goog-...", "headers": {"Content-Type": "video/mp4"}}
{"path": "/data/out/7f3c/optimal.mp4"}
```

- `url`: a pre-signed URL (S3 or GCS V4) or any HTTP(S) URL. The service sends `GET` (source) or `PUT`
  (destination) with exactly `headers` (may be left out), and nothing of its own except `Content-Type` and
  `Content-Length` on a `PUT`. A `Content-Type` in `headers` wins (sign it when the key must have a fixed type);
  else the service sends the type of the output (see each op). An upload has a fixed `Content-Length` (S3 refuses
  a chunked upload to a signed URL). Redirects are not followed.
- `path`: only inside `MMP_ROOT` (a volume shared with the caller). An output is written under a temporary name
  and renamed at the end. For tests and local use.
- TLS: the Mozilla roots built into the binary, or the PEM file `MMP_CA_FILE` instead of them (a private CA; put
  the public roots in the same file when both are needed).
- The service never lists, deletes or reads back an object. When an upload fails after others succeeded, the
  answer lists what was stored (`uploaded`), so the caller can delete it.
- The input and the outputs are on disk in `MMP_WORK_DIR` (default `/tmp`) until the call ends: give each worker
  room for the largest input plus its outputs. The server does not start when it cannot write there.
- A store's error in `error.message` keeps only its `Code` and `Message` (S3 and GCS repeat the signed request in
  their other fields), and a URL in a message loses its query.

## Request

```json
{
  "input": {"url": "<signed GET>"},
  "max_input_bytes": 267386880,
  "time_limit_seconds": 1800,
  "edits": {
    "trim": {"start_ms": 1200, "end_ms": null, "end_tolerance_ms": 200, "min_span_ms": 100},
    "crop": null,
    "overlay": {"source": {"url": "<signed GET>"}, "max_bytes": 10485760, "max_side": 4096,
                "aspect": [9, 16], "aspect_tolerance": 0.02},
    "cover_ms": 3000
  },
  "plans": ["...see Plans..."]
}
```

| Field | Required | Meaning |
|---|---|---|
| `input` | yes | The source of the uploaded file. |
| `max_input_bytes` | yes | The download stops above this (`error.kind: too_large`). Set it to the largest `max_bytes` of the plans, or above: a plan's `max_bytes` is a check, with a violation. |
| `time_limit_seconds` | yes | The wall time of the whole call, downloads and uploads included, at most `MMP_MAX_TIMEOUT_SECS`. |
| `edits` | no | What the user asked for. Each of `trim`, `crop`, `overlay` is checked by the plan, and refused by a plan that does not allow it. |
| `edits.trim` | no | `start_ms`, `end_ms` (each may be null: the start, the end), `end_tolerance_ms` (an end at most this far past the length means the end), `min_span_ms` (a shorter span is refused). |
| `edits.crop` | no | `left`, `top`, `width`, `height`: fractions (0..1) of the upright video; `min_side` (the smallest width or height kept), `edge_tolerance` (how far past an edge still counts as inside). |
| `edits.overlay` | no | A PNG drawn over the video: `source`, `max_bytes`, `max_side` (the largest width or height in its header), `aspect` (`[w, h]`) and `aspect_tolerance` (relative). |
| `edits.cover_ms` | no | The time of the cover frame in the kept video (after the trim). Used by `frame` with `at: cover`; ignored by a plan that does not allow `cover`. |
| `plans` | yes | At least one. |

### What the service does with the edits

- **Trim:** the length comes from the probe. The kept span is `start_ms` (or 0) to `min(end_ms, length)` (or the
  length). It fails when the length is not known, a value is negative, the end is more than `end_tolerance_ms`
  after the length, or the span is under `min_span_ms`. A trim that keeps the whole video is no trim
  (`facts.trim` is null, `trimmed` is false).
- **Crop:** fails when a value is not finite or negative, `width` or `height` is under `min_side`, or the crop goes
  more than `edge_tolerance` past an edge. A crop a hair past an edge is pulled back inside.
- **Overlay:** fails when the file is empty, larger than `max_bytes`, not a PNG, larger than `max_side` a side
  (header), or its width / height is more than `aspect_tolerance` (relative) from `aspect`.
- **Cover:** 0 or less is no cover. A time past the kept length is the kept length (`facts.cover_ms`).

## Plans

```json
{
  "name": "video",
  "when": {"types": ["video/mp4", "video/quicktime"], "animated": null},
  "limits": {"max_bytes": 188743680, "max_duration_ms": 180000, "duration_unknown": "pass",
             "max_pixels": null, "max_animation_pixels": null, "max_short_side": 2160},
  "allow_edits": ["trim", "crop", "overlay", "cover"],
  "outputs": ["...see Outputs..."]
}
```

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | Echoed in the answer (`plan`). |
| `when.types` | yes | Exact types (`image/jpg` is read as `image/jpeg`). |
| `when.animated` | yes, may be null | `true`: only a GIF or WebP with more than one frame; `false`: only one that is not; null: either. |
| `limits.max_bytes` | yes | The file size limit. |
| `limits.max_duration_ms` | yes, may be null | The length limit, on the kept span when there is a trim. Compared in whole seconds, rounded down (`floor(length_s) > floor(max_ms / 1000)` fails). |
| `limits.duration_unknown` | yes | `pass` or `reject`: when a length limit is set and the length is not known. `pass` adds the warning `duration_unknown`. |
| `limits.max_pixels` | yes, may be null | Width × height of a still image above this: refused before any decode. When the header cannot be read, the check passes (ImageMagick's limits of `fallback_decoder` still apply). |
| `limits.max_animation_pixels` | yes, may be null | Width × height × frames of an animated WebP above this: refused (libvips holds every frame at once). |
| `limits.max_short_side` | yes, may be null | The shorter of the displayed width and height (after rotation) above this: refused before any processing. Any media whose size is known: the probe for a video, the header for an image. When the size is not known, the check passes. 2160 allows 4K and refuses 8K. |
| `allow_edits` | yes | The edits that this plan accepts: `trim`, `crop`, `overlay`, `cover`. A trim, crop or overlay in the request that is not here is a violation (`edit_not_allowed`). |
| `outputs` | yes | In order. |

## Outputs

```json
{"name": "optimal", "to": {"url": "<signed PUT>"}, "required": true, "time_limit_seconds": 1200,
 "choose": [
   {"op": "remux", "audio": "copy", "audio_max_channels": 2,
    "if": {"edited": false, "container_in": ["mp4", "mov"], "video_codec_in": ["h264"]}},
   {"op": "transcode", "codec": "h264", "crf": 28, "preset": "veryfast", "max_short_side": 1080, "...": "..."}
 ]}
```

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | Unique; not `input`. Later outputs use it in `from`, and the answer uses it as a key. |
| `to` | yes, may be null | The destination; null: made only for later outputs, never stored. |
| `required` | yes | `true`: when it fails, the call fails and nothing is stored. `false`: its failure is in the answer, and the others go on. An output whose `from` failed fails too. |
| `time_limit_seconds` | yes | The limit of each FFmpeg run of this output (`sample_frames`: of all its runs together). A run that is still busy stops (`timeout`), and the worker is replaced after the call. libvips and ImageMagick steps cannot be stopped inside the worker: only the call's limit stops them. |
| `op` and its fields, or `choose` | yes | One op, or a list of ops that are tried in order (see Choose). |

### Choose

Each item of `choose` is an op with an optional `if` (see Conditions) and an optional `time_limit_seconds` (instead
of the output's). The service tries the items in order: it skips an item whose `if` does not hold, and an item that
fails gives way to the next one. The output fails when the
last item fails or no item holds. The answer lists what happened to each item (`tried`).

### Ops

Each op works on `from`: `input` (the default) or an earlier output's name.

| Op | Fields | Makes | Type sent |
|---|---|---|---|
| `strip_metadata` | — | The file with its metadata removed, with no re-encode (see below). Fails for a type that it has no rule for. | the input's |
| `image` | `width`, `master`, `colour`, `format`, `quality`, `lossless`, `alpha`, `background`, `keep_icc`, `fallback_decoder` | A still picture, upright (EXIF orientation applied). | `image/webp`, `image/jpeg` |
| `animated_webp` | `width`, `quality`, `upscale` | An animated WebP of every frame. | `image/webp` |
| `remux` | `audio`, `audio_max_channels` | An MP4 with the video stream copied. | `video/mp4` |
| `transcode` | `codec`, `crf`, `preset`, `max_short_side`, `canvas`, `use_trim`, `use_crop`, `use_overlay`, `audio`, `audio_undecodable` | An H.264 MP4, 8-bit 4:2:0, BT.709 SDR, limited range, square pixels. | `video/mp4` |
| `frame` | `at`, `width`, `format`, `quality` | One picture of a video or an animation. | `image/webp`, `image/jpeg`, `image/png` |
| `sample_frames` | `size`, `method`, `count`, `interval_seconds`, `append`, `append_only_if_sampled` | Raw RGB frames, one after the other, each `size × size × 3` bytes. | `application/octet-stream` |

**`strip_metadata`:**

| Type | What it does |
|---|---|
| JPEG | Removes the APP segments except JFIF, ICC and Adobe, and the comments. Keeps the EXIF orientation as a one-tag EXIF block. |
| PNG, APNG | Keeps the chunks that the picture needs (IHDR, PLTE, IDAT, IEND, tRNS, cHRM, gAMA, iCCP, sBIT, sRGB, cICP, mDCV, cLLI, pHYs, acTL, fcTL, fdAT); removes the others. |
| WebP | Keeps VP8, VP8L, VP8X, ALPH, ANIM, ANMF and ICCP; removes EXIF, XMP and private chunks. |
| GIF | Removes comment and plain-text extensions, and application extensions other than the loop. |
| Video | Copies the video and audio streams into the same container type. Removes container and stream metadata, chapters, and data, subtitle and attachment streams. Keeps the rotation and the Dolby Vision configuration. |

The answer has `changed: false` when the file had nothing to remove (the bytes are the same).

**`image`:**

- `master`: null, or `{"width", "colour"}`: decode once at `master.width` (never wider than the source) into a
  master that later `image` outputs with the same `master` share. `master.colour`: `srgb`, or `wide` (a Display P3
  master when the ICC profile of the source has a gamut wider than sRGB, else sRGB). Null: the output is made from
  the source at its own width.
- `width`: the output width, never wider than the master or the source; null: full size.
- `colour`: `srgb` (converted to sRGB, no profile), `master` (the master's colours) or `keep` (see below).
- `format`: `webp` or `jpeg`. `quality`: 1 to 100. `lossless`: WebP only (`quality` is then ignored).
- `alpha`: `keep` or `flatten` (on `background`, `[r, g, b]`). JPEG always flattens.
- `keep_icc`: keep the ICC profile of a Display P3 master (`colour: master`). An sRGB output has no profile (a
  picture with no profile is shown as sRGB). All other metadata goes.
- `colour: keep` (with `width` and `master` null): the whole image, upright, with its own colours and no colour
  conversion (`keep_icc` keeps its profile). For a re-encode of a format that has no `strip_metadata` (HEIC).
- `fallback_decoder`: null, or `{"magick": {"memory_mb", "map_mb", "area_mp", "max_side", "disk_mb",
  "max_output_side"}}`: when libvips cannot read the file, ImageMagick decodes it (with these resource limits) to an
  upright sRGB picture of at most `max_output_side` a side, and libvips goes on from there. The master is then
  sRGB.
- The answer has `decoder` (`vips` or `magick`), `gamut` (`srgb` or `display-p3`), `width`, `height`.

**`animated_webp`:** `width`: the output width; with `upscale: false` never wider than the source. `quality`: 1 to
100. A GIF is converted by FFmpeg, a WebP by libvips.

**`remux`:** `audio`: `copy` (the first decodable audio stream as it is) or `aac` (encoded, mixed down to
`audio_max_channels` when it has more). The answer has `audio` (`kept` or `none`), and `width` / `height` of the
input.

**`transcode`:**

- `codec`: `h264` (libx264). `crf`, `preset`: x264's.
- `max_short_side`: the short side of the output is at most this; never scaled up. 0: no cap.
- `canvas`: null, or `{"width", "height"}`: a frame of this shape (a story: `1080 × 1920`). The frame is at most
  `canvas.width` wide (and at most `max_short_side`), not wider than the video needs; the video fits inside it,
  centred, on black. `use_overlay` needs a `canvas` (the overlay is scaled to the frame).
- `use_trim`, `use_crop`, `use_overlay`: apply the checked edit (the trim cuts video and audio alike). An edit that
  is not in the request is ignored.
- `audio`: `aac` (the first audio stream that FFmpeg can decode, encoded to AAC) or `none`.
- `audio_undecodable`: `drop`: when the encode fails and the audio stream does not really decode (for example
  xHE-AAC), the video is made again without sound; `fail`: the output fails.
- HDR (HLG, PQ, Dolby Vision 5 and 8) is tone-mapped to SDR, after the scale-down.
- The answer has `audio` (`kept`, `dropped` or `none`), `width`, `height`, `duration_ms`.

**`frame`:**

- `at`: `cover`: at the cover time (`facts.cover_ms`). A time past the end gives the last frame; a cover that cannot
  be cut gives the first frame. No cover: the first frame. `first`: the first frame. The answer has `frame`
  (`cover`, `last` or `first`).
- From an animation (GIF, WebP) or a picture: its first frame. HDR frames are tone-mapped.
- `width`; `upscale`: a video frame narrower than `width` is scaled up to it (core's thumbnail does). A picture or
  an animation frame is never wider than the source. A video frame for `webp` is encoded by FFmpeg (core's
  thumbnail), the others by libvips. `format`: `webp`, `jpeg` or `png`; `quality` for `webp` and `jpeg`.

**`sample_frames`:**

- `method`: `slots`: one frame from the middle of each of `count` equal slots of the length (a seek each). When the
  length is not known, or the first slot gives nothing: one frame each `interval_seconds` from the start, at most
  `count`. `spread`: an animation: at most `count` frames spread over its length (a GIF by time; a WebP by its
  frame delays, every frame when it has `count` or fewer), with the same fallback for a GIF. `single`: one frame
  (of a picture).
- `append`: names of earlier outputs (pictures) that are added after the frames, each scaled the same way.
  `append_only_if_sampled: true`: nothing is added when no frame could be sampled.
- Each frame is squeezed to `size × size` with a bilinear scale. The answer has `count`, `width`, `height`. No
  frame at all: the output fails.

### Conditions (`if`)

All the conditions of an `if` must hold. They are about the input (its probe or its header) and the edits. A
condition on a value that is not known does not hold.

| Condition | Holds when |
|---|---|
| `edited` | `true`: the call uses a trim, a crop or an overlay; `false`: none of them. A trim that keeps all is no trim. |
| `trimmed`, `cropped`, `overlay` | The same, for one edit. |
| `container_in` | One of the container names of the probe is in the list (`mp4`, `mov`, `matroska`, ...). |
| `video_codec_in`, `video_profile_in`, `pix_fmt_in` | The video stream's codec, profile, pixel format is in the list (lower case). |
| `max_video_level` | The level that FFmpeg gives (H.264: × 10, so `42` is 4.2) is at most this. |
| `transfer_in`, `primaries_in`, `matrix_in` | The colour tag is in the list (`""` matches a missing tag). |
| `max_short_side` | The short side of the coded video is at most this. |
| `max_fps` | The average frame rate is at most this. |
| `max_bitrate` | The video stream's bitrate (else the file's) is at most this. |
| `audio` | `{"codec_in", "profile_in", "max_channels", "or_none"}` (each may be left out): the first decodable audio stream matches; with `or_none: true`, a file with no decodable audio also holds. |
| `alpha_used` | The image has an alpha band with a pixel that is not fully opaque (measured on this item's master, or on the source). |
| `wide_gamut` | The ICC profile of the image has a gamut wider than sRGB. |

For each skipped item, the answer gives the first condition that failed and the value found (`video_codec=hevc`).

## Answer

```json
{
  "status": "done",
  "plan": "video",
  "facts": {
    "type": "video/quicktime", "kind": "video", "bytes": 48211234, "animated": false,
    "width": 1080, "height": 1920, "duration_ms": 12480, "trim": {"start_ms": 1200, "end_ms": 12480},
    "cover_ms": 3000,
    "video": {"container": "mov,mp4,m4a,3gp,3g2,mj2", "codec": "hevc", "profile": "main 10", "level": 153,
              "pix_fmt": "yuv420p10le", "fps": 29.97, "bit_rate": 30120000, "transfer": "arib-std-b67",
              "primaries": "bt2020", "matrix": "bt2020nc", "width": 1920, "height": 1080, "rotation": -90},
    "audio": {"codec": "aac", "profile": "lc", "channels": 2}
  },
  "violations": [],
  "warnings": [],
  "outputs": {
    "original": {"status": "ok", "op": "strip_metadata", "type": "video/quicktime", "bytes": 48200012,
                 "changed": true, "stored": true},
    "optimal": {"status": "ok", "op": "transcode", "chosen": 1,
                "tried": [{"op": "remux", "skipped": "edited=true"}, {"op": "transcode", "ok": true}],
                "type": "video/mp4", "bytes": 4183221, "width": 1080, "height": 1920, "duration_ms": 11280,
                "audio": "kept", "stored": true},
    "thumbnail": {"status": "ok", "op": "frame", "frame": "cover", "type": "image/webp", "bytes": 14210,
                  "width": 320, "height": 568, "stored": true},
    "nsfw": {"status": "ok", "op": "sample_frames", "count": 11, "width": 224, "height": 224,
             "type": "application/octet-stream", "bytes": 1655808, "stored": true}
  },
  "uploaded": ["original", "optimal", "thumbnail", "nsfw"],
  "error": null
}
```

| `status` | When |
|---|---|
| `done` | Every required output was made and stored. An optional output may have `status: failed`. |
| `rejected` | The file is empty, no plan matched, or a check failed (`violations`). Nothing was made or stored. |
| `failed` | The input could not be downloaded, a required output failed, or an upload failed. `error` says why. |

- `violations`: every failed check, in no order. Each has `check` and the values found: `empty`, `type` (`type`),
  `max_bytes` (`bytes`, `max`), `max_duration_ms` (`duration_ms`, `max`), `duration_unknown`, `max_pixels`
  (`pixels`, `max`), `max_animation_pixels` (`pixels`, `frames`, `max`), `max_short_side` (`short_side`, `max`), `edit_not_allowed` (`edit`), `trim`,
  `crop`, `overlay` (`message`). After `type` (no plan), only `empty` can be with it.
- `error`: `{"output", "kind", "message", "http_status"}`. `kind`: `download` (the input or the overlay, with the
  HTTP status when the server answered), `too_large` (the download passed `max_input_bytes`), `media` (the file
  cannot be decoded or converted: a retry gives the same answer), `timeout` (an output's time limit), `upload`,
  `internal` (a library could not start, a full disk). The caller decides what to retry.
- `uploaded`: the outputs that were stored, also when the call failed.
- Each output: `status` (`ok`, `failed`, or `skipped` when a required output failed before it), `error` when it
  failed (as above), and `stored`.
- `facts.video`, `facts.audio`: the probe values that the conditions use (null when there is none).
- Every answer also has `elapsed_ms`, `steps` (name and `ms` of each step), `mem` (`peak_rss_kb`, `cpu_ms`),
  `versions`, `log` (FFmpeg and library warnings) and `worker`.

HTTP status:

| Status | When |
|---|---|
| `200` | The call ran: `done`, `rejected` or `failed`. |
| `400` | The request is not correct (JSON, a missing field, a path outside `MMP_ROOT`). Do not send it again. |
| `503` | No free worker; `Retry-After: 1`. There is no queue in the service. |
| `504` | `time_limit_seconds` ended; the worker was killed. What was stored before is not listed. |
| `500` | The worker died (crash, out of memory, CPU limit). |

## Core's rules as a request

[media-run-core.md](media-run-core.md) is the request that reproduces core's upload checks and
`MediaOptimizationService` (photos, animated GIF and WebP, HEIC, videos, stories, edited posts) with core's
settings. `tests/media_run.py` builds the same request for its tests.

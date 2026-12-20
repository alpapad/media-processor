# core's rules as a `/v1/media/run` request

This is the request that makes `/v1/media/run` do what core does today for one upload: the checks of
`MediaFileService` (allowlists, plan limits, crop, trim, overlay) and the paths of `MediaOptimizationService`
(remux or transcode, story, edited post, photo, HEIC, animated GIF and WebP), with core's settings. It is printed by
`python3 tests/media_run.py --core`, and the test sends the same request (with test limits) and checks that the
files are the same bytes as the two calls that it replaced gave (`/v1/media/check` and `/v1/media/process`,
removed; see [testing.md](testing.md) and [results.md](results.md)).

The caller fills in the signed URLs, the plan limits of the uploader and the edits that the user asked for. The
service needs nothing else.

## Where each rule of core is

| core | In the request |
|---|---|
| `UploadMimeAllowlist` (image and video types) | `plans[].when.types`. A type that no plan has: `rejected`, `{"check": "type"}`. |
| `EMPTY_FILE` | Always checked: `{"check": "empty"}`. |
| Plan limits (`tier_limit`: size, length) | `plans[].limits.max_bytes`, `max_duration_ms` (the video plan only). |
| The HTTP body limit (256 MB) | `max_input_bytes`. |
| `CROP_NOT_ALLOWED`, `TRIM_NOT_ALLOWED`, `OVERLAY_NOT_ALLOWED` | `allow_edits` of the image plans is empty: `{"check": "edit_not_allowed"}`. |
| `INVALID_CROP` (`VideoCrop`: 0.01, 1e-6) | `edits.crop.min_side`, `edge_tolerance`. |
| `INVALID_TRIM` (`VideoTrim`: 200 ms, 100 ms) | `edits.trim.end_tolerance_ms`, `min_span_ms`. |
| `INVALID_OVERLAY` (PNG, 4096 px, 9:16 ± 2 %, size) | `edits.overlay.max_side`, `aspect`, `aspect_tolerance`, `max_bytes`. |
| `VIDEO_TOO_LONG` on the trimmed span, an unknown length passes | `max_duration_ms`, `duration_unknown: "pass"`. |
| `TOO_MANY_PIXELS` (100 MP, JPEG 256 MP) | `max_pixels` of each still plan (the JPEG plan has its own); `max_animation_pixels` of the animated WebP plan (all frames). |
| Not in core today: videos above 4K (short side over 2160) | `max_short_side: 2160` of the video plan: `{"check": "max_short_side"}`. Agreed on 2026-12-20 (decisions.md, "Sizes"); core must add it when it builds the request. |
| The clean original (`JpegMetadataStripper` and the others) | Output `original`: `strip_metadata`, not required (core stores the upload when cleaning fails). |
| HEIC/HEIF: the clean original is a JPEG at 90 | Output `original` of the `heic` plan: `image`, `colour: keep`, `format: jpeg`, `quality: 90`, `keep_icc`; required, because the photo outputs are made `from` it, as core optimises the stored JPEG. |
| `VideoRemuxPolicy` (MP4/MOV, H.264 baseline to high, level 4.2, yuv420p, SDR tags, short side 1080, 60.5 fps, 8 Mb/s; AAC-LC with at most 2 channels, else the audio is encoded) | The `if` of the two `remux` items of `optimal`. |
| A crop, a trim or an overlay forces the transcode | `"edited": false` in both `remux` items. A trim that keeps the whole video is no trim. |
| A failed remux falls back to the transcode | `choose`: a failed item gives way to the next. |
| `transcodeWithAudioFallback` (no sound only when the audio does not decode) | `audio_undecodable: "drop"`. |
| The story path (canvas 1080 × 1920, overlay, story crop) | Built by the caller for a story: `optimal` is one `transcode` with `canvas`, `use_overlay`, `use_crop`, `use_trim` (`core_plans(story=True)` in the test). |
| CRF 28, `veryfast`, short side 1080 | The `transcode` item. |
| The thumbnail: from the served MP4, at the cover time, 320 px, WebP 80 | Output `thumbnail`: `frame`, `from: optimal`, `at: cover`. |
| Photos: master 1920 px (Display P3 when wider than sRGB), thumbnail 320 px sRGB, optimal with the P3 profile | `master: {"width": 1920, "colour": "wide"}`; `thumbnail` with `colour: srgb`; `optimal` with `colour: master`, `keep_icc`. |
| Lossless only for a PNG or WebP whose alpha is really used; else lossy on white | The `png or webp` plan has a `choose` with `lossless` `if alpha_used`, then the lossy item with `alpha: flatten`. The other plans have only the lossy item. |
| libvips fails: ImageMagick (limits, 3840 px), then libvips | `fallback_decoder.magick`. |
| Animated GIF and WebP: animated WebP at 1920 (never wider), thumbnail from the first frame | The two animated plans. |
| `NsfwFrameExtractor`: a video's 10 slots plus its cover; a GIF's 10 frames over its length; an animated WebP's frames by their delays; a photo's thumbnail; 224 × 224 RGB | Output `nsfw` of each plan (not required). |
| Time limits: remux 5 min, transcode 20 min, thumbnail 2 min, NSFW 2 min | `time_limit_seconds` of each output and of the `remux` items. |
| `OPTIMIZATION_FAILED` / transient failure, the attempt count | Not in the service: the caller reads `status` and `error.kind` (`media` gives the same answer again; `timeout`, `download`, `upload`, `internal` may not). |

## The request

The plans are tried in order: `video`, then the animated GIF and WebP (`"animated": true`), then the still images.
Signed URLs and the limits of the uploader are placeholders.

```json
{
 "input": {"url": "<signed GET of the upload>"},
 "max_input_bytes": 268435456, "time_limit_seconds": 1800,
 "edits": {"trim": {"start_ms": 1200, "end_ms": null, "end_tolerance_ms": 200, "min_span_ms": 100}, "cover_ms": 3000},
 "plans": [
  {"name": "video", "when": {"types": ["video/mp4", "video/quicktime", "video/x-msvideo", "video/webm", "video/x-matroska", "video/x-flv", "video/x-ms-wmv", "video/3gpp", "video/x-m4v"], "animated": null},
   "limits": {"max_bytes": 188743680, "max_duration_ms": 180000, "duration_unknown": "pass", "max_pixels": null, "max_animation_pixels": null, "max_short_side": 2160},
   "allow_edits": ["trim", "crop", "overlay", "cover"],
   "outputs": [
    {"name": "original", "to": {"url": "<signed PUT of original>"}, "required": false, "time_limit_seconds": 300, "op": "strip_metadata"},
    {"name": "optimal", "to": {"url": "<signed PUT of optimal>"}, "required": true, "time_limit_seconds": 1200, "choose": [
      {"op": "remux", "audio": "copy", "audio_max_channels": 2, "time_limit_seconds": 300, "if": {"edited": false, "container_in": ["mp4", "mov"], "video_codec_in": ["h264"], "video_profile_in": ["baseline", "constrained baseline", "main", "high"], "max_video_level": 42, "pix_fmt_in": ["yuv420p"], "transfer_in": ["bt709", "smpte170m", "bt470bg", "unknown", "unspecified", ""], "primaries_in": ["bt709", "smpte170m", "bt470bg", "unknown", "unspecified", ""], "matrix_in": ["bt709", "smpte170m", "bt470bg", "unknown", "unspecified", ""], "max_short_side": 1080, "max_fps": 60.5, "max_bitrate": 8000000, "audio": {"codec_in": ["aac"], "profile_in": ["lc"], "max_channels": 2, "or_none": true}}},
      {"op": "remux", "audio": "aac", "audio_max_channels": 2, "time_limit_seconds": 300, "if": {"edited": false, "container_in": ["mp4", "mov"], "video_codec_in": ["h264"], "video_profile_in": ["baseline", "constrained baseline", "main", "high"], "max_video_level": 42, "pix_fmt_in": ["yuv420p"], "transfer_in": ["bt709", "smpte170m", "bt470bg", "unknown", "unspecified", ""], "primaries_in": ["bt709", "smpte170m", "bt470bg", "unknown", "unspecified", ""], "matrix_in": ["bt709", "smpte170m", "bt470bg", "unknown", "unspecified", ""], "max_short_side": 1080, "max_fps": 60.5, "max_bitrate": 8000000}},
      {"op": "transcode", "codec": "h264", "crf": 28, "preset": "veryfast", "max_short_side": 1080, "canvas": null, "use_trim": true, "use_crop": true, "use_overlay": false, "audio": "aac", "audio_undecodable": "drop"}
    ]},
    {"name": "thumbnail", "to": {"url": "<signed PUT of thumbnail>"}, "required": true, "time_limit_seconds": 120, "op": "frame", "from": "optimal", "at": "cover", "width": 320, "upscale": true, "format": "webp", "quality": 80},
    {"name": "nsfw", "to": {"url": "<signed PUT of nsfw>"}, "required": false, "time_limit_seconds": 120, "op": "sample_frames", "size": 224, "count": 10, "interval_seconds": 3, "append": ["thumbnail"], "append_only_if_sampled": true, "from": "optimal", "method": "slots"}
   ]},
  {"name": "animated image/gif", "when": {"types": ["image/gif"], "animated": true},
   "limits": {"max_bytes": 188743680, "max_duration_ms": null, "duration_unknown": "pass", "max_pixels": null, "max_animation_pixels": null, "max_short_side": null},
   "allow_edits": [],
   "outputs": [
    {"name": "original", "to": {"url": "<signed PUT of original>"}, "required": false, "time_limit_seconds": 300, "op": "strip_metadata"},
    {"name": "optimal", "to": {"url": "<signed PUT of optimal>"}, "required": true, "time_limit_seconds": 300, "op": "animated_webp", "width": 1920, "quality": 80, "upscale": false},
    {"name": "thumbnail", "to": {"url": "<signed PUT of thumbnail>"}, "required": true, "time_limit_seconds": 120, "op": "frame", "at": "first", "width": 320, "upscale": true, "format": "webp", "quality": 80},
    {"name": "nsfw", "to": {"url": "<signed PUT of nsfw>"}, "required": false, "time_limit_seconds": 120, "op": "sample_frames", "size": 224, "count": 10, "interval_seconds": 3, "append": [], "append_only_if_sampled": false, "method": "spread"}
   ]},
  {"name": "animated image/webp", "when": {"types": ["image/webp"], "animated": true},
   "limits": {"max_bytes": 188743680, "max_duration_ms": null, "duration_unknown": "pass", "max_pixels": null, "max_animation_pixels": 100000000, "max_short_side": null},
   "allow_edits": [],
   "outputs": [
    {"name": "original", "to": {"url": "<signed PUT of original>"}, "required": false, "time_limit_seconds": 300, "op": "strip_metadata"},
    {"name": "optimal", "to": {"url": "<signed PUT of optimal>"}, "required": true, "time_limit_seconds": 300, "op": "animated_webp", "width": 1920, "quality": 80, "upscale": false},
    {"name": "thumbnail", "to": {"url": "<signed PUT of thumbnail>"}, "required": true, "time_limit_seconds": 120, "op": "frame", "at": "first", "width": 320, "upscale": true, "format": "webp", "quality": 80},
    {"name": "nsfw", "to": {"url": "<signed PUT of nsfw>"}, "required": false, "time_limit_seconds": 120, "op": "sample_frames", "size": 224, "count": 10, "interval_seconds": 3, "append": [], "append_only_if_sampled": false, "method": "spread"}
   ]},
  {"name": "heic", "when": {"types": ["image/heic", "image/heif"], "animated": null},
   "limits": {"max_bytes": 188743680, "max_duration_ms": null, "duration_unknown": "pass", "max_pixels": 100000000, "max_animation_pixels": null, "max_short_side": null},
   "allow_edits": [],
   "outputs": [
    {"name": "original", "to": {"url": "<signed PUT of original>"}, "required": true, "time_limit_seconds": 300, "op": "image", "width": null, "master": null, "colour": "keep", "format": "jpeg", "quality": 90, "lossless": false, "alpha": "keep", "background": [255, 255, 255], "keep_icc": true, "fallback_decoder": null},
    {"name": "thumbnail", "to": {"url": "<signed PUT of thumbnail>"}, "required": true, "time_limit_seconds": 120, "op": "image", "from": "original", "width": 320, "master": {"width": 1920, "colour": "wide"}, "colour": "srgb", "format": "webp", "quality": 80, "lossless": false, "alpha": "flatten", "background": [255, 255, 255], "keep_icc": false, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}},
    {"name": "optimal", "to": {"url": "<signed PUT of optimal>"}, "required": true, "time_limit_seconds": 120, "op": "image", "from": "original", "width": 1920, "master": {"width": 1920, "colour": "wide"}, "colour": "master", "format": "webp", "quality": 80, "lossless": false, "alpha": "flatten", "background": [255, 255, 255], "keep_icc": true, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}},
    {"name": "nsfw", "to": {"url": "<signed PUT of nsfw>"}, "required": false, "time_limit_seconds": 120, "op": "sample_frames", "size": 224, "count": 10, "interval_seconds": 3, "append": [], "append_only_if_sampled": false, "from": "thumbnail", "method": "single"}
   ]},
  {"name": "jpeg", "when": {"types": ["image/jpeg"], "animated": false},
   "limits": {"max_bytes": 188743680, "max_duration_ms": null, "duration_unknown": "pass", "max_pixels": 256000000, "max_animation_pixels": null, "max_short_side": null},
   "allow_edits": [],
   "outputs": [
    {"name": "original", "to": {"url": "<signed PUT of original>"}, "required": false, "time_limit_seconds": 300, "op": "strip_metadata"},
    {"name": "thumbnail", "to": {"url": "<signed PUT of thumbnail>"}, "required": true, "time_limit_seconds": 120, "op": "image", "from": "input", "width": 320, "master": {"width": 1920, "colour": "wide"}, "colour": "srgb", "format": "webp", "quality": 80, "lossless": false, "alpha": "flatten", "background": [255, 255, 255], "keep_icc": false, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}},
    {"name": "optimal", "to": {"url": "<signed PUT of optimal>"}, "required": true, "time_limit_seconds": 120, "op": "image", "from": "input", "width": 1920, "master": {"width": 1920, "colour": "wide"}, "colour": "master", "format": "webp", "quality": 80, "lossless": false, "alpha": "flatten", "background": [255, 255, 255], "keep_icc": true, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}},
    {"name": "nsfw", "to": {"url": "<signed PUT of nsfw>"}, "required": false, "time_limit_seconds": 120, "op": "sample_frames", "size": 224, "count": 10, "interval_seconds": 3, "append": [], "append_only_if_sampled": false, "from": "thumbnail", "method": "single"}
   ]},
  {"name": "png or webp", "when": {"types": ["image/png", "image/webp"], "animated": false},
   "limits": {"max_bytes": 188743680, "max_duration_ms": null, "duration_unknown": "pass", "max_pixels": 100000000, "max_animation_pixels": null, "max_short_side": null},
   "allow_edits": [],
   "outputs": [
    {"name": "original", "to": {"url": "<signed PUT of original>"}, "required": false, "time_limit_seconds": 300, "op": "strip_metadata"},
    {"name": "thumbnail", "to": {"url": "<signed PUT of thumbnail>"}, "required": true, "time_limit_seconds": 120, "choose": [
      {"op": "image", "from": "input", "width": 320, "master": {"width": 1920, "colour": "wide"}, "colour": "srgb", "format": "webp", "quality": 80, "lossless": true, "alpha": "keep", "background": [255, 255, 255], "keep_icc": false, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}, "if": {"alpha_used": true}},
      {"op": "image", "from": "input", "width": 320, "master": {"width": 1920, "colour": "wide"}, "colour": "srgb", "format": "webp", "quality": 80, "lossless": false, "alpha": "flatten", "background": [255, 255, 255], "keep_icc": false, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}}
    ]},
    {"name": "optimal", "to": {"url": "<signed PUT of optimal>"}, "required": true, "time_limit_seconds": 120, "choose": [
      {"op": "image", "from": "input", "width": 1920, "master": {"width": 1920, "colour": "wide"}, "colour": "master", "format": "webp", "quality": 80, "lossless": true, "alpha": "keep", "background": [255, 255, 255], "keep_icc": true, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}, "if": {"alpha_used": true}},
      {"op": "image", "from": "input", "width": 1920, "master": {"width": 1920, "colour": "wide"}, "colour": "master", "format": "webp", "quality": 80, "lossless": false, "alpha": "flatten", "background": [255, 255, 255], "keep_icc": true, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}}
    ]},
    {"name": "nsfw", "to": {"url": "<signed PUT of nsfw>"}, "required": false, "time_limit_seconds": 120, "op": "sample_frames", "size": 224, "count": 10, "interval_seconds": 3, "append": [], "append_only_if_sampled": false, "from": "thumbnail", "method": "single"}
   ]},
  {"name": "gif", "when": {"types": ["image/gif"], "animated": false},
   "limits": {"max_bytes": 188743680, "max_duration_ms": null, "duration_unknown": "pass", "max_pixels": 100000000, "max_animation_pixels": null, "max_short_side": null},
   "allow_edits": [],
   "outputs": [
    {"name": "original", "to": {"url": "<signed PUT of original>"}, "required": false, "time_limit_seconds": 300, "op": "strip_metadata"},
    {"name": "thumbnail", "to": {"url": "<signed PUT of thumbnail>"}, "required": true, "time_limit_seconds": 120, "op": "image", "from": "input", "width": 320, "master": {"width": 1920, "colour": "wide"}, "colour": "srgb", "format": "webp", "quality": 80, "lossless": false, "alpha": "flatten", "background": [255, 255, 255], "keep_icc": false, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}},
    {"name": "optimal", "to": {"url": "<signed PUT of optimal>"}, "required": true, "time_limit_seconds": 120, "op": "image", "from": "input", "width": 1920, "master": {"width": 1920, "colour": "wide"}, "colour": "master", "format": "webp", "quality": 80, "lossless": false, "alpha": "flatten", "background": [255, 255, 255], "keep_icc": true, "fallback_decoder": {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024, "max_output_side": 3840}}},
    {"name": "nsfw", "to": {"url": "<signed PUT of nsfw>"}, "required": false, "time_limit_seconds": 120, "op": "sample_frames", "size": 224, "count": 10, "interval_seconds": 3, "append": [], "append_only_if_sampled": false, "from": "thumbnail", "method": "single"}
   ]}
 ]
}
```

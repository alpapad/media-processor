# Spike result: ez-ffmpeg in one static executable

Date: 2026-12-07. Branch `spike/ez-ffmpeg`.

## Build
- Alpine 3.24 (musl). C stack built once into `/opt/static`: x264 (stable), zimg 3.0.6,
  dav1d 1.5.3, FFmpeg n8.1.4 (`--disable-autodetect --disable-network`, GPL, libx264,
  libwebp, libzimg, libdav1d). libwebp and zlib from Alpine `-static` packages.
- Rust: Alpine `rust`/`cargo` 1.96 (host tools dynamic, so bindgen loads libclang),
  `RUSTFLAGS=-C target-feature=+crt-static`, `--target x86_64-alpine-linux-musl`.
- ffmpeg-sys-next finds FFmpeg with pkg-config (`PKG_CONFIG_PATH=/opt/static/lib/pkgconfig`,
  `PKG_CONFIG_ALL_STATIC=1`). Do NOT set `FFMPEG_DIR`: that path does not add x264/zimg/dav1d.
- Result: `static-pie linked`, 38 MB stripped; `FROM scratch` image 41 MB, runs as uid 10001.
- 515 decoders, 359 demuxers (all FFmpeg native ones + libdav1d).

## Ops (all pass)
| Op | Result |
|---|---|
| probe of core's bad1.mp4 (aac decode_pce errors) | 640x360, 4.0 s; the 8 warnings are in `log`, not in the result |
| transcode, rotated phone video, `colorspace=all=bt709:iall=bt709` | 720x1280, rotation 0 (autorotate works), bt709 tags |
| transcode, HLG 10-bit, core's zscale+tonemap chain | 1280x720 yuv420p bt709 |
| transcode, wmv2/wmav2 | h264/aac |
| remux, video copy + `0:a:1` re-encoded to aac | OK (mixed copy and encode in one output works) |
| story, filter_complex with PNG overlay, crop, canvas | 720x1280, overlay visible |
| thumbnail, seek 1.5 s, `scale=320:-1`, 1 frame | 320x180 PNG |
| animated GIF to animated WebP | OK |
| decodes (`-f null`) | OK; like the CLI, decode errors do not fail it, but they are in `log` |
| faststart | `ftyp moov free mdat` on every MP4 |

## The 4 open items
1. Mixed copy and encode in one output: works (`add_stream_map_with_copy` + `add_stream_map(StreamMap::new("0:a:1").codec("aac"))`).
2. `0:a:N` mapping: works.
3. Colour tags: work as codec options (`set_video_codec_opt("color_primaries", "bt709")` etc.).
4. `filter_threads`: NOT available; ez-ffmpeg sets the graph to `nb_threads = 0` (auto).
   Workaround: `av_cpu_force_count(n)` in the job process. 1080p transcode: 40 -> 14 threads,
   peak RSS 381 -> 297 MB, same speed.

## Parity with the ffmpeg CLI
Same args on the same input: same size, frame count, profile and level; file size -3 %,
PSNR 42.9 dB between the two outputs (visually the same, not byte-identical).

## Gaps found
- ez-ffmpeg `StreamInfo` has no profile, level, pix_fmt name, colour tag names or channels.
  Core's remux policy needs them. Filled with ~30 lines of `ffmpeg-sys-next` FFI (same binary).
- Rotation is reported clockwise 0..360 (a 90 deg counter-clockwise tag gives 270). Must match
  core's `readRotation` convention.
- Test media with HLG tags must carry them in the H.264 VUI (`h264_metadata` bsf); x264's
  `-color_trc` output option did not write them for 10-bit here.

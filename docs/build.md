# Build

## Quick build

```shell
docker build -t media-processor .               # the image (FROM scratch, one file: /mmp)
docker build --target cstack -t mmp-cstack .            # the C libraries + ffmpeg/ffprobe CLI, for the tests
docker build --target build -t mmp-build .              # the Rust build environment (cargo, the static libs)
```

To get the executable out of the image:

```shell
id=$(docker create media-processor) && docker cp "$id":/mmp ./mmp && docker rm "$id"
```

The `build` stage runs `cargo test --release` before `cargo build --release`. A failed unit test stops the build.

## Dockerfile stages

| Stage | Base | Content |
|---|---|---|
| `cstack` | `alpine:3.24` | Builds every C library ONE time into `/opt/static`. FFmpeg, libvips and ImageMagick share one copy of each library (no duplicate symbols, no two versions). Alpine `-static` packages for the rest. |
| `rustenv` | `cstack` | Alpine's `rust`, `cargo`, `clang22-dev` (for bindgen). |
| `build` | `rustenv` | `cargo test` and `cargo build` for `x86_64-alpine-linux-musl`, then `strip`. |
| (final) | `scratch` | `/mmp`, an empty `/tmp` owned by 10001, `USER 10001:10001`, port 8086, `ENTRYPOINT ["/mmp"]`, `CMD ["serve"]`. |

## Libraries

Built from source in `cstack` (pinned by git tag):

| Library | Version | Licence | Use | Notes |
|---|---|---|---|---|
| FFmpeg | n8.1.4 | LGPL 2.1+, GPL with `--enable-gpl` | all video ops, probe | `--disable-autodetect`, no network, no programs other than `ffmpeg`/`ffprobe` (only for the tests) |
| x264 | branch `stable` | GPL 2 or later | H.264 encoder | **Not pinned to a commit**: the branch moves. |
| zimg | release-3.0.6 | WTFPL | `zscale` (HDR tonemap) | |
| dav1d | 1.5.3 | BSD 2-clause | AV1 decoder (FFmpeg and libheif) | |
| libffi | v3.8.2 | MIT | glib's gobject | Alpine has no static package |
| libexif | v0.6.26 | LGPL 2.1 | libvips EXIF | |
| libheif | v1.23.7 | LGPL 3 | HEIC (libde265), AVIF (dav1d) | Decoders only, no plugin loading |
| libvips | v8.18.2 | LGPL 2.1+ | image header, thumbnail | `-Dmodules=disabled`: heif and the others are linked, not loaded |
| ImageMagick | 7.1.2-36 | ImageMagick licence (Apache 2.0 style) | `magick_normalize` | Q16 HDRI, `--without-modules`, `--enable-zero-configuration`, no OpenMP, no delegates |

From Alpine 3.24 `-static` packages (**not pinned**: the version is what Alpine 3.24 has at build time). Versions
and licences (from `apk info --license`) at the last build:

| Package | Version | Licence |
|---|---|---|
| libde265 | 1.1.3 | LGPL 3 or later |
| glib | 2.88.4 | LGPL 2.1 or later |
| gettext (libintl) | 1.0 | LGPL 2.1 or later (the library) |
| util-linux (libmount, libblkid) | 2.42.3 | LGPL 2.1 or later (the libraries) |
| libeconf | 0.8.3 | MIT |
| zlib | 1.4 | Zlib |
| libwebp | 1.6.0 | BSD 3-clause |
| libpng | 1.6.59 | Libpng |
| libjpeg-turbo | 3.1.3 | BSD 3-clause, IJG, Zlib |
| lcms2 | 2.19 | MIT |
| pcre2 | 10.49 | BSD 3-clause |
| expat | 2.11.0 | MIT |

Plus musl (MIT) and libstdc++ (GPL 3 with the runtime exception) of the toolchain.

Rust crates (`Cargo.toml`, `Cargo.lock`):

| Crate | Version | Use |
|---|---|---|
| ez-ffmpeg | =0.20.0 (pinned: 0.x with breaking minor releases) | FFmpeg pipeline. Only `src/ff.rs` and `src/dovi.rs` use it. |
| ffmpeg-sys-next | ~9.1.1 | FFmpeg C bindings (probe, frame data) |
| ffmpeg-next | ~9.1.0 | Only the `Frame` type of ez-ffmpeg's frame filters |
| axum 0.8, tokio 1 | | HTTP server, processes |
| serde, serde_json, log, libc | | |
| pkg-config, cc (build) | | static link flags, the C shim |

## Static linking: notes

These were needed to get one static executable. Keep them when you change the Dockerfile.

- `PKG_CONFIG="pkg-config --static"` in `cstack` and `PKG_CONFIG_ALL_STATIC=1` in `rustenv`: every library adds its
  private dependencies.
- `RUSTFLAGS="-C target-feature=+crt-static"`: the linker runs with `-static`, so each `-l` resolves to a `.a` file.
- Do **not** set `FFMPEG_DIR`. `ffmpeg-sys-next` then uses pkg-config, which gives the full static link line.
- Alpine's `mount.pc` does not list libeconf, which the static libmount needs (glib's gio uses libmount). The
  Dockerfile adds `-leconf` to `Libs.private`.
- `build.rs` adds `-lstdc++` (libheif, zimg and ImageMagick have C++ parts). FFmpeg gets `--extra-libs='-lstdc++'`.
- `build.rs` compiles a small C program against the MagickWand headers to read the enum values that
  `src/magick.rs` needs. They are never the values of another ImageMagick version.
- `build.rs` compiles `src/dovi_shim.c` with the include path of libavutil (pkg-config with `cargo_metadata(false)`:
  ffmpeg-sys-next already links libavutil).
- libvips must be built with `-Dmodules=disabled`. Else libheif and other loaders are `.so` modules, which a static
  executable cannot load.

## Licence

x264 is GPL 2 or later, and FFmpeg is built with `--enable-gpl`. libheif and libde265 are LGPL 3. All are linked
statically, so the executable as a whole is under **GPL 3 or later** when it is given to other parties (GPL 2 or
later code combined with LGPL 3 code). An internal service is not distribution. This is a reading of the licence
texts, not legal advice.

`src/dovi.rs` is a port of libplacebo code (LGPL 2.1 or later), which can be part of a GPL program.

The sample files of the tests are not in the repo. `tests/samples/urls.json` has only their URLs; each file has the
licence of its source.

## Update a library

1. Change the tag in the Dockerfile.
2. For FFmpeg: check that `ffmpeg-sys-next` and `ez-ffmpeg` support the new major version, and update `Cargo.toml`.
3. Build `cstack`, then the image. The `build` stage runs the unit tests.
4. Run the e2e test and `tests/verify.py` (see [testing.md](testing.md)).
5. Update the version in this file and in the README.

## Platform

x86_64 only. aarch64 is not tested (the Dockerfile uses `x86_64-alpine-linux-musl`).

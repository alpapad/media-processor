# Test media

The service was tested with real-world sample files from public test collections, and with random files that
the tests make. This page lists the sources, how to get the files, and what is in them. The files are not in the
repository: each file has the licence of its source. Do not copy them into the repository.

## Summary

| Set | Files | Size | Used by |
|---|---|---|---|
| Real-world samples (5 sources, below) | 565: 409 videos, 149 images, 7 audio | 4.4 GB | soak test (2,000 requests), memory test (3,802 ops), throughput test (40 videos), output check (30 + 5 videos) |
| Random media (`tests/random-media.sh`) | 164: 70 videos, 80 images, 24 damaged copies | small | soak test (7,500 requests) |
| End-to-end media (`tests/make-media.sh`) | about 20 small files with known traits | small | `tests/e2e.sh` |

## Sources of the real-world samples

| Source | Files | Size | What it adds |
|---|---|---|---|
| [PhotoPrism sample files](https://dl.photoprism.app/samples/Formats/) | 375 videos, 144 images | 1.6 GB | The widest range: many containers and codecs (VVC, AVS2, MagicYUV, Theora, SVQ1, H.261, H.263, DV), raw streams, odd sizes, 4:2:2 and 4:4:4, 10 and 12 bit, rotation, non-square pixels, very short and broken files; images in about 25 formats |
| [Jellyfin test videos](https://repo.jellyfin.org/test-videos/) | 19 videos | 2.2 GB | 30 s clips at 1080p, 4K and 8K: H.264, HEVC 8 and 10 bit, AV1, HDR10, Dolby Vision profiles 5, 8.1 and 8.4 |
| Direct links of the [Kodi samples page](https://kodi.wiki/view/Samples) | 4 videos, 2 images | 0.3 GB | HDR10+ VP9 (WebM project), a 3D side-by-side MKV, 4K 60 fps HEVC from an iPhone 13 Pro review, a 24p MP4, a 4:4:4 chroma test PNG, a JPEG |
| Android media samples (`storage.googleapis.com/androiddevelopers/samples_assets`, `developer.android.com`) | 2 videos, 1 image, 1 audio | 10 MB | A screen recording and a 1080p HEVC clip from Android documentation |
| [BBC exoplayer-testing-samples](https://github.com/bbc/exoplayer-testing-samples) (MIT) | 9 videos, 6 audio | 0.4 GB | DASH streams joined to MP4: Big Buck Bunny at 7 bit rates, a red/green colour test, audio at several rates |

Plus 2 PNG overlays with alpha (from the random media) for the story op.

The selection started from the Kodi samples page, which lists sample collections and single files. The Android and
BBC samples were added later. `tests/samples/urls.json` is the list of all downloaded files (548 URLs, 4.06 GB): only
direct file downloads, each at most 300 MB (the largest is 290 MB). The BBC files come from a git clone, not from
`urls.json`.

## What is in the samples

Numbers from the probe of each file (the BBC files are not in the video and size counts).

**Videos (409)**

| Video codec | Files |
|---|---|
| H.264 | 108 |
| HEVC (H.265) | 63 |
| VP9 | 43 |
| VP8 | 36 |
| AV1 | 32 |
| VVC (H.266) | 20 |
| Theora | 10 |
| MPEG-4 Part 2, MPEG-2, MPEG-1, MS-MPEG-4 | 17 |
| AVS2, MagicYUV, MJPEG, FLV1, SVQ1, DV, H.261, H.263 | 17 |
| No readable video stream (audio only, init segments, damaged or raw streams that FFmpeg cannot read) | 54 |

| Short side | Files |
|---|---|
| up to 480 | 187 |
| 481 to 720 | 74 |
| 1080 | 45 |
| 4K (2160) | 19 |
| 8K (4320) | 3 |
| unknown (no readable video) | 72 |

- Pixel formats: 4:2:0 8 bit (235), 4:2:0 10 bit (49), 4:2:0 12 bit (2), 4:2:2 (7), 4:4:4 (12), 4:1:0 / 4:1:1 / RGB
  (3).
- HDR (by file name): Dolby Vision (11: profiles 5, 8.1 and 8.4), HDR10 (5), HDR10+ (1). No sample has HLG in its
  name; HLG is tested with a generated file in the end-to-end test.
- Containers (by file extension): MP4 (170), WebM (95), raw streams of H.264, HEVC, VVC, AV1 (IVF), VP8, VP9, H.261
  and H.263 (about 65), MPEG-TS (16), OGG (13), MKV (10), MOV (10), AVI (8), M4V (7), and 3GP, MPEG-PS, FLV, SWF, DV,
  MJPEG.
- Duration: median 2.7 s, mean 17 s, longest 15 min. Most files are short test clips; the Jellyfin clips are 30 s.
- Video file size: median 0.2 MB, mean 11 MB, largest 290 MB (8K Dolby Vision).

**Images (149)**: JPEG (34, plus MPO and JPS stereo), WebP (21), PNG (19, plus 2 APNG), JPEG XL (15), HEIC / HEIF (14),
TIFF (6), AVIF (5) and AVIF sequences (4), BMP (5), JPEG 2000 (5), GIF (4), TGA (3), PSD / PSB (3), EXR (2), and PBM,
PCX, PFM, PXR, SCT. Sizes from 40 × 23 to 12,000 × 6,000. Several formats are not in this build on purpose (see
[the README](../README.md#supported-formats)); the tests show that they fail with a clean error.

**Audio (7)**: AAC in M4A (6, from the BBC streams) and MP3 (1).

## Random media

`tests/random-media.sh <folder> [videos] [images] [seed]` makes files with Alpine's full FFmpeg and ImageMagick
(`tests/random_media.py`). Each file is random in container (8), video codec (about 15, among them H.264, HEVC
8/10 bit, AV1, VP8, VP9, MPEG-4, ProRes, MJPEG, FFV1, FLV, WMV), size, frame rate, duration, rotation, colour tags
and audio layout; images in about 15 formats with random depth, alpha, EXIF orientation and size. About 20 % get a
damaged copy (bytes flipped, or the file cut short). The seed makes the set repeatable. `manifest.json` lists what
was made.

## Get the samples

The files are downloaded data from the internet. Keep them outside the repository, and run the Python tools with
`python3 -I`.

```shell
MEDIA=/path/to/samples/media                      # outside the repository; about 5 GB free disk needed

python3 -I tests/samples/fetch.py tests/samples/urls.json "$MEDIA"     # PhotoPrism, Jellyfin, Kodi links, Android

git clone --depth 1 https://github.com/bbc/exoplayer-testing-samples "$MEDIA/../src/bbc"
docker build --target cstack -t mmp-cstack .
tests/samples/fetch-bbc.sh "$MEDIA"                                    # BBC: DASH joined to MP4

mkdir -p "$MEDIA/overlay" && cp <a PNG with alpha> "$MEDIA/overlay/"   # for the story op
python3 -I tests/samples/manifest.py "$MEDIA"                          # writes manifest.json for the tests
```

`fetch.py` downloads the smallest files first. It stops at 6 GB, or when the disk has less than 50 GB free, and it
refuses files above 300 MB. It never opens or runs the files. The last full download (2026-12-07) got 544 files
with no failure.

The tests that use the samples: [testing.md](testing.md). Their results: [results.md](results.md).

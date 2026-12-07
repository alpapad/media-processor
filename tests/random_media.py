#!/usr/bin/env python3
"""Random test media for the soak test (tests/soak.py). Runs inside an Alpine container with the full Alpine FFmpeg,
ImageMagick and exiftool (see tests/random-media.sh). Every file is random in container, codecs, size, frame rate,
duration, rotation, colour tags, audio layout; images in format, depth, alpha, EXIF orientation, size. About 20 %
get a damaged copy (bytes flipped or cut short). manifest.json lists what was made."""

import json
import os
import random
import subprocess
import sys

OUT, VIDEOS, IMAGES, SEED = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
rnd = random.Random(SEED)
os.makedirs(OUT, exist_ok=True)
FF = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y"]

# container -> (video codec choices, audio codec choices)
VIDEO = {
    "mp4": (["libx264", "libx264-10", "libx265", "libx265-10", "libsvtav1", "mpeg4"], ["aac", "mp3", "ac3", "opus", None]),
    "mov": (["libx264", "libx265", "prores_ks", "mjpeg"], ["aac", "pcm_s16le", "alac", None]),
    "mkv": (["libx264", "libx265-10", "libvpx-vp9", "ffv1", "libsvtav1"], ["opus", "vorbis", "flac", "ac3", None]),
    "webm": (["libvpx", "libvpx-vp9", "libsvtav1"], ["opus", "vorbis", None]),
    "avi": (["mpeg4", "mjpeg", "msmpeg4v2", "libx264"], ["mp3", "pcm_s16le", "ac3", None]),
    "flv": (["flv", "libx264"], ["mp3", "aac", None]),
    "wmv": (["wmv2", "msmpeg4"], ["wmav2", None]),
    "3gp": (["mpeg4", "libx264", "h263"], ["aac", None]),
}
SOURCES = ["testsrc2", "mandelbrot", "rgbtestsrc", "smptehdbars", "cellauto", "life"]


def even(v):
    return max(2, v - v % 2)


def video(i):
    ext = rnd.choice(list(VIDEO))
    vcodecs, acodecs = VIDEO[ext]
    vc = rnd.choice(vcodecs)
    w, h = even(rnd.randint(64, 1920)), even(rnd.randint(64, 1920))
    if vc == "h263":
        w, h = rnd.choice([(176, 144), (352, 288)])
    if vc in ("flv", "wmv2", "msmpeg4", "msmpeg4v2", "mpeg4") and rnd.random() < 0.5:
        w, h = even(rnd.randint(64, 800)), even(rnd.randint(64, 600))
    fps = rnd.choice([10, 15, 24, 25, 30, 50, 60])
    dur = round(rnd.uniform(0.5, 4.0), 2)
    src = rnd.choice(SOURCES)
    size = f"{w}x{h}"
    vin = f"{src}=size={size}:rate={fps}" if src not in ("cellauto", "life") else f"{src}=size={size}:rate={fps}"
    args = FF + ["-f", "lavfi", "-t", str(dur), "-i", vin]
    n_audio = 0 if ext in ("flv", "3gp", "avi", "wmv") and rnd.random() < 0.3 else rnd.choice([0, 1, 1, 1, 2])
    ac = rnd.choice(acodecs)
    if ac is None:
        n_audio = 0
    for _ in range(n_audio):
        rate = rnd.choice([8000, 22050, 44100, 48000])
        if ac in ("opus",):
            rate = 48000
        if ac in ("ac3", "mp3", "aac", "wmav2", "vorbis", "alac", "flac") and rate == 8000:
            rate = 22050
        src_a = rnd.choice(["sine=frequency=%d" % rnd.randint(100, 4000), "anoisesrc=color=pink"])
        args += ["-f", "lavfi", "-t", str(dur), "-i", f"{src_a}:sample_rate={rate}"]
    args += ["-map", "0:v"]
    for k in range(n_audio):
        args += ["-map", f"{k + 1}:a"]
    meta = {"container": ext, "vcodec": vc, "size": size, "fps": fps, "duration": dur, "audio": [ac] * n_audio}

    pix, tags = "yuv420p", []
    if vc.endswith("-10"):
        pix = "yuv420p10le"
        hdr = rnd.choice(["hlg", "pq", "sdr2020", "none"])
        meta["hdr"] = hdr
        if hdr == "hlg":
            tags = ["-color_primaries", "bt2020", "-color_trc", "arib-std-b67", "-colorspace", "bt2020nc"]
        elif hdr == "pq":
            tags = ["-color_primaries", "bt2020", "-color_trc", "smpte2084", "-colorspace", "bt2020nc"]
        elif hdr == "sdr2020":
            tags = ["-color_primaries", "bt2020", "-color_trc", "bt709", "-colorspace", "bt2020nc"]
    elif rnd.random() < 0.3:
        tags = ["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709"]
    codec = vc.replace("-10", "")
    v = ["-c:v", codec]
    if codec == "libx264":
        v += ["-preset", "ultrafast"]
        if pix == "yuv420p" and rnd.random() < 0.25:
            pix = rnd.choice(["yuv422p", "yuv444p"])
    elif codec == "libx265":
        v += ["-preset", "ultrafast", "-x265-params", "log-level=error"]
        if ext in ("mp4", "mov"):
            v += ["-tag:v", "hvc1"]
        if "hdr" in meta and meta["hdr"] in ("hlg", "pq", "sdr2020"):
            trc = {"hlg": "arib-std-b67", "pq": "smpte2084", "sdr2020": "bt709"}[meta["hdr"]]
            v += ["-x265-params", f"log-level=error:colorprim=bt2020:transfer={trc}:colormatrix=bt2020nc"]
    elif codec == "libsvtav1":
        v += ["-preset", "12"]
    elif codec in ("libvpx", "libvpx-vp9"):
        v += ["-deadline", "realtime", "-cpu-used", "8", "-b:v", "500k"]
    elif codec == "prores_ks":
        pix = "yuv422p10le"
    elif codec == "mjpeg":
        pix = "yuvj420p"
    elif codec == "ffv1":
        pix = rnd.choice(["yuv420p", "yuv444p", "bgr0"])
    args += v + ["-pix_fmt", pix] + tags
    if n_audio:
        args += ["-c:a", ac]
        if ac == "ac3" and rnd.random() < 0.4:
            args += ["-ac", "6"]
            meta["channels"] = 6
        elif rnd.random() < 0.5:
            args += ["-ac", "1"]
            meta["channels"] = 1
        if ac in ("opus", "vorbis"):
            args += ["-strict", "-2"]
    rot = 0
    if ext in ("mp4", "mov") and rnd.random() < 0.4:
        rot = rnd.choice([90, 180, 270])
    name = f"v{i:03d}.{ext}"
    path = os.path.join(OUT, name)
    tmp = path + ".tmp." + ext
    subprocess.run(args + [tmp if rot else path], check=True)
    if rot:
        subprocess.run(FF + ["-display_rotation:v:0", str(rot), "-i", tmp, "-map", "0", "-c", "copy", path], check=True)
        os.remove(tmp)
    meta["rotation"] = rot
    return name, meta


def image(i):
    kind = rnd.choice(["jpeg", "jpeg", "jpeg-cmyk", "jpeg-gray", "png", "png16", "png-alpha", "png-palette",
                       "webp", "webp-alpha", "webp-anim", "gif", "gif-anim", "heic", "heic"])
    big = rnd.random() < 0.08
    w = rnd.randint(1, 6000 if big else 2500)
    h = rnd.randint(1, 4500 if big else 2500)
    if rnd.random() < 0.05:
        w, h = 1, 1
    src = rnd.choice(["plasma:", "gradient:red-blue", "xc:white", "pattern:checkerboard", "plasma:fractal"])
    base = ["magick", "-size", f"{w}x{h}", src]
    ext = {"jpeg": "jpg", "jpeg-cmyk": "jpg", "jpeg-gray": "jpg", "png": "png", "png16": "png", "png-alpha": "png",
           "png-palette": "png", "webp": "webp", "webp-alpha": "webp", "webp-anim": "webp", "gif": "gif",
           "gif-anim": "gif", "heic": "heic"}[kind]
    name = f"i{i:03d}.{ext}"
    path = os.path.join(OUT, name)
    extra = []
    if kind == "jpeg":
        extra = ["-quality", str(rnd.randint(30, 98))] + (["-interlace", "Plane"] if rnd.random() < 0.3 else [])
    elif kind == "jpeg-cmyk":
        extra = ["-colorspace", "CMYK"]
    elif kind == "jpeg-gray":
        extra = ["-colorspace", "Gray"]
    elif kind == "png16":
        extra = ["-depth", "16"]
    elif kind in ("png-alpha", "webp-alpha"):
        extra = ["-alpha", "set", "-channel", "A", "-evaluate", "set", "%d%%" % rnd.randint(10, 90), "+channel"]
    elif kind == "png-palette":
        extra = ["-colors", "64", "PNG8:" + path]
        path = None
    elif kind == "webp":
        extra = ["-quality", str(rnd.randint(30, 95))] + (["-define", "webp:lossless=true"] if rnd.random() < 0.3 else [])
    if kind in ("webp-anim", "gif-anim"):
        frames = rnd.randint(2, 12)
        w, h = min(w, 800), min(h, 800)
        cmd = ["magick", "-delay", str(rnd.randint(5, 50))]
        for f in range(frames):
            cmd += ["-size", f"{w}x{h}", f"plasma:fractal"]
        cmd += ["-loop", "0", path]
        subprocess.run(cmd, check=True, env={**os.environ, "MAGICK_SEED": str(SEED + i)})
        return name, {"kind": kind, "size": f"{w}x{h}", "frames": frames}
    cmd = base + extra + ([path] if path else [])
    subprocess.run(cmd, check=True)
    meta = {"kind": kind, "size": f"{w}x{h}"}
    if ext == "jpg" and rnd.random() < 0.5:
        o = rnd.randint(1, 8)
        subprocess.run(["exiftool", "-q", "-overwrite_original", f"-Orientation={o}", "-n", os.path.join(OUT, name)],
                       check=True)
        meta["orientation"] = o
    return name, meta


def damage(name):
    data = bytearray(open(os.path.join(OUT, name), "rb").read())
    root, ext = os.path.splitext(name)
    if rnd.random() < 0.5 and len(data) > 64:
        cut = rnd.randint(16, len(data) - 1)
        data = data[:cut]
        how = f"cut at {cut}"
    else:
        n = rnd.randint(1, 50)
        for _ in range(n):
            p = rnd.randint(min(len(data) - 1, 32), len(data) - 1)
            data[p] = rnd.randint(0, 255)
        how = f"{n} bytes flipped"
    bad = f"{root}-bad{ext}"
    open(os.path.join(OUT, bad), "wb").write(data)
    return bad, how


manifest = {}
for i in range(VIDEOS):
    for attempt in range(3):
        try:
            name, meta = video(i)
            manifest[name] = {"type": "video", **meta}
            break
        except subprocess.CalledProcessError as e:
            print("video", i, "attempt", attempt, "failed:", e.cmd[-1], file=sys.stderr)
for i in range(IMAGES):
    try:
        name, meta = image(i)
        manifest[name] = {"type": "image", **meta}
    except subprocess.CalledProcessError as e:
        print("image", i, "failed:", e.cmd, file=sys.stderr)
for name in list(manifest):
    if rnd.random() < 0.2:
        bad, how = damage(name)
        manifest[bad] = {**manifest[name], "damaged": how}
json.dump(manifest, open(os.path.join(OUT, "manifest.json"), "w"), indent=1)
print(f"{len(manifest)} files in {OUT}")

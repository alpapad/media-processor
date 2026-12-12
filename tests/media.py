#!/usr/bin/env python3
"""End-to-end test of the media calls (/v1/media/check and /v1/media/process) on the image.

    python3 tests/media.py <image> <folder with the test media>

Make the test media with tests/make-media.sh. The test uses the mmp-cstack image for ffprobe (see tests/e2e.sh).
"""
import copy, json, os, shutil, struct, subprocess, sys, tempfile, threading, time, urllib.error, urllib.request, zlib

IMAGE, MEDIA = sys.argv[1], os.path.realpath(sys.argv[2])
PORT = int(os.environ.get("PORT", "18087"))
URL = f"http://127.0.0.1:{PORT}"
NAME = f"mmp-media-{os.getpid()}"
OUT = tempfile.mkdtemp()
os.chmod(OUT, 0o777)
PASS, FAIL = [], []

# The caller's settings and limits (the values of the caller's configuration in the tests).
LIMITS = {
    "image_types": ["image/png", "image/jpeg", "image/webp", "image/gif", "image/heic", "image/heif"],
    "video_types": ["video/mp4", "video/quicktime", "video/x-msvideo", "video/x-ms-wmv"],
    "max_file_bytes": 100 << 20, "max_video_seconds": 600, "max_overlay_bytes": 1 << 20,
    "max_megapixels": 100, "max_megapixels_jpeg": 256,
}
CLEAN = {"heic_to": "image/jpeg", "quality": 90}
PROCESS = {
    "time_limit_seconds": 120,
    "time_limits": {"remux": 60, "transcode": 100, "thumbnail": 30, "nsfw": 30},
    "thumbnail_width": 320, "webp_quality": 80,
    "video": {"crf": 28, "preset": "veryfast", "max_short_side": 1080, "remux_max_bitrate": 8000000},
    "image": {"optimal_width": 1920, "max_megapixels": 100, "max_megapixels_jpeg": 256, "magick_max_side": 3840},
    "magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024},
    "nsfw": {"frames": 10, "interval_seconds": 3, "size": 224},
}


def png(path, w, h):
    """A plain RGBA PNG, half transparent."""
    raw = b"".join(b"\0" + bytes((200, 50, 50, 128)) * w for _ in range(h))
    chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
    open(path, "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0))
                           + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))


def wav(path, seconds):
    n = 8000 * seconds
    open(path, "wb").write(b"RIFF" + struct.pack("<I", 36 + n) + b"WAVEfmt " + struct.pack("<IHHIIHH", 16, 1, 1, 8000, 8000, 1, 8)
                           + b"data" + struct.pack("<I", n) + bytes((128 + (i % 16) * 4) & 0xFF for i in range(n)))


def bmp(path, w, h):
    row = b"".join(bytes(((x * 255) // w, 80, 200)) for x in range(w))
    row += b"\0" * ((4 - len(row) % 4) % 4)
    data = row * h
    open(path, "wb").write(b"BM" + struct.pack("<IHHI", 54 + len(data), 0, 0, 54)
                           + struct.pack("<IiiHHIIiiII", 40, w, h, 1, 24, 0, len(data), 2835, 2835, 0, 0) + data)


def post(path, body, timeout=300):
    req = urllib.request.Request(URL + path, json.dumps(body).encode(), {"content-type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"{}")


def out(name):
    d = os.path.join(OUT, name)
    os.makedirs(d, exist_ok=True)
    os.chmod(d, 0o777)
    return d


def host(path):
    """The host path of a /data path."""
    return path.replace("/data/out", OUT, 1).replace("/data/in", MEDIA, 1)


def check_call(name, src, **kw):
    body = {"input": f"/data/in/{src}", "output_dir": f"/data/out/{name}", "time_limit_seconds": 60,
            "limits": LIMITS, "clean": CLEAN}
    out(name)
    body.update(kw)
    return post("/v1/media/check", body)


def process_call(name, src, typ, **kw):
    body = dict(copy.deepcopy(PROCESS), input=src if src.startswith("/") else f"/data/in/{src}", type=typ,
                output_dir=f"/data/out/{name}")
    out(name)
    body.update(kw)
    return post("/v1/media/process", body)


def ffprobe(path):
    r = subprocess.run(["docker", "run", "--rm", "-v", f"{OUT}:/o:ro", "mmp-cstack", "/opt/static/bin/ffprobe", "-v",
                        "error", "-show_format", "-show_streams", "-of", "json", path.replace(OUT, "/o", 1)],
                       capture_output=True, text=True)
    return json.loads(r.stdout or "{}")


def jpeg_segments(path):
    """The APPn and COM markers of a JPEG, before the image data."""
    d, i, found = open(path, "rb").read(), 2, []
    while i + 4 <= len(d) and d[i] == 0xFF:
        m, n = d[i + 1], struct.unpack(">H", d[i + 2:i + 4])[0]
        if m == 0xDA:
            break
        if 0xE0 <= m <= 0xEF or m == 0xFE:
            found.append((f"APP{m - 0xE0}" if m != 0xFE else "COM", n, d[i + 4:i + 10]))
        i += 2 + n
    return found


def riff_chunks(path):
    d, i, found = open(path, "rb").read(), 12, []
    while i + 8 <= len(d):
        n = struct.unpack("<I", d[i + 4:i + 8])[0]
        found.append(d[i:i + 4].decode("latin1"))
        i += 8 + n + (n & 1)
    return found


def webp_timing(path):
    """The loop count (ANIM) and the duration of each frame (ANMF) of an animated WebP."""
    d, i, loop, durations = open(path, "rb").read(), 12, None, []
    while i + 8 <= len(d):
        n = struct.unpack("<I", d[i + 4:i + 8])[0]
        if d[i:i + 4] == b"ANIM":
            loop = struct.unpack("<H", d[i + 12:i + 14])[0]
        elif d[i:i + 4] == b"ANMF":
            durations.append(int.from_bytes(d[i + 20:i + 23], "little"))
        i += 8 + n + (n & 1)
    return loop, durations


def test(name, fn):
    t = time.time()
    try:
        ok, detail = fn()
    except Exception as e:  # a test error is a failure, with its text
        ok, detail = False, f"{type(e).__name__}: {e}"
    (PASS if ok else FAIL).append(name)
    print(f"{'PASS' if ok else 'FAIL'}  {name:<44} {int((time.time() - t) * 1000)} ms" + ("" if ok else f"\n      {detail}"))


# ---------------------------------------------------------------------------------------------------------------- check

def refused(code, **kw):
    def run():
        s, d = check_call(f"refuse-{code.lower()}-{len(kw)}", **kw)
        return s == 200 and d.get("status") == "rejected" and d.get("code") == code, (s, d.get("code"), d.get("message"))
    return run


def t_check_video():
    s, d = check_call("check-video", "meta.mov")
    co = d.get("clean_original") or {}
    if not (s == 200 and d["status"] == "ok" and d["code"] == "OK" and co.get("path")):
        return False, d
    p = ffprobe(host(co["path"]))
    tags = json.dumps(p.get("format", {}).get("tags", {})) + json.dumps([x.get("tags", {}) for x in p["streams"]])
    left = [k for k in ("secret", "location", "+52.37") if k in tags]
    return d["type"] == "video/quicktime" and (d["width"], d["height"]) == (720, 1280) and not left, (d["type"], left)


def t_check_jpeg():
    s, d = check_call("check-jpeg", "orient6.jpg")
    co = d.get("clean_original") or {}
    if not (s == 200 and d["status"] == "ok" and co.get("path")):
        return False, d
    segs = jpeg_segments(host(co["path"]))
    exif = [n for m, n, head in segs if m == "APP1"]
    others = [m for m, n, head in segs if m not in ("APP0", "APP1", "APP2")]
    # The upright size, and only the orientation left of the EXIF (one tag: under 64 bytes).
    return (d["width"], d["height"]) == (1200, 1600) and all(n < 64 for n in exif) and not others, (d["width"], d["height"], segs)


def t_check_heic():
    s, d = check_call("check-heic", "photo.heic")
    co = d.get("clean_original") or {}
    return s == 200 and d["status"] == "ok" and co.get("type") == "image/jpeg" and open(host(co["path"]), "rb").read(2) == b"\xff\xd8", d


def t_check_trim_cover():
    s, d = check_call("check-trim", "base.mp4", trim={"start_ms": 500, "end_ms": None}, cover_time_ms=99000)
    return s == 200 and d["status"] == "ok" and d["cover_time_ms"] <= 3000 and d["trim"]["start_ms"] == 500, d


def t_check_400():
    s, d = post("/v1/media/check", {"input": "/data/in/base.mp4", "output_dir": "/data/out", "time_limit_seconds": 60,
                                    "limits": LIMITS})
    s2, d2 = check_call("outside", "base.mp4", input="/etc/passwd")
    return (s, d.get("status"), s2) == (400, "bad_request", 400) and "clean" in d["error"], (s, d, s2, d2)


# -------------------------------------------------------------------------------------------------------------- process

def t_video():
    s, d = process_call("video", "base.mp4", "video/mp4")
    if not (s == 200 and d["status"] == "ok"):
        return False, d
    v = next(x for x in ffprobe(host(d["optimal"]["path"]))["streams"] if x["codec_type"] == "video")
    nsfw = d.get("nsfw_frames") or {}
    size = os.path.getsize(host(nsfw["path"]))
    # A remux keeps the source's tags (base.mp4 has no range tag); a transcode is tagged tv (see t_crop).
    return d["path"] in ("remux", "transcode") and (v["pix_fmt"], d["thumbnail"]["width"]) == ("yuv420p", 320) and \
        size == nsfw.get("count", 0) * 224 * 224 * 3 > 0, (v["pix_fmt"], v.get("color_range"), d["thumbnail"], nsfw, size)


def t_story():
    s, d = process_call("story", "rot90.mov", "video/quicktime", overlay="/data/in/overlay916.png",
                        story_crop={"left": 0.1, "top": 0.1, "width": 0.8, "height": 0.6},
                        trim={"start_ms": 500, "end_ms": 2500}, cover_time_ms=1000)
    if not (s == 200 and d["status"] == "ok"):
        return False, d
    o = d["optimal"]
    return d["path_reason"] == "story_overlay" and abs(o["width"] / o["height"] - 9 / 16) < 0.01 and \
        abs(o["duration_seconds"] - 2.0) < 0.1 and d["thumbnail"]["frame"] == "cover", (d["path_reason"], o, d["thumbnail"])


def t_trim():
    s, d = process_call("trim", "base.mp4", "video/mp4", trim={"start_ms": 1000, "end_ms": 2500})
    return s == 200 and d["status"] == "ok" and d["path_reason"] == "trim" and \
        abs(d["optimal"]["duration_seconds"] - 1.5) < 0.1, d


def t_crop():
    s, d = process_call("crop", "base.mp4", "video/mp4", crop={"left": 0.25, "top": 0.25, "width": 0.5, "height": 0.5})
    if not (s == 200 and d["status"] == "ok"):
        return False, d
    v = next(x for x in ffprobe(host(d["optimal"]["path"]))["streams"] if x["codec_type"] == "video")
    return d["path_reason"] == "post_crop" and (d["optimal"]["width"], d["optimal"]["height"]) == (640, 360) and \
        (v["pix_fmt"], v.get("color_range")) == ("yuv420p", "tv"), (d["path_reason"], d["optimal"], v.get("color_range"))


def t_png_alpha():
    s, d = process_call("alpha", "alpha.png", "image/png")
    return s == 200 and d["status"] == "ok" and d["encoding"] == "lossless", d


def t_cmyk():
    s, d = process_call("cmyk", "cmyk.jpg", "image/jpeg")
    return s == 200 and d["status"] == "ok" and d["encoding"] == "lossy" and d["decoder"] == "vips", d


def t_heic():
    s, d = process_call("heic", "photo.heic", "image/heic")
    return s == 200 and d["status"] == "ok" and d["path"] == "still" and d["thumbnail"]["width"] == 320, d


def t_animated():
    s, d = process_call("gif", "anim.gif", "image/gif")
    if not (s == 200 and d["status"] == "ok" and d["path"] == "animated"):
        return False, d
    frames = riff_chunks(host(d["optimal"]["path"])).count("ANMF")
    # The animated WebP as input: FFmpeg cannot decode it, libvips makes it.
    s2, d2 = process_call("webp-anim", "/data/out/gif/optimal.webp", "image/webp")
    if not (s2 == 200 and d2["status"] == "ok"):
        return False, d2
    before, after = webp_timing(host(d["optimal"]["path"])), webp_timing(host(d2["optimal"]["path"]))
    # Too many pixels for all the frames together.
    image = dict(PROCESS["image"], max_megapixels=1)
    s3, d3 = process_call("webp-big", "/data/out/gif/optimal.webp", "image/webp", image=image)
    return frames > 1 and before == after and d2["optimal"]["width"] > 0 and \
        (d3.get("status"), d3.get("reason")) == ("failed", "TOO_MANY_PIXELS"), (frames, before, after, d2["optimal"], d3.get("reason"), d3.get("message"))


def t_magick():
    s, d = process_call("bmp", "plain.bmp", "image/jpeg")
    return s == 200 and d["status"] == "ok" and d["decoder"] == "magick", d


def t_no_video():
    s, d = process_call("novideo", "tone.wav", "video/mp4")
    return s == 200 and (d["status"], d["reason"]) == ("failed", "NO_VIDEO_TRACK"), d


def t_timeout():
    p = copy.deepcopy(PROCESS["time_limits"])
    p["transcode"] = 1
    s, d = process_call("timeout", "long1080.mp4", "video/mp4", time_limits=p)
    left = os.listdir(os.path.join(OUT, "timeout"))
    return s == 200 and (d["status"], d["reason"]) == ("retry", "TIMEOUT") and not left, (s, d.get("status"), d.get("reason"), left)


def t_reserved():
    """Two long process calls take the heavy workers: a third gets 503, a check still runs."""
    res = {}
    long_cap = dict(PROCESS["video"], max_short_side=0, preset="medium")

    def heavy(i):
        res[i] = process_call(f"heavy{i}", "long1080.mp4", "video/mp4", video=long_cap)
    ts = [threading.Thread(target=heavy, args=(i,)) for i in (1, 2)]
    [t.start() for t in ts]
    time.sleep(1.5)
    s3, d3 = process_call("heavy3", "long1080.mp4", "video/mp4")
    s4, d4 = check_call("during", "base.mp4")
    [t.join() for t in ts]
    return (s3, d3.get("status"), s4, d4.get("status")) == (503, "retry", 200, "ok") and \
        all(v[1].get("status") == "ok" for v in res.values()), (s3, s4, {k: v[1].get("status") for k, v in res.items()})


def main():
    png(os.path.join(MEDIA, "overlay916.png"), 90, 160)
    bmp(os.path.join(MEDIA, "plain.bmp"), 64, 48)
    wav(os.path.join(MEDIA, "tone.wav"), 1)
    open(os.path.join(MEDIA, "empty.bin"), "w").close()
    open(os.path.join(MEDIA, "doc.pdf"), "wb").write(b"%PDF-1.7\n" + b"x" * 100)
    subprocess.run(["docker", "run", "-d", "--name", NAME, "-p", f"127.0.0.1:{PORT}:8086", "-e", "MMP_ROOT=/data",
                    "-e", "MMP_MAX_WORKERS=3", "-e", "MMP_CHECK_WORKERS=1", "-v", f"{MEDIA}:/data/in:ro",
                    "-v", f"{OUT}:/data/out", IMAGE], check=True, capture_output=True)
    for _ in range(50):
        try:
            urllib.request.urlopen(URL + "/health", timeout=1)
            break
        except OSError:
            time.sleep(0.2)

    test("check: video, clean original without tags", t_check_video)
    test("check: JPEG, clean original keeps orientation", t_check_jpeg)
    test("check: HEIC, clean original is a JPEG", t_check_heic)
    test("check: trim start, cover time clamped", t_check_trim_cover)
    test("check: 400 for a missing field or a bad path", t_check_400)
    test("check: EMPTY_FILE", refused("EMPTY_FILE", src="empty.bin"))
    test("check: UNSUPPORTED_FILE_TYPE", refused("UNSUPPORTED_FILE_TYPE", src="doc.pdf"))
    test("check: OVERLAY_NOT_ALLOWED", refused("OVERLAY_NOT_ALLOWED", src="cmyk.jpg", overlay="/data/in/overlay916.png"))
    test("check: INVALID_OVERLAY (not 9:16)", refused("INVALID_OVERLAY", src="base.mp4", overlay="/data/in/overlay.png"))
    test("check: CROP_NOT_ALLOWED", refused("CROP_NOT_ALLOWED", src="cmyk.jpg", crop={"left": 0, "top": 0, "width": 0.5, "height": 0.5}))
    test("check: INVALID_CROP", refused("INVALID_CROP", src="base.mp4", crop={"left": 0.6, "top": 0, "width": 0.5, "height": 0.5}))
    test("check: TRIM_NOT_ALLOWED", refused("TRIM_NOT_ALLOWED", src="cmyk.jpg", trim={"start_ms": 0, "end_ms": 1000}))
    test("check: INVALID_TRIM", refused("INVALID_TRIM", src="base.mp4", trim={"start_ms": 1000, "end_ms": 1050}))
    test("check: FILE_TOO_LARGE", refused("FILE_TOO_LARGE", src="base.mp4", limits=dict(LIMITS, max_file_bytes=1000)))
    test("check: VIDEO_TOO_LONG", refused("VIDEO_TOO_LONG", src="base.mp4", limits=dict(LIMITS, max_video_seconds=1)))
    test("process: video (yuv420p, thumbnail, NSFW)", t_video)
    test("process: story (overlay, crop, trim, cover)", t_story)
    test("process: trim", t_trim)
    test("process: post crop (yuv420p, tv range)", t_crop)
    test("process: PNG with alpha is lossless", t_png_alpha)
    test("process: CMYK JPEG", t_cmyk)
    test("process: HEIC", t_heic)
    test("process: animated GIF, then animated WebP (timing, pixel limit)", t_animated)
    test("process: ImageMagick fallback (BMP)", t_magick)
    test("process: audio only is NO_VIDEO_TRACK", t_no_video)
    test("process: step time limit (retry, TIMEOUT)", t_timeout)
    test("process: a worker stays free for check", t_reserved)

    left = [os.path.join(r, f) for r, _, fs in os.walk(OUT) for f in fs if f.startswith(".mmp-")]
    (PASS if not left else FAIL).append("no temporary files")
    print(f"{'PASS' if not left else 'FAIL'}  no temporary files left" + ("" if not left else f": {left[:5]}"))
    print(f"== {len(PASS)} passed, {len(FAIL)} failed")


try:
    main()
finally:
    subprocess.run(["docker", "rm", "-f", NAME], capture_output=True)
    subprocess.run(["docker", "run", "--rm", "-v", f"{OUT}:/o", "mmp-cstack", "sh", "-c", "rm -rf /o/*"], capture_output=True)
    shutil.rmtree(OUT, ignore_errors=True)
    for f in ("overlay916.png", "plain.bmp", "tone.wav", "empty.bin", "doc.pdf"):
        try:
            os.remove(os.path.join(MEDIA, f))
        except OSError:
            pass
sys.exit(1 if FAIL else 0)

#!/usr/bin/env python3
"""End-to-end test of POST /v1/media/run on the image, with object stores.

    python3 tests/media_run.py <image> <folder with the test media> <test CA folder>
    python3 tests/media_run.py --core          # prints the request of core's rules (docs/media-run-core.md)

Needs, on the docker network `mmp-objtest`:
  - MinIO with TLS (alias `minio`, port 9000; published on 127.0.0.1:19000), user mmptest / mmptest-secret-123,
    region ed-1, bucket mmp-test. It checks every signature.
  - fake-gcs-server with TLS (aliases `gcs` and `storage.googleapis.com`, port 443; published on 127.0.0.1:19443)
    started with `-public-host storage.googleapis.com`, bucket mmp-test. It does not check signatures.
  Both serve a certificate of the CA in <CA folder>/ca.crt. `tests/objstores.sh up <CA folder>` starts them.

Tests:
  1. parity (with OLD_IMAGE, an image that still has /v1/media/check and /v1/media/process): core's rules as a
     request give the same bytes as those two calls; with SWEEP=<folder>, the same on every file of the folder;
  2. checks: each violation, all listed; the edits; a step timeout; 503 when every worker is busy;
  3. S3: the input from a signed GET, the outputs to signed PUTs (one with a signed Content-Type); a bad signature,
     an expired URL, a missing object, too large, a failed upload;
  4. GCS: the same with V4-signed URLs on storage.googleapis.com;
  5. bad requests (400).
"""
import copy, datetime, hashlib, json, os, struct, subprocess, sys, tempfile, time, urllib.error, urllib.parse, \
    urllib.request, zlib

# ---------------------------------------------------------------- core's rules, as data

IMAGE_TYPES = ["image/png", "image/jpeg", "image/webp", "image/gif", "image/heic", "image/heif"]
VIDEO_TYPES = ["video/mp4", "video/quicktime", "video/x-msvideo", "video/webm", "video/x-matroska", "video/x-flv",
               "video/x-ms-wmv", "video/3gpp", "video/x-m4v"]
SDR_TAGS = ["bt709", "smpte170m", "bt470bg", "unknown", "unspecified", ""]
# core's VideoRemuxPolicy: the video may be copied into an MP4 as it is.
REMUX_VIDEO = {
    "edited": False, "container_in": ["mp4", "mov"], "video_codec_in": ["h264"],
    "video_profile_in": ["baseline", "constrained baseline", "main", "high"], "max_video_level": 42,
    "pix_fmt_in": ["yuv420p"], "transfer_in": SDR_TAGS, "primaries_in": SDR_TAGS, "matrix_in": SDR_TAGS,
    "max_short_side": 1080, "max_fps": 60.5, "max_bitrate": 8000000,
}
MAGICK = {"magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024,
                     "max_output_side": 3840}}
MASTER = {"width": 1920, "colour": "wide"}


def core_plans(dest, limits=None, story=False, times=None):
    """core's upload checks and MediaOptimizationService, as plans. `dest(name, ext)` gives each destination."""
    lim = dict(max_bytes=100 << 20, max_duration_ms=600_000, mp=100_000_000, mp_jpeg=256_000_000, short_side=2160)
    lim.update(limits or {})
    tl = dict(remux=60, transcode=100, thumbnail=30, nsfw=30)
    tl.update(times or {})

    def limits_of(max_pixels=None, max_animation_pixels=None, video=False):
        return {"max_bytes": lim["max_bytes"], "max_duration_ms": lim["max_duration_ms"] if video else None,
                "duration_unknown": "pass", "max_pixels": max_pixels, "max_animation_pixels": max_animation_pixels,
                # not core's rule today: the 4K input limit of decisions.md ("Sizes")
                "max_short_side": lim["short_side"] if video else None}

    def original(required=False, op=None):
        o = {"name": "original", "to": dest("original", None), "required": required, "time_limit_seconds": tl["remux"]}
        o.update(op or {"op": "strip_metadata"})
        return o

    def nsfw(**op):
        return dict({"name": "nsfw", "to": dest("nsfw", "rgb"), "required": False, "time_limit_seconds": tl["nsfw"],
                     "op": "sample_frames", "size": 224, "count": 10, "interval_seconds": 3, "append": [],
                     "append_only_if_sampled": False}, **op)

    if story:
        optimal_choose = [
            {"op": "transcode", "codec": "h264", "crf": 28, "preset": "veryfast", "max_short_side": 1080,
             "canvas": {"width": 1080, "height": 1920}, "use_trim": True, "use_crop": True, "use_overlay": True,
             "audio": "aac", "audio_undecodable": "drop"}]
    else:
        optimal_choose = [
            {"op": "remux", "audio": "copy", "audio_max_channels": 2, "time_limit_seconds": tl["remux"],
             "if": dict(REMUX_VIDEO, audio={"codec_in": ["aac"], "profile_in": ["lc"], "max_channels": 2, "or_none": True})},
            {"op": "remux", "audio": "aac", "audio_max_channels": 2, "time_limit_seconds": tl["remux"], "if": REMUX_VIDEO},
            {"op": "transcode", "codec": "h264", "crf": 28, "preset": "veryfast", "max_short_side": 1080, "canvas": None,
             "use_trim": True, "use_crop": True, "use_overlay": False, "audio": "aac", "audio_undecodable": "drop"}]
    video = {
        "name": "video", "when": {"types": VIDEO_TYPES, "animated": None}, "limits": limits_of(video=True),
        "allow_edits": ["trim", "crop", "overlay", "cover"],
        "outputs": [
            original(),
            {"name": "optimal", "to": dest("optimal", "mp4"), "required": True, "time_limit_seconds": tl["transcode"],
             "choose": optimal_choose},
            {"name": "thumbnail", "to": dest("thumbnail", "webp"), "required": True,
             "time_limit_seconds": tl["thumbnail"], "op": "frame", "from": "optimal", "at": "cover", "width": 320,
             "upscale": True, "format": "webp", "quality": 80},
            nsfw(**{"from": "optimal", "method": "slots", "append": ["thumbnail"], "append_only_if_sampled": True}),
        ]}

    def animated(t, **lim_kw):
        return {
            "name": f"animated {t}", "when": {"types": [t], "animated": True}, "limits": limits_of(**lim_kw),
            "allow_edits": [], "outputs": [
                original(),
                {"name": "optimal", "to": dest("optimal", "webp"), "required": True, "time_limit_seconds": tl["remux"],
                 "op": "animated_webp", "width": 1920, "quality": 80, "upscale": False},
                {"name": "thumbnail", "to": dest("thumbnail", "webp"), "required": True,
                 "time_limit_seconds": tl["thumbnail"], "op": "frame", "at": "first", "width": 320, "upscale": True,
                 "format": "webp", "quality": 80},
                nsfw(method="spread"),
            ]}

    def image(name, src):
        return {"op": "image", "from": src, "width": 320 if name == "thumbnail" else 1920, "master": MASTER,
                "colour": "srgb" if name == "thumbnail" else "master", "format": "webp", "quality": 80,
                "lossless": False, "alpha": "flatten", "background": [255, 255, 255],
                "keep_icc": name == "optimal", "fallback_decoder": MAGICK}

    def still(plan_name, types, max_pixels, alpha_capable, heic=False):
        src = "original" if heic else "input"
        outs = []
        for name in ("thumbnail", "optimal"):
            lossy = image(name, src)
            item = {"name": name, "to": dest(name, "webp"), "required": True, "time_limit_seconds": tl["thumbnail"]}
            if alpha_capable:
                lossless = dict(lossy, lossless=True, alpha="keep", **{"if": {"alpha_used": True}})
                item["choose"] = [lossless, lossy]
            else:
                item.update(lossy)
            outs.append(item)
        orig = original(required=True, op={"op": "image", "width": None, "master": None, "colour": "keep",
                                           "format": "jpeg", "quality": 90, "lossless": False, "alpha": "keep",
                                           "background": [255, 255, 255], "keep_icc": True,
                                           "fallback_decoder": None}) if heic else original()
        return {"name": plan_name, "when": {"types": types, "animated": None if heic or "jpeg" in types else False},
                "limits": limits_of(max_pixels=max_pixels), "allow_edits": [],
                "outputs": [orig] + outs + [nsfw(**{"from": "thumbnail", "method": "single"})]}

    return [
        video,
        animated("image/gif"),
        animated("image/webp", max_animation_pixels=lim["mp"]),
        still("heic", ["image/heic", "image/heif"], lim["mp"], False, heic=True),
        still("jpeg", ["image/jpeg"], lim["mp_jpeg"], False),
        still("png or webp", ["image/png", "image/webp"], lim["mp"], True),
        still("gif", ["image/gif"], lim["mp"], False),
    ]


def core_request(input_src, dest, edits=None, call_seconds=300, **kw):
    return {"input": input_src, "max_input_bytes": 256 << 20, "time_limit_seconds": call_seconds,
            "edits": edits or {}, "plans": core_plans(dest, **kw)}


if len(sys.argv) > 1 and sys.argv[1] == "--core":
    print(json.dumps(core_request({"url": "<signed GET of the upload>"},
                                  lambda n, ext: {"url": f"<signed PUT of {n}>"},
                                  edits={"trim": {"start_ms": 1200, "end_ms": None, "end_tolerance_ms": 200, "min_span_ms": 100},
                                         "cover_ms": 3000},
                                  limits={"max_bytes": 180 << 20, "max_duration_ms": 180_000},
                                  times={"remux": 300, "transcode": 1200, "thumbnail": 120, "nsfw": 120},
                                  call_seconds=1800), indent=1))
    sys.exit(0)

# ---------------------------------------------------------------- the test

IMAGE, MEDIA, CA = sys.argv[1], os.path.realpath(sys.argv[2]), os.path.realpath(sys.argv[3])
PORT = int(os.environ.get("PORT", "18397"))
URL = f"http://127.0.0.1:{PORT}"
NAME = f"mmp-run-{os.getpid()}"
WORK = tempfile.mkdtemp(dir=os.environ.get("TMPDIR"))  # MMP_WORK_DIR of the new service: empty after every call
os.chmod(WORK, 0o777)
WORKERS = 3
OUT = tempfile.mkdtemp(dir=os.environ.get("TMPDIR"))
os.chmod(OUT, 0o777)
PASS, FAIL = [], []
S3_INSIDE, S3_HOST = "https://minio:9000", "https://localhost:19000"
GCS_HOST = "storage.googleapis.com"
BUCKET = "mmp-test"


OLD_IMAGE = os.environ.get("OLD_IMAGE")  # an image that still has /v1/media/check and /v1/media/process
OLD_URL = f"http://127.0.0.1:{PORT + 1}" if OLD_IMAGE else URL


def post(path, body, timeout=600):
    base = OLD_URL if path in ("/v1/media/check", "/v1/media/process") else URL
    req = urllib.request.Request(base + path, json.dumps(body).encode(), {"content-type": "application/json"})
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


def path_dest(case):
    out(case)
    return lambda n, ext: {"path": f"/data/out/{case}/{n}.{ext or 'bin'}"}


def sha(path):
    return hashlib.sha256(open(path, "rb").read()).hexdigest()[:16] if os.path.exists(path) else None


def host(p):
    return p.replace("/data/out", OUT, 1).replace("/data/in", MEDIA, 1)


def png(path, w, h):
    raw = b"".join(b"\0" + bytes((200, 50, 50, 128)) * w for _ in range(h))
    chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
    open(path, "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0))
                           + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))


def test(name, fn):
    t = time.time()
    try:
        fn()
        PASS.append(name)
        print(f"PASS {name} ({time.time() - t:.1f} s)", flush=True)
    except AssertionError as e:
        FAIL.append(name)
        print(f"FAIL {name}: {e}", flush=True)
    except Exception as e:  # noqa: BLE001
        FAIL.append(name)
        print(f"FAIL {name}: {type(e).__name__}: {e}", flush=True)


# ---- the old call, for parity

OLD = {
    "time_limit_seconds": 300,
    "time_limits": {"remux": 60, "transcode": 100, "thumbnail": 30, "nsfw": 30},
    "thumbnail_width": 320, "webp_quality": 80,
    "video": {"crf": 28, "preset": "veryfast", "max_short_side": 1080, "remux_max_bitrate": 8000000},
    "image": {"optimal_width": 1920, "max_megapixels": 100, "max_megapixels_jpeg": 256, "magick_max_side": 3840},
    "magick": {"memory_mb": 512, "map_mb": 512, "area_mp": 128, "max_side": 20000, "disk_mb": 1024},
    "nsfw": {"frames": 10, "interval_seconds": 3, "size": 224},
}


def old_process(case, src, typ, **kw):
    body = dict(copy.deepcopy(OLD), input=src, type=typ, output_dir=f"/data/out/{case}")
    out(case)
    body.update(kw)
    return post("/v1/media/process", body)


def parity(case, src, typ, edits=None, old_kw=None, story=False, heic=False, expect_nsfw_diff=False):
    def run():
        s, new = post("/v1/media/run", core_request({"path": src}, path_dest(f"{case}-new"), edits=edits, story=story))
        assert s == 200 and new["status"] == "done", (s, new.get("status"), new.get("error"), new.get("violations"), new.get("outputs"))
        old_src = src
        if heic:  # core optimises the clean JPEG that the upload check stored
            _, chk = old_check(f"{case}-check", src)
            cp = chk["clean_original"]["path"]
            old_src = cp if cp.startswith("/") else f"/data/out/{case}-check/{cp}"
            assert sha(host(old_src)) == sha(os.path.join(OUT, f"{case}-new", "original.bin")), "the clean JPEG differs"
        s, old = old_process(f"{case}-old", old_src, typ, **(old_kw or {}))
        assert s == 200 and old["status"] == "ok", (s, old)
        ext_o = "mp4" if typ.startswith("video/") else "webp"
        pairs = [("optimal", f"optimal.{ext_o}", f"optimal.{ext_o}"), ("thumbnail", "thumbnail.webp", "thumbnail.webp"),
                 ("nsfw", "nsfw.rgb", "nsfw.rgb")]
        diffs = []
        for what, a, b in pairs:
            ha, hb = sha(os.path.join(OUT, f"{case}-new", a)), sha(os.path.join(OUT, f"{case}-old", b))
            if ha != hb and not (what == "nsfw" and expect_nsfw_diff):
                diffs.append(f"{what}: new {ha} old {hb}")
        o = new["outputs"]["optimal"]
        if typ.startswith("video/"):
            old_path = {"remux": 0, "remux_reencode_audio": 1, "transcode": 2}[old["path"]]
            new_path = o.get("chosen", 0) if not story else 2
            if new_path != old_path:
                diffs.append(f"path: new {o.get('tried')} old {old['path']} {old['path_reason']}")
            if o["audio"] != old["audio"]:
                diffs.append(f"audio: new {o['audio']} old {old['audio']}")
        assert not diffs, diffs
    return run


def t_rejections():
    m = "/data/in/"
    cases = [
        ("empty.bin", {}, {}, ["empty"]),
        ("doc.pdf", {}, {}, ["type"]),
        ("base.mp4", {}, {"max_bytes": 1000}, ["max_bytes"]),
        ("base.mp4", {}, {"max_duration_ms": 1000}, ["max_duration_ms"]),
        ("base.mp4", {"trim": {"start_ms": 1000, "end_ms": 1050, "end_tolerance_ms": 200, "min_span_ms": 100}}, {}, ["trim"]),
        ("base.mp4", {"crop": {"left": 0.6, "top": 0, "width": 0.5, "height": 0.5, "min_side": 0.01, "edge_tolerance": 1e-6}}, {}, ["crop"]),
        ("base.mp4", {"overlay": {"source": {"path": m + "overlay.png"}, "max_bytes": 1 << 20, "max_side": 4096,
                                  "aspect": [9, 16], "aspect_tolerance": 0.02}}, {}, ["overlay"]),
        ("cmyk.jpg", {"crop": {"left": 0, "top": 0, "width": 0.5, "height": 0.5, "min_side": 0.01, "edge_tolerance": 1e-6}}, {}, ["edit_not_allowed"]),
        ("orient6.jpg", {}, {"mp_jpeg": 1_000_000}, ["max_pixels"]),
        ("base.mp4", {}, {"short_side": 100}, ["max_short_side"]),
        # every failure is listed, not only the first
        ("base.mp4", {"trim": {"start_ms": 1000, "end_ms": 1050, "end_tolerance_ms": 200, "min_span_ms": 100}},
         {"max_bytes": 1000}, ["max_bytes", "trim"]),
    ]
    for i, (src, edits, lim, want) in enumerate(cases):
        s, d = post("/v1/media/run", core_request({"path": m + src}, path_dest(f"reject{i}"), edits=edits, limits=lim))
        got = sorted(v["check"] for v in d.get("violations", []))
        assert s == 200 and d["status"] == "rejected" and got == sorted(want), (src, s, d.get("status"), d.get("violations"), d.get("error"))
        assert not os.listdir(os.path.join(OUT, f"reject{i}")), f"{src}: files were stored"


def t_trim_keeps_all():
    # A trim of the whole video is no trim: the video may be remuxed.
    edits = {"trim": {"start_ms": 0, "end_ms": 3100, "end_tolerance_ms": 200, "min_span_ms": 100}, "cover_ms": 99000}
    s, d = post("/v1/media/run", core_request({"path": "/data/in/base.mp4"}, path_dest("trimall"), edits=edits))
    assert s == 200 and d["status"] == "done", d
    assert d["facts"]["trim"] is None and d["outputs"]["optimal"]["chosen"] == 0, (d["facts"], d["outputs"]["optimal"])
    assert d["facts"]["cover_ms"] == d["facts"]["duration_ms"], d["facts"]
    assert d["outputs"]["thumbnail"]["frame"] in ("cover", "last"), d["outputs"]["thumbnail"]


def t_optional_failure():
    # An optional output that fails (a picture of raw RGB): the call is done, and the others are stored.
    bad = {"name": "bad", "to": {"path": "/data/out/optional/bad.webp"}, "required": False, "time_limit_seconds": 30,
           "op": "frame", "from": "nsfw", "at": "first", "width": 100, "upscale": False, "format": "webp",
           "quality": 80}
    req = core_request({"path": "/data/in/base.mp4"}, path_dest("optional"))
    req["plans"][0]["outputs"].append(bad)
    s, d = post("/v1/media/run", req)
    assert s == 200 and d["status"] == "done", (s, d.get("status"), d.get("error"))
    assert d["outputs"]["bad"]["status"] == "failed" and "bad" not in d["uploaded"] and len(d["uploaded"]) == 4, d
    # The same output, required: the call fails and nothing is stored.
    req = core_request({"path": "/data/in/base.mp4"}, path_dest("required"))
    req["plans"][0]["outputs"].append(dict(bad, required=True, to={"path": "/data/out/required/bad.webp"}))
    s, d = post("/v1/media/run", req)
    assert s == 200 and d["status"] == "failed" and d["error"]["output"] == "bad" and d["uploaded"] == [], d
    assert not os.listdir(os.path.join(OUT, "required")), os.listdir(os.path.join(OUT, "required"))


def t_timeout():
    # A transcode longer than its limit: failed, kind timeout, nothing stored; the worker is replaced and the next
    # call works.
    crop = {"left": 0.1, "top": 0.1, "width": 0.8, "height": 0.8, "min_side": 0.01, "edge_tolerance": 1e-6}
    s, d = post("/v1/media/run", core_request({"path": "/data/in/long1080.mp4"}, path_dest("timeout"), edits={"crop": crop},
                                              times={"transcode": 1}))
    assert s == 200 and d["status"] == "failed" and d["error"]["kind"] == "timeout" and d["error"]["output"] == "optimal", d.get("error")
    assert d["uploaded"] == [] and not os.listdir(os.path.join(OUT, "timeout")), os.listdir(os.path.join(OUT, "timeout"))
    s, d = post("/v1/media/run", core_request({"path": "/data/in/base.mp4"}, path_dest("after-timeout")))
    assert s == 200 and d["status"] == "done", d.get("error")


def t_call_timeout():
    # The whole call past its limit: 504, the worker is killed, nothing stays in the destination or the work folder.
    crop = {"left": 0.1, "top": 0.1, "width": 0.8, "height": 0.8, "min_side": 0.01, "edge_tolerance": 1e-6}
    s, d = post("/v1/media/run", core_request({"path": "/data/in/long1080.mp4"}, path_dest("call-timeout"),
                                              edits={"crop": crop}, call_seconds=1))
    assert s == 504, (s, d)
    time.sleep(1)
    assert not os.listdir(os.path.join(OUT, "call-timeout")), os.listdir(os.path.join(OUT, "call-timeout"))
    assert not os.listdir(WORK), os.listdir(WORK)
    s, d = post("/v1/media/run", core_request({"path": "/data/in/base.mp4"}, path_dest("after-call-timeout")))
    assert s == 200 and d["status"] == "done", d.get("error")


def t_work_dir_empty():
    assert not os.listdir(WORK), os.listdir(WORK)


def t_busy():
    # Every worker busy: one more call gets 503 at once (the caller retries later).
    import threading
    crop = {"left": 0.1, "top": 0.1, "width": 0.8, "height": 0.8, "min_side": 0.01, "edge_tolerance": 1e-6}
    res = {}

    def long_call(i):
        res[i] = post("/v1/media/run", core_request({"path": "/data/in/long1080.mp4"}, path_dest(f"busy{i}"),
                                                    edits={"crop": crop}))
    ts = [threading.Thread(target=long_call, args=(i,)) for i in range(WORKERS)]
    for t in ts:
        t.start()
    time.sleep(1.5)
    t0 = time.time()
    s, d = post("/v1/media/run", core_request({"path": "/data/in/base.mp4"}, path_dest("busy-extra")))
    took = time.time() - t0
    for t in ts:
        t.join()
    assert s == 503 and took < 1, (s, took, d)
    assert all(r[0] == 200 and r[1]["status"] == "done" for r in res.values()), {i: (r[0], r[1].get("status")) for i, r in res.items()}


def t_bad_requests():
    good = core_request({"path": "/data/in/base.mp4"}, path_dest("bad"))
    for mutate, want in [
        (lambda r: r.pop("max_input_bytes"), "max_input_bytes"),
        (lambda r: r["plans"][0]["outputs"][1]["choose"][2].pop("crf"), "crf"),
        (lambda r: r["plans"][0]["outputs"][2].update(extra=1), "extra"),
        (lambda r: r["plans"][0]["outputs"][2].update({"from": "nsfw"}), "not an earlier output"),
        (lambda r: r.update(input={"path": "/mmp"}), "outside"),
        (lambda r: r.update(input={"url": "ftp://x/y"}), "http"),
        (lambda r: r["plans"][0]["outputs"][0].update(to={"path": "/data/out/nope/x.bin"}), "nope"),
    ]:
        r = copy.deepcopy(good)
        mutate(r)
        s, d = post("/v1/media/run", r)
        assert s == 400 and want in d.get("error", ""), (want, s, d)


# ---- object stores

def s3(endpoint):
    import boto3
    from botocore.config import Config
    return boto3.client("s3", endpoint_url=endpoint, aws_access_key_id="mmptest", aws_secret_access_key="mmptest-secret-123",
                        region_name="ed-1", verify=os.path.join(CA, "ca.crt"),
                        config=Config(signature_version="s3v4", s3={"addressing_style": "path"}))


def s3_get_url(key, expires=600):
    return s3(S3_INSIDE).generate_presigned_url("get_object", Params={"Bucket": BUCKET, "Key": key}, ExpiresIn=expires)


def s3_put_url(key, content_type=None):
    p = {"Bucket": BUCKET, "Key": key}
    if content_type:
        p["ContentType"] = content_type
    return s3(S3_INSIDE).generate_presigned_url("put_object", Params=p, ExpiresIn=600)


GCS_KEY = None


def gcs_url(method, key, expires=600):
    """A V4 signed URL of GCS (path style), signed with a throwaway RSA key: the fake does not check it."""
    global GCS_KEY
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import padding, rsa
    if GCS_KEY is None:
        GCS_KEY = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    now = datetime.datetime.now(datetime.timezone.utc)
    stamp, day = now.strftime("%Y%m%dT%H%M%SZ"), now.strftime("%Y%m%d")
    scope = f"{day}/auto/storage/goog4_request"
    path = "/" + BUCKET + "/" + urllib.parse.quote(key, safe="/")
    q = {"X-Goog-Algorithm": "GOOG4-RSA-SHA256", "X-Goog-Credential": f"mmp-test@example.iam.gserviceaccount.com/{scope}",
         "X-Goog-Date": stamp, "X-Goog-Expires": str(expires), "X-Goog-SignedHeaders": "host"}
    query = "&".join(f"{urllib.parse.quote(k, safe='')}={urllib.parse.quote(v, safe='')}" for k, v in sorted(q.items()))
    canonical = f"{method}\n{path}\n{query}\nhost:{GCS_HOST}\n\nhost\nUNSIGNED-PAYLOAD"
    to_sign = f"GOOG4-RSA-SHA256\n{stamp}\n{scope}\n{hashlib.sha256(canonical.encode()).hexdigest()}"
    sig = GCS_KEY.sign(to_sign.encode(), padding.PKCS1v15(), hashes.SHA256()).hex()
    return f"https://{GCS_HOST}{path}?{query}&X-Goog-Signature={sig}"


def curl_gcs(*args):
    r = subprocess.run(["curl", "-s", "--cacert", os.path.join(CA, "ca.crt"), "--resolve", f"{GCS_HOST}:19443:127.0.0.1", *args],
                       capture_output=True)
    return r.stdout


def gcs_meta(key):
    return json.loads(curl_gcs(f"https://{GCS_HOST}:19443/storage/v1/b/{BUCKET}/o/{urllib.parse.quote(key, safe='')}") or b"{}")


def t_s3():
    c = s3(S3_HOST)
    c.upload_file(os.path.join(MEDIA, "meta.mov"), BUCKET, "in/meta.mov")
    case = f"s3-{os.getpid()}"
    types = {"thumbnail": "image/webp"}  # signed Content-Type: must be sent as signed
    dest = lambda n, ext: {"url": s3_put_url(f"{case}/{n}", types.get(n)),
                           **({"headers": {"Content-Type": types[n]}} if n in types else {})}
    s, d = post("/v1/media/run", core_request({"url": s3_get_url("in/meta.mov")}, dest))
    assert s == 200 and d["status"] == "done", (s, d.get("status"), d.get("error"), d.get("outputs"))
    assert sorted(d["uploaded"]) == ["nsfw", "optimal", "original", "thumbnail"], d["uploaded"]
    # the same request with paths: the stored objects are the same bytes
    s, p = post("/v1/media/run", core_request({"path": "/data/in/meta.mov"}, path_dest(case)))
    assert p["status"] == "done", p
    for n, ext in [("original", "bin"), ("optimal", "mp4"), ("thumbnail", "webp"), ("nsfw", "rgb")]:
        obj = c.get_object(Bucket=BUCKET, Key=f"{case}/{n}")
        body = obj["Body"].read()
        want = d["outputs"][n]["type"]
        assert obj["ContentType"] == want, (n, obj["ContentType"], want)
        assert hashlib.sha256(body).hexdigest()[:16] == sha(os.path.join(OUT, case, f"{n}.{ext}")), n
    # the original has no metadata left (the GPS/title of meta.mov)
    assert b"SecretCam" not in c.get_object(Bucket=BUCKET, Key=f"{case}/original")["Body"].read()


def t_s3_errors():
    c = s3(S3_HOST)
    c.upload_file(os.path.join(MEDIA, "base.mp4"), BUCKET, "in/base.mp4")
    dest = lambda n, ext: {"url": s3_put_url(f"err/{n}")}
    # a bad signature on the input
    bad = s3_get_url("in/base.mp4")[:-1] + "0"
    s, d = post("/v1/media/run", core_request({"url": bad}, dest))
    assert s == 200 and d["status"] == "failed" and d["error"]["kind"] == "download" and d["error"]["http_status"] == 403, d
    # an expired URL
    old = s3_get_url("in/base.mp4", expires=1)
    time.sleep(2)
    s, d = post("/v1/media/run", core_request({"url": old}, dest))
    assert d["status"] == "failed" and d["error"]["http_status"] == 403, d["error"]
    # a missing object
    s, d = post("/v1/media/run", core_request({"url": s3_get_url("in/none.mp4")}, dest))
    assert d["status"] == "failed" and d["error"]["http_status"] == 404, d["error"]
    # larger than max_input_bytes
    r = core_request({"url": s3_get_url("in/base.mp4")}, dest)
    r["max_input_bytes"] = 1000
    s, d = post("/v1/media/run", r)
    assert d["status"] == "failed" and d["error"]["kind"] == "too_large", d["error"]
    # an upload that fails (a signed Content-Type that is not sent): the answer lists what was stored before it
    def dest2(n, ext):
        if n == "thumbnail":
            return {"url": s3_put_url(f"err2/{n}", "image/png")}
        return {"url": s3_put_url(f"err2/{n}")}
    s, d = post("/v1/media/run", core_request({"url": s3_get_url("in/base.mp4")}, dest2))
    assert d["status"] == "failed" and d["error"]["kind"] == "upload" and d["error"]["output"] == "thumbnail", d["error"]
    assert d["error"]["http_status"] == 403 and d["uploaded"] == ["original", "optimal"], (d["error"], d["uploaded"])


def t_gcs():
    curl_gcs("-X", "PUT", "--data-binary", "@" + os.path.join(MEDIA, "alpha.png"), gcs_url("PUT", "in/alpha.png").replace(GCS_HOST, GCS_HOST + ":19443", 1))
    case = f"gcs-{os.getpid()}"
    dest = lambda n, ext: {"url": gcs_url("PUT", f"{case}/{n}")}
    s, d = post("/v1/media/run", core_request({"url": gcs_url("GET", "in/alpha.png")}, dest))
    assert s == 200 and d["status"] == "done", (s, d.get("status"), d.get("error"), d.get("outputs"))
    assert d["outputs"]["optimal"]["encoding"] == "lossless", d["outputs"]["optimal"]
    s, p = post("/v1/media/run", core_request({"path": "/data/in/alpha.png"}, path_dest(case)))
    for n, ext in [("original", "bin"), ("optimal", "webp"), ("thumbnail", "webp"), ("nsfw", "rgb")]:
        meta = gcs_meta(f"{case}/{n}")
        assert meta.get("contentType") == d["outputs"][n]["type"], (n, meta)
        got = curl_gcs(f"https://{GCS_HOST}:19443/{BUCKET}/{case}/{n}")
        assert hashlib.sha256(got).hexdigest()[:16] == sha(os.path.join(OUT, case, f"{n}.{ext}")), n
    # a missing object
    s, d = post("/v1/media/run", core_request({"url": gcs_url("GET", "in/none.png")}, dest))
    assert d["status"] == "failed" and d["error"]["http_status"] == 404, d["error"]


def t_animated_webp_nsfw():
    # core samples an animated WebP over its length (its NsfwFrameExtractor); the old call used the thumbnail only.
    s, d = post("/v1/media/run", core_request({"path": "/data/in/anim.gif"}, path_dest("awebp-src")))
    assert s == 200 and d["status"] == "done", d.get("error")
    s, d = post("/v1/media/run", core_request({"path": "/data/out/awebp-src/optimal.webp"}, path_dest("awebp")))
    assert s == 200 and d["status"] == "done" and d["plan"] == "animated image/webp", d
    assert d["outputs"]["nsfw"]["count"] == 10, d["outputs"]["nsfw"]


SWEEP = os.environ.get("SWEEP")


def old_check(case, src):
    out(case)
    limits = {"image_types": IMAGE_TYPES, "video_types": VIDEO_TYPES, "max_file_bytes": 100 << 20,
              "max_video_seconds": 600, "max_overlay_bytes": 1 << 20, "max_megapixels": 100, "max_megapixels_jpeg": 256}
    return post("/v1/media/check", {"input": src, "output_dir": f"/data/out/{case}", "time_limit_seconds": 300,
                                    "limits": limits, "clean": {"heic_to": "image/jpeg", "quality": 90}})


def t_sweep():
    """Every file of $SWEEP (mounted at /data/sweep) through the new call and through the old check + process
    (as core calls them: process on the clean original of a HEIC). The same answer and the same bytes, or a DIFF."""
    from collections import Counter
    seen, diff, kinds = 0, [], Counter()
    log = open(os.path.join(OUT, "sweep.txt"), "w")
    for root, _, names in os.walk(SWEEP):
        for n in sorted(names):
            rel = os.path.relpath(os.path.join(root, n), SWEEP)
            src = "/data/sweep/" + rel
            case = "sweep-" + hashlib.sha256(rel.encode()).hexdigest()[:10]
            _, new = post("/v1/media/run", core_request({"path": src}, path_dest(case + "-new")))
            _, chk = old_check(case + "-old", src)
            ns, cs = new.get("status"), chk.get("status")
            why = []
            if cs == "rejected" or ns == "rejected":
                got = [v["check"] for v in new.get("violations", [])]
                kind = f"rejected: new {got} old {chk.get('code')}"
                if ns != "rejected" or cs != "rejected":
                    why.append(f"new {ns} {got} {(new.get('error') or {}).get('message')}, old check {cs} {chk.get('code')}")
            else:
                t = chk.get("type")
                clean = chk.get("clean_original") or {}
                o = (new.get("outputs") or {}).get("original") or {}
                cp = clean.get("path", "-")
                cp = cp if cp.startswith("/") else f"/data/out/{case}-old/{cp}"
                old_orig = host(cp)
                new_orig = os.path.join(OUT, case + "-new", "original.bin")
                if ns == "done" and clean and sha(new_orig) != sha(old_orig):
                    # Matroska and WebM have random UIDs: the old check differs from itself there too.
                    _, again = old_check(case + "-oldclean2", src)
                    p2 = (again.get("clean_original") or {}).get("path", "-")
                    p2 = host(p2 if p2.startswith("/") else f"/data/out/{case}-oldclean2/{p2}")
                    if sha(p2) != sha(old_orig):
                        unstable_note = " (original differs from run to run)"
                    else:
                        why.append(f"original: new {o.get('status')} {o.get('type')}, old {clean.get('type')}")
                        unstable_note = ""
                else:
                    unstable_note = ""
                proc_src = cp if t in ("image/heic", "image/heif") and clean else src
                _, old = old_process(case + "-old", proc_src, t)
                os_ = old.get("status")
                kind = f"{new.get('plan')}: new {ns} old {os_}" + unstable_note
                if (ns == "done") != (os_ == "ok"):
                    why.append(f"new {ns} {(new.get('error') or {}).get('message')}, old {os_} {old.get('message')}")
                elif ns == "done":
                    seen += 1
                    ext = "mp4" if t.startswith("video/") else "webp"
                    files = [f for f in (f"optimal.{ext}", "thumbnail.webp", "nsfw.rgb")
                             if not (f == "nsfw.rgb" and new["plan"] == "animated image/webp")]
                    differ = lambda a, b: [f for f in files if sha(os.path.join(OUT, a, f)) != sha(os.path.join(OUT, b, f))]
                    bad = differ(case + "-new", case + "-old")
                    if bad:
                        # Run both again: some files never decode to the same frames twice, in either call.
                        post("/v1/media/run", core_request({"path": src}, path_dest(case + "-new2")))
                        old_process(case + "-old2", proc_src, t)
                        pairs = [(n_, o_) for n_ in (case + "-new", case + "-new2") for o_ in (case + "-old", case + "-old2")]
                        bad = [f for f in bad if all(f in differ(n_, o_) for n_, o_ in pairs)]
                        unstable = set(differ(case + "-new", case + "-new2")) | set(differ(case + "-old", case + "-old2"))
                        if unstable & set(bad):
                            kind += f" (differs from run to run: {sorted(unstable & set(bad))})"
                            bad = [f for f in bad if f not in unstable]
                    why += bad
            kinds[kind] += 1
            line = f"{'DIFF' if why else 'same'} {rel}: {kind} {why if why else ''}"
            print(line, file=log, flush=True)
            if why:
                diff.append((rel, why))
    for k, v in sorted(kinds.items()):
        print(f"    {v:4d}  {k}")
    for d in diff:
        print("    DIFF", d)
    assert not diff and seen > 0, f"{len(diff)} files differ"


def main():
    png(os.path.join(MEDIA, "overlay916.png"), 90, 160)
    open(os.path.join(MEDIA, "empty.bin"), "wb").close()
    open(os.path.join(MEDIA, "doc.pdf"), "wb").write(b"%PDF-1.4\n%test\n")
    with open(os.path.join(MEDIA, "tone.wav"), "wb") as f:
        n = 8000
        f.write(b"RIFF" + struct.pack("<I", 36 + n) + b"WAVEfmt " + struct.pack("<IHHIIHH", 16, 1, 1, 8000, 8000, 1, 8)
                + b"data" + struct.pack("<I", n) + bytes(128 for _ in range(n)))
    uid = f"{os.getuid()}:{os.getgid()}"
    containers = [(NAME, IMAGE, PORT)] + ([(NAME + "-old", OLD_IMAGE, PORT + 1)] if OLD_IMAGE else [])
    for name, image, port in containers:
        # The image's /tmp belongs to its own user (10001); this test runs as the caller's user, for the outputs.
        subprocess.run(["docker", "run", "-d", "--rm", "--name", name, "--network", "mmp-objtest", "--user", uid,
                        "--security-opt", "label=disable", "--tmpfs", "/tmp:rw,mode=1777", "-p", f"127.0.0.1:{port}:8086",
                        "-e", "MMP_ROOT=/data", "-e", f"MMP_MAX_WORKERS={WORKERS}",
                        "-e", "MMP_CA_FILE=/certs/ca.crt", "-v", f"{CA}:/certs:ro",
                        "-e", "MMP_WORK_DIR=/work", "-v", f"{WORK}:/work",
                        "-v", f"{MEDIA}:/data/in:ro", "-v", f"{OUT}:/data/out"]
                       + (["-v", f"{SWEEP}:/data/sweep:ro"] if SWEEP else []) + [image], check=True, stdout=subprocess.DEVNULL)
    try:
        for base in {URL, OLD_URL}:
            for _ in range(100):
                try:
                    urllib.request.urlopen(base + "/health", timeout=1).read()
                    break
                except OSError:
                    time.sleep(0.1)
        if SWEEP:
            assert OLD_IMAGE, "the sweep compares with OLD_IMAGE"
            test(f"parity sweep of {SWEEP}", t_sweep)
            return
        m = "/data/in/"
        overlay = {"source": {"path": m + "overlay916.png"}, "max_bytes": 1 << 20, "max_side": 4096,
                   "aspect": [9, 16], "aspect_tolerance": 0.02}
        trim = {"start_ms": 1000, "end_ms": 2500, "end_tolerance_ms": 200, "min_span_ms": 100}
        crop = {"left": 0.25, "top": 0.25, "width": 0.5, "height": 0.5, "min_side": 0.01, "edge_tolerance": 1e-6}
        k = {"left": 0.25, "top": 0.25, "width": 0.5, "height": 0.5}
        if OLD_IMAGE:
            test("parity: H.264 MP4 (remux)", parity("base", m + "base.mp4", "video/mp4"))
            test("parity: rotated MOV with metadata", parity("meta", m + "meta.mov", "video/quicktime"))
            test("parity: two audio streams", parity("two", m + "two_audio.mp4", "video/mp4"))
            test("parity: HLG (transcode)", parity("hlg", m + "hlg.mp4", "video/mp4"))
            test("parity: AVI (transcode)", parity("avi", m + "old.avi", "video/x-msvideo"))
            test("parity: WMV (transcode)", parity("wmv", m + "old.wmv", "video/x-ms-wmv"))
            test("parity: broken audio (dropped)", parity("noisy", m + "noisy.mp4", "video/mp4"))
            test("parity: long 1080p", parity("long", m + "long1080.mp4", "video/mp4"))
            test("parity: trim", parity("trim", m + "base.mp4", "video/mp4", edits={"trim": trim},
                                        old_kw={"trim": {"start_ms": 1000, "end_ms": 2500}}))
            test("parity: post crop", parity("crop", m + "base.mp4", "video/mp4", edits={"crop": crop}, old_kw={"crop": k}))
            test("parity: story (overlay, crop, trim, cover)", parity(
                "story", m + "rot90.mov", "video/quicktime", story=True,
                edits={"overlay": overlay, "crop": crop, "trim": trim, "cover_ms": 700},
                old_kw={"overlay": m + "overlay916.png", "story_crop": k, "trim": {"start_ms": 1000, "end_ms": 2500}, "cover_time_ms": 700}))
            test("parity: PNG with alpha (lossless)", parity("alpha", m + "alpha.png", "image/png"))
            test("parity: CMYK JPEG", parity("cmyk", m + "cmyk.jpg", "image/jpeg"))
            test("parity: EXIF orientation 6", parity("orient", m + "orient6.jpg", "image/jpeg"))
            test("parity: HEIC (from its clean JPEG)", parity("heic", m + "photo.heic", "image/heic", heic=True))
            test("parity: animated GIF", parity("gif", m + "anim.gif", "image/gif"))
            test("parity: animated WebP (NSFW frames are new)", parity("webp", "/data/out/gif-new/optimal.webp", "image/webp", expect_nsfw_diff=True))
        else:
            print("parity skipped: set OLD_IMAGE to an image with /v1/media/check and /v1/media/process")
        test("animated WebP: NSFW frames over its length", t_animated_webp_nsfw)
        test("checks: each violation, all of them listed", t_rejections)
        test("a step past its time limit: timeout, then the next call works", t_timeout)
        test("every worker busy: 503", t_busy)
        test("the whole call past its limit: 504, nothing left", t_call_timeout)
        test("trim of the whole video: no trim, cover at the end", t_trim_keeps_all)
        test("optional and required outputs", t_optional_failure)
        test("bad requests: 400", t_bad_requests)
        test("S3 (MinIO): signed GET and PUT, signed Content-Type", t_s3)
        test("S3 (MinIO): bad signature, expired, missing, too large, failed upload", t_s3_errors)
        test("GCS (fake): V4 signed GET and PUT", t_gcs)
        test("the work folder is empty after all calls", t_work_dir_empty)
    finally:
        for name, _, _ in containers:
            logs = subprocess.run(["docker", "logs", name], capture_output=True, text=True)
            open(os.path.join(OUT, f"{name}.log"), "w").write(logs.stdout + logs.stderr)
            subprocess.run(["docker", "stop", name], stdout=subprocess.DEVNULL)
    print(f"\n{len(PASS)} passed, {len(FAIL)} failed; outputs in {OUT}")
    sys.exit(1 if FAIL else 0)


main()

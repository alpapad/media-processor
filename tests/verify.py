#!/usr/bin/env python3
"""Output check on the most difficult videos of a media folder.

1. Probes every video (through the server) and marks difficult properties: HDR (PQ, HLG), Dolby Vision, 10/12 bit,
   4:2:2 / 4:4:4, rotation, non-square pixels, odd sizes, high frame rate, several or surround audio tracks,
   no audio, audio that cannot be decoded, very short files, unusual codecs.
2. Chooses up to <max files> files so that each property has up to 2 files (smaller files first).
3. Runs transcode_mp4 (cap 1080), story_mp4 (crop and overlay), video_thumbnail, first_frame and remux_mp4.
4. Checks each output:
   - mp4 outputs: H.264, yuv420p, even size, bt709 tags, no rotation, AAC when the source has decodable audio,
     duration near the source, moov before mdat (faststart), full decode of video and audio;
   - transcode: short side <= cap and <= source, aspect ratio of the displayed source (rotation applied),
     SSIM (luma) against the source scaled to the same size (tonemapped like core when the source is HDR);
   - story: the canvas size; remux: same video codec as the source;
   - pictures: they open, and their aspect ratio is the displayed source's (rotation applied).
5. Makes a contact sheet for each file: 4 source frames (top) and the same 4 transcode frames (bottom).

  [VERIFY_FILES=a.mp4,b/c.mov] python3 -I tests/verify.py <url> <media folder (= MMP_ROOT)> <out folder (in MMP_ROOT)> [max files] [max pixels]

FFmpeg CLI checks (SSIM, contact sheets) run in the mmp-cstack image (docker build --target cstack -t mmp-cstack .).
Writes <out>/verify-result.json (with the peak memory and CPU time of each op) and <out>/sheets/*.jpg. The outputs stay in <out> to look at; delete them after."""

import collections
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request

URL, MEDIA, OUT = sys.argv[1], os.path.abspath(sys.argv[2]), os.path.abspath(sys.argv[3])
MAX_FILES = int(sys.argv[4]) if len(sys.argv) > 4 else 25
MAX_PIXELS = int(sys.argv[5]) if len(sys.argv) > 5 else 3840 * 2160
CAP = 1080
os.makedirs(os.path.join(OUT, "sheets"), exist_ok=True)
manifest = json.load(open(os.path.join(MEDIA, "manifest.json")))
overlay = next((f"{MEDIA}/{f}" for f, m in sorted(manifest.items()) if m.get("kind") == "png-alpha"), None)
HDR_REF = ("zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,"
           "zscale=t=bt709:m=bt709:r=tv")


# The service has no default for the caller's settings: these are the values that the ops used before (core's
# CRF and preset of the time, all audio, no cap, a 320 thumbnail, WebP quality 75).
OP_SETTINGS = {
    "transcode_mp4": {"crf": 23, "preset": "veryfast", "include_audio": True, "max_short_side": 0},
    "story_mp4": {"crf": 23, "preset": "veryfast", "include_audio": True, "max_short_side": 0},
    "video_thumbnail": {"width": 320},
    "image_webp": {"quality": 75},
    "animated_webp": {"width": 0, "quality": 75},
    "thumbnail": {"save": "", "import_srgb": False},
}


def with_settings(body):
    """Adds the required settings that an op does not give."""
    body = dict(body)
    body["ops"] = [{**OP_SETTINGS.get(o["op"], {}), **o} for o in body.get("ops", [])]
    return body


def post(body):
    data = json.dumps(with_settings(body)).encode()
    req = urllib.request.Request(URL + "/v1/process", data, {"content-type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=1900) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        try:
            return json.load(e)
        except ValueError:
            return {"ok": False, "error": f"HTTP {e.code}"}


def op1(path, op):
    d = post({"input": path, "ops": [op]})
    r = (d.get("results") or [{}])[0]
    return r if r else {"ok": False, "error": d.get("error")}


def ffmpeg(args):
    cmd = ["docker", "run", "--rm", "--user", f"{os.getuid()}:{os.getgid()}", "-v", f"{MEDIA}:{MEDIA}:ro",
           "-v", f"{OUT}:{OUT}", "mmp-cstack", "/opt/static/bin/ffmpeg", "-hide_banner", "-nostdin", *args]
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=1800)
    return p.returncode, p.stderr


def sar(v):
    try:
        n, d = (int(x) for x in (v.get("sar") or "1:1").split(":"))
        return n / d if n > 0 and d > 0 else 1.0
    except ValueError:
        return 1.0


def disp(v):
    """Displayed width and height: rotation applied (probe's display_width/height) and non-square pixels."""
    w, h = v.get("display_width") or v.get("width") or 0, v.get("display_height") or v.get("height") or 0
    s = sar(v)
    if v.get("rotation") and v["rotation"] % 180 == 90:
        return w, round(h * s)  # the stored width is now the height
    return round(w * s), h


def traits(p, name):
    v = p.get("video") or {}
    t = []
    pf = v.get("pix_fmt") or ""
    if v.get("color_transfer") == "smpte2084":
        t.append("hdr-pq")
    if v.get("color_transfer") == "arib-std-b67":
        t.append("hdr-hlg")
    if "DV" in name.split("/")[-1] or "dolby" in name.lower() or v.get("color_space") in ("ipt-c2", "ictcp"):
        t.append("dolby-vision")
    if re.search(r"p1[0-6]", pf):
        t.append("12bit" if "12" in pf else "10bit")
    if "422" in pf or "444" in pf or pf.startswith("gbr"):
        t.append("chroma-422-444")
    if v.get("rotation"):
        t.append("rotated")
    w, h = v.get("width") or 0, v.get("height") or 0
    if abs(sar(v) - 1) > 0.01:
        t.append("non-square-pixels")
    if w % 2 or h % 2:
        t.append("odd-size")
    if (v.get("fps") or 0) > 50:
        t.append("high-fps")
    a = p.get("audio_streams", [])
    if len(a) > 1:
        t.append("several-audio")
    if any((x.get("channels") or 0) > 2 for x in a):
        t.append("surround")
    if not a:
        t.append("no-audio")
    if a and not any(x.get("decodable") for x in a):
        t.append("audio-not-decodable")
    if (p.get("duration_seconds") or 0) < 1 or (v.get("nb_frames") or 99) < 5:
        t.append("very-short")
    if v.get("codec") not in ("h264", "hevc"):
        t.append("codec-" + str(v.get("codec")))
    return t


def moov_first(path):
    with open(path, "rb") as f:
        off, size = 0, os.path.getsize(path)
        while off + 8 <= size:
            f.seek(off)
            hdr = f.read(16)
            n, kind = int.from_bytes(hdr[:4], "big"), hdr[4:8]
            if n == 1:
                n = int.from_bytes(hdr[8:16], "big")
            if kind in (b"moov", b"mdat"):
                return kind == b"moov"
            if n < 8:
                return False
            off += n
    return False


# 1. probe all videos
probes = {}
for name, m in sorted(manifest.items()):
    if m["type"] != "video":
        continue
    r = op1(f"{MEDIA}/{name}", {"op": "probe"})
    p = r.get("result") or {}
    v = p.get("video") or {}
    if r.get("ok") and v.get("decodable") and (v.get("width") or 0) * (v.get("height") or 0) <= MAX_PIXELS:
        probes[name] = p

# 2. choose files: up to 2 per property, smaller files first
by_trait = collections.defaultdict(list)
for name, p in probes.items():
    for t in traits(p, name):
        by_trait[t].append(name)
# VERIFY_FILES: comma-separated files (relative to the media folder) that are always checked, first.
chosen = [f for f in os.environ.get("VERIFY_FILES", "").split(",") if f in probes]
PRIORITY = ["dolby-vision", "hdr-pq", "hdr-hlg", "rotated", "non-square-pixels", "odd-size", "12bit",
            "chroma-422-444", "10bit", "several-audio", "surround", "audio-not-decodable", "high-fps", "very-short"]
order = PRIORITY + sorted((t for t in by_trait if t not in PRIORITY), key=lambda t: len(by_trait[t]))
for t in [t for t in order if t in by_trait]:  # what phones and cameras make first, then unusual codecs
    for name in sorted(by_trait[t], key=lambda n: manifest[n]["bytes"])[:2]:
        if name not in chosen and len(chosen) < MAX_FILES + len([f for f in os.environ.get("VERIFY_FILES", "").split(",") if f]):
            chosen.append(name)
print(f"{len(probes)} decodable videos up to {MAX_PIXELS} pixels; {len(chosen)} chosen")
print("properties (files with it):", {t: len(v) for t, v in sorted(by_trait.items())})

# 3 and 4. run and check
report = []
for i, name in enumerate(chosen):
    src = f"{MEDIA}/{name}"
    p = probes[name]
    v = p["video"]
    tr = traits(p, name)
    audio = next((a["index"] for a in p.get("audio_streams", []) if a.get("decodable")), None)
    secs = p.get("duration_seconds") or 0
    dw, dh = disp(v)
    hdr = v.get("color_transfer") in ("smpte2084", "arib-std-b67")
    base = f"{OUT}/{i:02d}"
    checks = []

    def check(op, what, ok, detail=""):
        checks.append({"op": op, "check": what, "ok": bool(ok), "detail": str(detail)})

    def mp4_checks(op, r):
        info = (r.get("result") or {}).get("output_info") or {}
        out = (r.get("result") or {}).get("output")
        oprobe = (op1(out, {"op": "probe"}).get("result") or {}) if out else {}
        ov = oprobe.get("video") or {}
        if op != "remux":
            check(op, "h264", info.get("video_codec") == "h264", info.get("video_codec"))
            check(op, "yuv420p", info.get("pix_fmt") == "yuv420p", info.get("pix_fmt"))
            check(op, "even size", (info.get("width") or 1) % 2 == 0 and (info.get("height") or 1) % 2 == 0,
                  f"{info.get('width')}x{info.get('height')}")
            check(op, "bt709 tags", ov.get("color_transfer") == "bt709" and ov.get("color_primaries") == "bt709"
                  and ov.get("color_space") == "bt709",
                  f"{ov.get('color_primaries')}/{ov.get('color_transfer')}/{ov.get('color_space')}")
            check(op, "no rotation", not ov.get("rotation"), ov.get("rotation"))
        want_audio = audio is not None
        check(op, "audio" if want_audio else "no audio", (info.get("audio_codec") == "aac") == want_audio
              if op != "remux" else (info.get("audio_codec") is not None) == want_audio, info.get("audio_codec"))
        od = info.get("duration_seconds") or 0
        if 0 < secs < 86400:  # raw streams have no duration, some headers a wrong one: nothing to compare
            check(op, "duration", abs(od - secs) <= max(0.25, 0.02 * secs), f"{od:.2f} vs {secs:.2f}")
        else:
            check(op, "duration > 0", od > 0, f"{od:.2f} (source duration unknown)")
        check(op, "faststart", out and moov_first(out))
        dv = op1(out, {"op": "decodes", "stream": "0:v:0"}) if out else {}
        check(op, "full decode video", dv.get("ok") and (dv.get("result") or {}).get("decodes", True),
              (dv.get("error") or json.dumps(dv.get("result")))[:150])
        if want_audio:
            da = op1(out, {"op": "decodes", "stream": "0:a:0"})
            check(op, "full decode audio", da.get("ok") and (da.get("result") or {}).get("decodes", True),
                  (da.get("error") or json.dumps(da.get("result")))[:150])
        return info

    ops = {}
    r = op1(src, {"op": "transcode_mp4", "output": f"{base}-transcode.mp4", "audio_stream": audio,
                  "max_short_side": CAP})
    ops["transcode"] = r
    check("transcode", "runs", r.get("ok"), r.get("error", "")[:200])
    ssim = None
    if r.get("ok"):
        info = mp4_checks("transcode", r)
        ow, oh = info.get("width") or 0, info.get("height") or 0
        osar = sar((op1(f"{base}-transcode.mp4", {"op": "probe"}).get("result") or {}).get("video") or {})
        check("transcode", "square pixels", abs(osar - 1) < 0.01, f"sar {osar:.3f}")
        check("transcode", f"short side <= {CAP} and <= source", min(ow, oh) <= min(CAP, min(dw, dh)) + 1,
              f"{ow}x{oh} from {dw}x{dh}")
        check("transcode", "aspect ratio", oh and abs(ow * osar / oh - dw / dh) / (dw / dh) < 0.02,
              f"{ow}x{oh} sar {osar:.3f} = {ow * osar / max(oh, 1):.3f}, source {dw / dh:.3f}")
        ref = (HDR_REF + "," if hdr else "") + f"scale={ow}:{oh},format=yuv420p,setsar=1"
        code, err = ffmpeg(["-t", "10", "-i", src, "-t", "10", "-i", f"{base}-transcode.mp4", "-lavfi",
                            f"[0:v]{ref}[r];[1:v]format=yuv420p,setsar=1[o];[o][r]ssim", "-f", "null", "-"])
        mm = re.search(r"SSIM Y:([0-9.]+)", err)
        ssim = float(mm.group(1)) if mm else None
        check("transcode", "SSIM Y >= 0.90", ssim is not None and ssim >= 0.90,
              ssim if ssim is not None else err.strip().splitlines()[-1:])

    story = {"op": "story_mp4", "output": f"{base}-story.mp4", "audio_stream": audio,
             "crop": {"left": 0.1, "top": 0.1, "width": 0.8, "height": 0.8}}
    if overlay:
        story["overlay"] = overlay
    r = op1(src, story)
    ops["story"] = r
    check("story", "runs", r.get("ok"), r.get("error", "")[:200])
    if r.get("ok"):
        info = mp4_checks("story", r)
        canvas = (r.get("result") or {}).get("canvas", "")
        check("story", "canvas size", canvas == f"{info.get('width')}:{info.get('height')}",
              f"{canvas} vs {info.get('width')}x{info.get('height')}")

    for op, body in (("video_thumbnail", {"op": "video_thumbnail", "output": f"{base}-thumb.png"}),
                     ("first_frame", {"op": "first_frame", "output": f"{base}-first.png"})):
        r = op1(src, body)
        ops[op] = r
        check(op, "runs", r.get("ok"), r.get("error", "")[:200])
        if r.get("ok"):
            h = op1(body["output"], {"op": "vips_header"})
            hw, hh = (h.get("result") or {}).get("width") or 0, (h.get("result") or {}).get("height") or 0
            check(op, "opens", h.get("ok"), h.get("error", "")[:150])
            check(op, "aspect ratio", hh and abs(hw / hh - dw / dh) / (dw / dh) < 0.03,
                  f"{hw}x{hh} = {hw / max(hh, 1):.3f}, source {dw / dh:.3f}")

    r = op1(src, {"op": "remux_mp4", "output": f"{base}-remux.mp4", "audio_stream": audio, "reencode_audio": True})
    ops["remux"] = r
    if r.get("ok"):
        info = mp4_checks("remux", r)
        check("remux", "same video codec", info.get("video_codec") == v.get("codec"),
              f"{info.get('video_codec')} vs {v.get('codec')}")
    else:
        check("remux", "runs (only for codecs MP4 can hold)", v.get("codec") not in ("h264", "hevc", "av1"),
              r.get("error", "")[:200])

    # 5. contact sheet: source (top, tonemapped like core when HDR) and transcode (bottom) at 10/35/60/85 %
    sheet = None
    def sheet_inputs(times):
        ins = []
        for t in times:
            ins += ["-ss", f"{t:.3f}", "-i", src]
        for t in times:
            ins += ["-ss", f"{t:.3f}", "-i", f"{base}-transcode.mp4"]
        return ins

    if ops["transcode"].get("ok") and secs > 0:
        flt = []
        ins = sheet_inputs([secs * f for f in (0.1, 0.35, 0.6, 0.85)])
        box = "scale=480:270:force_original_aspect_ratio=decrease,pad=480:270:-1:-1,setsar=1,format=yuv420p"
        for k in range(8):
            pre = (HDR_REF + ",") if hdr and k < 4 else ""
            flt.append(f"[{k}:v]trim=end_frame=1,{pre}{box}[f{k}]")
        layout = "|".join(f"{(k % 4) * 480}_{(k // 4) * 270}" for k in range(8))
        flt.append("".join(f"[f{k}]" for k in range(8)) + f"xstack=inputs=8:layout={layout}")
        sheet = f"{OUT}/sheets/{i:02d}.jpg"
        code, err = ffmpeg([*ins, "-filter_complex", ";".join(flt), "-frames:v", "1", "-update", "1", "-y", sheet])
        if code:  # files with very few frames (one frame in 1 s): a seek finds no frame; use the first frame
            code, err = ffmpeg([*sheet_inputs([0, 0, 0, 0]), "-filter_complex", ";".join(flt), "-frames:v", "1",
                                "-update", "1", "-y", sheet])
        if code:
            sheet = None
            check("sheet", "contact sheet", False, err.strip().splitlines()[-1:])

    bad = [c for c in checks if not c["ok"]]
    report.append({"n": i, "file": name, "traits": tr, "codec": v.get("codec"), "pix_fmt": v.get("pix_fmt"),
                   "size": f"{v.get('width')}x{v.get('height')}", "display": f"{dw}x{dh}",
                   "transfer": v.get("color_transfer"), "rotation": v.get("rotation"), "secs": secs, "ssim": ssim,
                   "sheet": sheet, "checks": checks, "mem": {k: o.get("mem") for k, o in ops.items()}})
    print(f"\n[{i:02d}] {name}\n     {v.get('codec')} {v.get('pix_fmt')} {v.get('width')}x{v.get('height')} "
          f"-> shown {dw}x{dh}, {v.get('color_transfer')}, rot {v.get('rotation')}, {secs:.1f} s; {', '.join(tr)}")
    print(f"     {len(checks) - len(bad)}/{len(checks)} checks ok" + (f", SSIM Y {ssim:.3f}" if ssim else ""))
    for c in bad:
        print(f"     FAIL {c['op']}: {c['check']}: {c['detail']}")
    sys.stdout.flush()

json.dump(report, open(os.path.join(OUT, "verify-result.json"), "w"), indent=1)
fails = collections.Counter((c["op"], c["check"]) for r in report for c in r["checks"] if not c["ok"])
print(f"\n{len(report)} files, {sum(len(r['checks']) for r in report)} checks, "
      f"{sum(fails.values())} failed")
for (op, what), n in fails.most_common():
    print(f"  {n:3} {op}: {what}")

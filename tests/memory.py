#!/usr/bin/env python3
"""Memory test: each op on each file of a media folder, one op per request, so each peak belongs to one op.
The worker gives the peak RSS of each op (VmHWM, reset before the op through /proc/self/clear_refs).
A sampler also adds up the RSS of the server and all its workers every 0.2 s (the memory of the whole service).

  python3 -I tests/memory.py <url> <media folder (= MMP_ROOT, with manifest.json)> <parallel> <server pid>

Writes <media>/memory-result.json. Outputs are deleted after each request."""

import collections
import concurrent.futures as cf
import json
import os
import sys
import threading
import time
import urllib.error
import urllib.request

URL, MEDIA, PAR, SERVER_PID = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
OUT = os.path.join(MEDIA, "out")
os.makedirs(OUT, exist_ok=True)
manifest = json.load(open(os.path.join(MEDIA, "manifest.json")))
overlays = sorted(f for f, m in manifest.items() if m.get("kind") == "png-alpha")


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
    while True:
        req = urllib.request.Request(URL + "/v1/process", data, {"content-type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=1900) as r:
                return r.status, json.load(r)
        except urllib.error.HTTPError as e:
            if e.code == 503:
                time.sleep(0.2)
                continue
            try:
                return e.code, json.load(e)
            except ValueError:
                return e.code, {}


def ops_for(name, n, audio):
    out = lambda ext: f"{OUT}/m{n}.{ext}"
    m = manifest[name]
    if m["type"] == "video":
        return [
            ("probe", {"op": "probe"}),
            ("decodes", {"op": "decodes", "stream": "0:v:0"}),
            ("transcode 1080", {"op": "transcode_mp4", "output": out("mp4"), "audio_stream": audio, "max_short_side": 1080}),
            ("transcode full", {"op": "transcode_mp4", "output": out("mp4"), "audio_stream": audio, "max_short_side": 0}),
            ("story", {"op": "story_mp4", "output": out("mp4"), "audio_stream": audio,
                       **({"overlay": f"{MEDIA}/{overlays[0]}"} if overlays else {})}),
            ("remux", {"op": "remux_mp4", "output": out("mp4"), "audio_stream": audio, "reencode_audio": True}),
            ("video_thumbnail", {"op": "video_thumbnail", "output": out("png")}),
            ("first_frame", {"op": "first_frame", "output": out("png")}),
        ]
    if m["type"] == "audio":
        return [("probe", {"op": "probe"}), ("decodes audio", {"op": "decodes", "stream": "0:a:0"})]
    ops = [
        ("vips_header", {"op": "vips_header"}),
        ("thumbnail 1080", {"op": "thumbnail", "output": out("webp"), "width": 1080, "save": "Q=80,strip"}),
        ("magick_normalize 2048", {"op": "magick_normalize", "output": out("jpg"), "cap": 2048}),
        ("image_webp", {"op": "image_webp", "output": out("webp")}),
    ]
    if m.get("kind") in ("gif-anim", "webp-anim"):
        ops.append(("animated_webp", {"op": "animated_webp", "output": out("webp"), "width": 320}))
    return ops


def tree_rss_kb():
    total = 0
    pids = [SERVER_PID]
    try:
        pids += [int(p) for p in open(f"/proc/{SERVER_PID}/task/{SERVER_PID}/children").read().split()]
    except OSError:
        pass
    for pid in pids:
        try:
            for line in open(f"/proc/{pid}/status"):
                if line.startswith("VmRSS:"):
                    total += int(line.split()[1])
        except OSError:
            pass
    return total


samples = []
stop = False


def sampler():
    while not stop:
        samples.append((time.time(), tree_rss_kb()))
        time.sleep(0.2)


lock = threading.Lock()
rows = []
counter = iter(range(10**9))


def one_file(name):
    m = manifest[name]
    info = {}
    audio = None
    if m["type"] == "video":
        _, d = post({"input": f"{MEDIA}/{name}", "ops": [{"op": "probe"}]})
        r = (d.get("results") or [{}])[0]
        p = r.get("result") or {}
        v = p.get("video") or {}
        info = {"codec": v.get("codec"), "w": v.get("width"), "h": v.get("height"), "pix_fmt": v.get("pix_fmt"),
                "secs": p.get("duration_seconds")}
        audio = next((a["index"] for a in p.get("audio_streams", []) if a.get("decodable")), None)
    elif m["type"] == "audio":
        _, d = post({"input": f"{MEDIA}/{name}", "ops": [{"op": "probe"}]})
        p = ((d.get("results") or [{}])[0].get("result")) or {}
        info = {"codec": (p.get("audio_streams") or [{}])[0].get("codec"), "secs": p.get("duration_seconds")}
    else:
        _, d = post({"input": f"{MEDIA}/{name}", "ops": [{"op": "vips_header"}]})
        p = ((d.get("results") or [{}])[0].get("result")) or {}
        info = {"codec": m.get("kind"), "w": p.get("width"), "h": p.get("height")}
    for label, op in ops_for(name, next(counter), audio):
        t = time.time()
        code, d = post({"input": f"{MEDIA}/{name}", "ops": [op]})
        r = (d.get("results") or [{}])[0]
        if (r.get("result") or {}).get("output"):
            try:
                os.remove(r["result"]["output"])
            except OSError:
                pass
        mem = r.get("mem") or {}
        with lock:
            rows.append({"file": name, "bytes": m["bytes"], "type": m["type"], **info, "op": label, "code": code,
                         "ok": r.get("ok"), "error": (r.get("error") or d.get("error") or "")[:200],
                         "secs_wall": round(time.time() - t, 2), "ms": r.get("ms"),
                         "before_kb": mem.get("rss_before_kb"), "peak_kb": mem.get("peak_rss_kb"),
                         "after_kb": mem.get("rss_after_kb"), "cpu_ms": mem.get("cpu_ms"), "worker": (d.get("worker") or {}).get("pid")})
            if len(rows) % 200 == 0:
                print(f"  {len(rows)} ops", file=sys.stderr, flush=True)


start = time.time()
threading.Thread(target=sampler, daemon=True).start()
files = sorted(manifest, key=lambda f: -manifest[f]["bytes"])  # big files first, so the long jobs overlap
with cf.ThreadPoolExecutor(PAR) as ex:
    list(ex.map(one_file, files))
stop = True
json.dump({"rows": rows, "tree_samples": samples}, open(os.path.join(MEDIA, "memory-result.json"), "w"))

MB = lambda kb: kb / 1024
print(f"\n{len(rows)} ops on {len(files)} files in {time.time() - start:.0f} s, {PAR} at a time; "
      f"HTTP {dict(collections.Counter(r['code'] for r in rows))}")


def pct(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * len(xs)))]


def mean(xs):
    xs = [x for x in xs if x is not None]
    return sum(xs) / len(xs) if xs else 0


print("\ninputs: n, mean / median of file size (MB), width, height, duration (s)")
per_file = {r["file"]: r for r in rows}
for t in ("video", "image", "audio"):
    fs = [r for r in per_file.values() if r["type"] == t and (r.get("w") or t == "audio")]
    if not fs:
        continue
    col = lambda k: [f[k] for f in fs if f.get(k) is not None]
    line = f"  {t:6} {len(fs):4}  size {mean(col('bytes')) / 1e6:6.1f} / {pct(col('bytes'), .5) / 1e6:5.1f}"
    if col("w") and col("h"):
        line += (f"  w {mean(col('w')):5.0f} / {pct(col('w'), .5):5}"
                 f"  h {mean(col('h')):5.0f} / {pct(col('h'), .5):5}")
    if t != "image" and col("secs"):
        line += f"  duration {mean(col('secs')):5.1f} / {pct(col('secs'), .5):5.1f}"
    print(line)

print("\ncost of one op (ok ops only): mean wall s, mean CPU s, CPU s per second of video, x realtime (wall)")
for op in sorted(set(r["op"] for r in rows)):
    rs = [r for r in rows if r["op"] == op and r["ok"] and r["ms"] is not None]
    if not rs:
        continue
    vid = [r for r in rs if r.get("secs") and r["secs"] > 0.5 and r["ms"] > 0]
    cps = sum(r["cpu_ms"] or 0 for r in vid) / 1000 / sum(r["secs"] for r in vid) if vid else None
    rt = sum(r["secs"] for r in vid) / (sum(r["ms"] for r in vid) / 1000) if vid else None
    print(f"  {op:22} {len(rs):4}  {mean([r['ms'] for r in rs]) / 1000:7.2f}  {mean([r['cpu_ms'] for r in rs]) / 1000:7.2f}"
          + (f"  {cps:6.2f}  {rt:6.1f}x" if vid else ""))

print("\npeak RSS of one op (MB): n ok, p50, p95, max | max growth over the RSS before the op | file of the max")
by_op = collections.defaultdict(list)
for r in rows:
    if r["peak_kb"]:
        by_op[r["op"]].append(r)
for op, rs in sorted(by_op.items()):
    peaks = [r["peak_kb"] for r in rs]
    top = max(rs, key=lambda r: r["peak_kb"])
    grow = max(r["peak_kb"] - (r["before_kb"] or 0) for r in rs)
    print(f"  {op:22} {sum(1 for r in rs if r['ok']):4} {MB(pct(peaks, .5)):7.0f} {MB(pct(peaks, .95)):7.0f} "
          f"{MB(max(peaks)):7.0f} | {MB(grow):6.0f} | {top['file']} ({top.get('codec')} {top.get('w')}x{top.get('h')})")

print("\npeak RSS by video size, transcode full / transcode 1080 / story / first_frame (max MB)")
buckets = [(0, 0.5e6, "<= 720p"), (0.5e6, 2.2e6, "1080p"), (2.2e6, 9e6, "4K"), (9e6, 1e12, "8K")]
for lo, hi, name in buckets:
    line = []
    for op in ("transcode full", "transcode 1080", "story", "first_frame"):
        ps = [r["peak_kb"] for r in rows if r["op"] == op and r["peak_kb"] and r.get("w") and r.get("h")
              and lo < r["w"] * r["h"] <= hi]
        line.append(f"{MB(max(ps)):6.0f}" if ps else "     -")
    print(f"  {name:8} " + " / ".join(line))

print("\n15 highest op peaks")
for r in sorted((r for r in rows if r["peak_kb"]), key=lambda r: -r["peak_kb"])[:15]:
    print(f"  {MB(r['peak_kb']):6.0f} MB {r['op']:22} {r['file']} {r.get('codec')} {r.get('w')}x{r.get('h')} "
          f"{r.get('pix_fmt') or ''} {r['secs_wall']} s {'ok' if r['ok'] else 'FAIL ' + r['error'][:80]}")

lost = [r for r in rows if r["code"] != 200]
print(f"\nrequests that were not HTTP 200: {len(lost)}")
for r in lost[:15]:
    print(f"  {r['code']} {r['op']} {r['file']} {r['error'][:150]}")
if samples:
    peak_t, peak = max(samples, key=lambda s: s[1])
    print(f"\nwhole service (server + {PAR} busy workers) RSS: max {MB(peak):.0f} MB, "
          f"at the end {MB(samples[-1][1]):.0f} MB")

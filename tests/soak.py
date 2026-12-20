#!/usr/bin/env python3
"""Soak test: random ops on random media (tests/random-media.sh) through the HTTP server, many at a time.
Records each worker's RSS, threads and open files after every job, and samples the server process, to find leaks.

  python3 tests/soak.py <url> <media folder (= MMP_ROOT)> <jobs> <parallel> [seed] [server pid]

Run the server with MMP_WORKER_MAX_JOBS=0 MMP_WORKER_MAX_RSS_MB=0 to see raw growth (no recycling)."""

import collections
import concurrent.futures as cf
import json
import os
import random
import re
import sys
import threading
import time
import urllib.error
import urllib.request

URL, MEDIA, JOBS, PAR = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
SEED = int(sys.argv[5]) if len(sys.argv) > 5 else 1
SERVER_PID = int(sys.argv[6]) if len(sys.argv) > 6 else None
OUT = os.path.join(MEDIA, "out")
os.makedirs(OUT, exist_ok=True)
manifest = json.load(open(os.path.join(MEDIA, "manifest.json")))
files = sorted(manifest)
overlays = [f for f in files if manifest[f].get("kind") == "png-alpha" and "damaged" not in manifest[f]]
lock = threading.Lock()
probes = {}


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
    for _ in range(200):
        req = urllib.request.Request(URL + "/v1/process", data, {"content-type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=1900) as r:
                return r.status, json.load(r)
        except urllib.error.HTTPError as e:
            if e.code == 503:
                time.sleep(0.1)
                continue
            return e.code, json.load(e)
    return 503, {}


def audio_index(name):
    if name not in probes:
        _, d = post({"input": f"{MEDIA}/{name}", "ops": [{"op": "probe"}]})
        res = (d.get("results") or [{}])[0]
        probes[name] = res.get("result") if res.get("ok") else None
    p = probes[name]
    if not p:
        return None
    for a in p.get("audio_streams", []):
        if a.get("decodable"):
            return a["index"]
    return None


def ops_for(rnd, name, n):
    m = manifest[name]
    out = lambda ext: f"{OUT}/{n}-{len(chosen)}.{ext}"
    chosen = []
    if m["type"] == "video":
        a = audio_index(name)
        menu = ["probe", "transcode", "transcode", "remux", "story", "thumb", "first", "decodes"]
        for _ in range(rnd.randint(1, 3)):
            k = rnd.choice(menu)
            if k == "probe":
                chosen.append({"op": "probe"})
            elif k == "transcode":
                chosen.append({"op": "transcode_mp4", "output": out("mp4"), "audio_stream": a,
                               "crf": rnd.randint(20, 32), "preset": rnd.choice(["ultrafast", "veryfast"]),
                               "max_short_side": rnd.choice([0, 480, 720, 1080])})
            elif k == "remux":
                chosen.append({"op": "remux_mp4", "output": out("mp4"), "audio_stream": a,
                               "reencode_audio": rnd.random() < 0.5})
            elif k == "story":
                op = {"op": "story_mp4", "output": out("mp4"), "audio_stream": a, "preset": "ultrafast",
                      "max_short_side": rnd.choice([0, 540])}
                if overlays and rnd.random() < 0.6:
                    op["overlay"] = f"{MEDIA}/{rnd.choice(overlays)}"
                if rnd.random() < 0.4:
                    l, t = rnd.uniform(0, 0.3), rnd.uniform(0, 0.3)
                    op["crop"] = {"left": l, "top": t, "width": rnd.uniform(0.3, 1 - l), "height": rnd.uniform(0.3, 1 - t)}
                chosen.append(op)
            elif k == "thumb":
                chosen.append({"op": "video_thumbnail", "output": out("png"), "cover_time_ms": rnd.randint(0, 5000)})
            elif k == "first":
                chosen.append({"op": "first_frame", "output": out("png")})
            else:
                chosen.append({"op": "decodes", "stream": rnd.choice(["0:v:0", "0:a:0"])})
    elif m["type"] == "audio":
        for _ in range(rnd.randint(1, 2)):
            chosen.append(rnd.choice([{"op": "probe"}, {"op": "decodes", "stream": "0:a:0"}]))
    else:
        anim = m.get("kind") in ("gif-anim", "webp-anim")
        menu = ["header", "thumb", "thumb", "magick", "webp"] + (["anim"] * 2 if anim else [])
        for _ in range(rnd.randint(1, 3)):
            k = rnd.choice(menu)
            if k == "header":
                chosen.append({"op": "vips_header"})
            elif k == "thumb":
                chosen.append({"op": "thumbnail", "output": out(rnd.choice(["jpg", "webp", "png"])),
                               "width": rnd.randint(1, 2000), "save": rnd.choice(["", "Q=80,strip"]),
                               "import_srgb": rnd.random() < 0.3})
            elif k == "magick":
                chosen.append({"op": "magick_normalize", "output": out(rnd.choice(["jpg", "png"])),
                               "cap": rnd.randint(16, 4096)})
            elif k == "webp":
                chosen.append({"op": "image_webp", "output": out("webp")})
            else:
                chosen.append({"op": "animated_webp", "output": out("webp"), "width": rnd.choice([0, 160, 320]),
                               "quality": rnd.randint(30, 90)})
    return chosen


def output_problems(op, info):
    """Structure of a transcode_mp4 / story_mp4 output (output_info from the worker)."""
    p = []
    if info.get("error"):
        return [f"{op['op']}: output does not open: {info['error'][:100]}"]
    if info.get("video_codec") != "h264":
        p.append(f"{op['op']}: video codec {info.get('video_codec')}")
    if info.get("pix_fmt") != "yuv420p":
        p.append(f"{op['op']}: pix_fmt {info.get('pix_fmt')}")
    w, h = info.get("width") or 0, info.get("height") or 0
    if not w or not h or w % 2 or h % 2:
        p.append(f"{op['op']}: size {w}x{h}")
    if info.get("color_transfer") != "bt709":
        p.append(f"{op['op']}: transfer {info.get('color_transfer')}")
    if (info.get("audio_codec") == "aac") != (op.get("audio_stream") is not None):
        p.append(f"{op['op']}: audio {info.get('audio_codec')} (audio_stream {op.get('audio_stream')})")
    cap = op.get("max_short_side") or 0
    if op["op"] == "transcode_mp4" and cap and min(w, h) > cap:
        p.append(f"{op['op']}: short side {min(w, h)} > cap {cap}")
    if not (info.get("duration_seconds") or 0) > 0:
        p.append(f"{op['op']}: duration {info.get('duration_seconds')}")
    return p


def proc(pid):
    try:
        st = open(f"/proc/{pid}/status").read()
        f = {l.split(":")[0]: l.split()[1] for l in st.splitlines() if l.startswith(("VmRSS", "Threads"))}
        fds = len(os.listdir(f"/proc/{pid}/fd"))
        kids = [p for p in os.listdir("/proc") if p.isdigit()]
        zombies = 0
        for k in kids:
            try:
                s = open(f"/proc/{k}/stat").read().rsplit(")", 1)[1].split()
                if s[0] == "Z" and int(s[1]) == pid:
                    zombies += 1
            except OSError:
                pass
        return {"rss_kb": int(f["VmRSS"]), "threads": int(f["Threads"]), "fds": fds, "zombies": zombies}
    except OSError:
        return None


results = []
worker_series = collections.defaultdict(list)
server_samples = []
done = 0
stop = False


def sampler():
    while not stop and SERVER_PID:
        server_samples.append((time.time(), proc(SERVER_PID)))
        time.sleep(2)


def one(n):
    global done
    rnd = random.Random(SEED * 100000 + n)
    name = rnd.choice(files)
    ops = ops_for(rnd, name, n)
    t = time.time()
    code, d = post({"input": f"{MEDIA}/{name}", "ops": ops})
    secs = time.time() - t
    bad_out = []
    for op, r in zip(ops, d.get("results", [])):
        o = r.get("result") or {}
        info = o.get("output_info")
        if r.get("ok") and info and op["op"] in ("transcode_mp4", "story_mp4"):
            bad_out += output_problems(op, info)
        if o.get("output"):
            try:
                os.remove(o["output"])
            except OSError:
                pass
    w = d.get("worker") or {}
    with lock:
        done += 1
        results.append({"n": n, "file": name, "ops": [o["op"] for o in ops], "code": code, "ok": d.get("ok"),
                        "secs": secs, "errors": [(r["op"], r.get("error")) for r in d.get("results", []) if not r.get("ok") and not r.get("skipped")],
                        "error": d.get("error"), "bad_output": bad_out})
        if w.get("pid"):
            worker_series[w["pid"]].append((w["jobs"], w["rss_kb"], w["threads"], w["fds"]))
        if done % 100 == 0:
            print(f"  {done}/{JOBS} jobs", file=sys.stderr, flush=True)


start = time.time()
threading.Thread(target=sampler, daemon=True).start()
with cf.ThreadPoolExecutor(PAR) as ex:
    list(ex.map(one, range(JOBS)))
stop = True
elapsed = time.time() - start

codes = collections.Counter(r["code"] for r in results)
print(f"\n{JOBS} requests in {elapsed:.0f} s, {PAR} at a time; HTTP: {dict(codes)}")
print("requests with ok=false:", sum(1 for r in results if r["ok"] is False and r["code"] == 200))
bad = [r for r in results if r["code"] not in (200,)]
for r in bad[:20]:
    print("  ", r["code"], r["file"], manifest[r["file"]], r["ops"], (r["error"] or "")[:160])
errs = collections.Counter()
for r in results:
    for op, e in r["errors"]:
        dmg = "damaged" if "damaged" in manifest[r["file"]] else "clean"
        errs[(op, dmg, (e or "")[:110])] += 1
print("\nop errors (op, input, error): count")
for (op, dmg, e), c in errs.most_common(25):
    print(f"  {c:4} {op:16} {dmg:7} {e}")
clean_fail = [(r["file"], op, e) for r in results for op, e in r["errors"] if "damaged" not in manifest[r["file"]]]
print(f"\nerrors on clean (not damaged) files: {len(clean_fail)}")
for f, op, e in sorted(set((f, op, (e or "")[:140]) for f, op, e in clean_fail))[:30]:
    print("  ", f, manifest[f].get("container", manifest[f].get("kind")), manifest[f].get("vcodec", ""), op, "->", e)

outs = collections.Counter(p.split(":")[0] + ":" + re.sub(r"[0-9]+", "N", p.split(":", 1)[1])
                           for r in results for p in r["bad_output"])
print(f"\noutputs with a wrong structure: {sum(1 for r in results if r['bad_output'])} requests")
for k, c in outs.most_common(15):
    print(f"  {c:4} {k}")
for r in [r for r in results if r["bad_output"]][:10]:
    print("  ", r["file"], r["bad_output"][:3])

print("\nworkers: jobs, RSS (MB) after job 1 / 10 / 50 / 100 / 200 / last, max threads after a job, max fds")
for pid, s in sorted(worker_series.items()):
    s.sort()
    def at(j):
        c = [x for x in s if x[0] >= j]
        return f"{c[0][1] / 1024:.0f}" if c else "-"
    print(f"  pid {pid}: {s[-1][0]:4} jobs, RSS {at(1)} / {at(10)} / {at(50)} / {at(100)} / {at(200)} / "
          f"{s[-1][1] / 1024:.0f}, max RSS {max(x[1] for x in s) / 1024:.0f}, threads max {max(x[2] for x in s)}, "
          f"fds max {max(x[3] for x in s)}")
if server_samples:
    ok = [s for _, s in server_samples if s]
    print(f"\nserver: RSS {ok[0]['rss_kb'] / 1024:.1f} -> {ok[-1]['rss_kb'] / 1024:.1f} MB (max {max(s['rss_kb'] for s in ok) / 1024:.1f}), "
          f"threads {ok[0]['threads']} -> {ok[-1]['threads']}, fds {ok[0]['fds']} -> {ok[-1]['fds']} (max {max(s['fds'] for s in ok)}), "
          f"zombies max {max(s['zombies'] for s in ok)}")
json.dump({"results": results, "workers": worker_series}, open(os.path.join(MEDIA, "soak-result.json"), "w"))

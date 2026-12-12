#!/usr/bin/env python3
"""Throughput test: the same set of video conversions (transcode_mp4, short side capped at 1080, core's
upload path) at several worker counts. For each count it starts its own server, runs all jobs, and gives
jobs per hour, video minutes per hour, machine CPU use and the peak RSS of the whole service.

  python3 -I tests/throughput.py <binary> <media folder (= MMP_ROOT, with manifest.json)> <files> <levels>
    <files>  number of videos to use (chosen from 720p..4K, 5..120 s, decodable; spread over the sizes)
    <levels> worker counts and threads, e.g. 1x2,2x2,4x2,8x2,16x1

Writes <media>/throughput-result.json."""

import concurrent.futures as cf
import json
import os
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

BIN, MEDIA, NFILES, LEVELS = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
PORT = 18091
URL = f"http://127.0.0.1:{PORT}"
OUT = os.path.join(MEDIA, "out")
os.makedirs(OUT, exist_ok=True)
manifest = json.load(open(os.path.join(MEDIA, "manifest.json")))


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
                time.sleep(0.05)
                continue
            try:
                return e.code, json.load(e)
            except ValueError:
                return e.code, {}


def start_server(workers, threads):
    env = dict(os.environ, MMP_LISTEN=f"127.0.0.1:{PORT}", MMP_ROOT=MEDIA, MMP_MAX_WORKERS=str(workers),
               MMP_WORKER_THREADS=str(threads), MMP_WORKER_MAX_JOBS="0", MMP_WORKER_MAX_RSS_MB="0")
    p = subprocess.Popen([BIN, "serve"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try:
            urllib.request.urlopen(URL + "/health", timeout=1).read()
            return p
        except OSError:
            time.sleep(0.1)
    p.kill()
    raise SystemExit("server did not start")


def cpu_times():
    f = [int(x) for x in open("/proc/stat").readline().split()[1:]]
    idle = f[3] + f[4]
    return sum(f), idle


def tree_rss_kb(pid):
    pids = [pid]
    try:
        pids += [int(p) for p in open(f"/proc/{pid}/task/{pid}/children").read().split()]
    except OSError:
        pass
    total = 0
    for p in pids:
        try:
            total += next(int(l.split()[1]) for l in open(f"/proc/{p}/status") if l.startswith("VmRSS:"))
        except (OSError, StopIteration):
            pass
    return total


# Choose the videos once, with one server.
server = start_server(4, 2)
try:
    cands = []
    for name, m in sorted(manifest.items()):
        if m["type"] != "video":
            continue
        _, d = post({"input": f"{MEDIA}/{name}", "ops": [{"op": "probe"}]})
        p = ((d.get("results") or [{}])[0].get("result")) or {}
        v = p.get("video") or {}
        w, h, secs = v.get("width") or 0, v.get("height") or 0, p.get("duration_seconds") or 0
        # Dolby Vision profile 5 is left out: its CPU conversion is about 3.5 times slower, so a few files would
        # decide the result. Measure it on its own.
        p5 = (v.get("dolby_vision") or {}).get("profile") == 5
        if v.get("decodable") and not p5 and 720 <= min(w, h) <= 2160 and 5 <= secs <= 120:
            audio = next((a["index"] for a in p.get("audio_streams", []) if a.get("decodable")), None)
            cands.append({"file": name, "w": w, "h": h, "secs": secs, "codec": v.get("codec"), "audio": audio,
                          "bytes": m["bytes"]})
finally:
    server.kill()
    server.wait()
cands.sort(key=lambda c: (c["w"] * c["h"], c["file"]))
step = max(1, len(cands) / NFILES)
chosen = [cands[int(i * step)] for i in range(min(NFILES, len(cands)))]
print(f"{len(cands)} candidate videos, {len(chosen)} chosen: "
      f"{sum(1 for c in chosen if min(c['w'], c['h']) <= 1080)} up to 1080p, "
      f"{sum(1 for c in chosen if min(c['w'], c['h']) > 1080)} above; "
      f"{sum(c['secs'] for c in chosen) / 60:.1f} min of video, {sum(c['bytes'] for c in chosen) / 1e9:.2f} GB")
for c in chosen:
    print(f"  {c['codec']:6} {c['w']}x{c['h']} {c['secs']:6.1f} s {c['bytes'] / 1e6:6.1f} MB  {c['file']}")

results = []
for level in LEVELS.split(","):
    workers, threads = (int(x) for x in level.split("x"))
    server = start_server(workers, threads)
    peak = [0]
    stop = [False]

    def sampler():
        while not stop[0]:
            peak[0] = max(peak[0], tree_rss_kb(server.pid))
            time.sleep(0.2)

    def job(i):
        c = chosen[i]
        out = f"{OUT}/t{workers}-{i}.mp4"
        t = time.time()
        code, d = post({"input": f"{MEDIA}/{c['file']}", "ops": [{"op": "transcode_mp4", "output": out,
                        "audio_stream": c["audio"], "max_short_side": 1080}]})
        r = (d.get("results") or [{}])[0]
        try:
            os.remove(out)
        except OSError:
            pass
        return {"file": c["file"], "ok": code == 200 and r.get("ok"), "wall": time.time() - t,
                "cpu_ms": (r.get("mem") or {}).get("cpu_ms"), "error": r.get("error")}

    threading.Thread(target=sampler, daemon=True).start()
    total0, idle0 = cpu_times()
    t0 = time.time()
    with cf.ThreadPoolExecutor(workers) as ex:
        jobs = list(ex.map(job, range(len(chosen))))
    wall = time.time() - t0
    total1, idle1 = cpu_times()
    stop[0] = True
    server.kill()
    server.wait()
    ok = [j for j in jobs if j["ok"]]
    vsecs = sum(chosen[i]["secs"] for i, j in enumerate(jobs) if j["ok"])
    busy = 1 - (idle1 - idle0) / max(1, total1 - total0)
    row = {"workers": workers, "threads": threads, "jobs": len(jobs), "ok": len(ok), "wall_s": wall,
           "jobs_per_hour": len(ok) / wall * 3600, "video_min_per_hour": vsecs / wall * 60,
           "x_realtime": vsecs / wall, "cpu_busy": busy, "peak_rss_mb": peak[0] / 1024,
           "mean_job_s": sum(j["wall"] for j in ok) / max(1, len(ok)),
           "cpu_s_per_video_s": sum((j["cpu_ms"] or 0) for j in ok) / 1000 / max(1e-9, vsecs),
           "failed": [(j["file"], j["error"]) for j in jobs if not j["ok"]]}
    results.append(row)
    print(f"\n{workers} workers x {threads} threads: {len(ok)}/{len(jobs)} ok in {wall:.0f} s -> "
          f"{row['jobs_per_hour']:.0f} jobs/h, {row['video_min_per_hour']:.0f} video min/h ({row['x_realtime']:.1f}x realtime), "
          f"mean job {row['mean_job_s']:.1f} s, CPU {busy * 100:.0f}% of {os.cpu_count()} cores, "
          f"{row['cpu_s_per_video_s']:.2f} CPU s per video s, peak RSS {row['peak_rss_mb']:.0f} MB", flush=True)
    for f, e in row["failed"][:5]:
        print(f"  FAILED {f}: {(e or '')[:150]}")

json.dump({"chosen": chosen, "levels": results}, open(os.path.join(MEDIA, "throughput-result.json"), "w"), indent=1)

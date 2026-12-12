# Downloads the sample files of a URL list ({url: bytes}) into <dest>, smallest first, into folders by source.
# Stops at a byte budget (default 6 GB) or when the disk has less than 50 GB free; refuses files above a size
# (default 300 MB). The files are untrusted data: nothing here opens or runs them.
#   python3 -I fetch.py urls.json <dest>
#   python3 -I fetch.py urls-bytedance.json <dest> 11 1200     (budget 11 GB, files up to 1,200 MB)
import json, os, sys, shutil, urllib.request, urllib.parse, re
sel = json.load(open(sys.argv[1])); dest = sys.argv[2]
BUDGET = float(sys.argv[3]) * 1e9 if len(sys.argv) > 3 else 6e9
MAX_FILE = float(sys.argv[4]) * 1e6 if len(sys.argv) > 4 else 300e6
MIN_FREE = 50e9
os.makedirs(dest, exist_ok=True)
total = 0; ok = 0; fail = []
manifest = []
for u, size in sorted(sel.items(), key=lambda x: x[1]):
    p = urllib.parse.urlparse(u)
    android = 'androiddevelopers' in p.path or p.netloc == 'developer.android.com'
    host = ('jellyfin' if 'jellyfin' in p.netloc else 'photoprism' if 'photoprism' in p.netloc
            else 'bytedance' if 'ibytedtos' in p.netloc else 'android' if android else 'kodi-direct')
    parts = [urllib.parse.unquote(x) for x in p.path.split('/') if x]
    if host == 'photoprism': parts = parts[2:]
    elif host == 'jellyfin': parts = parts[1:]
    elif host in ('android', 'bytedance'): parts = [parts[-1]]
    else: parts = [p.netloc.split('.')[-2] + '_' + parts[-1]]
    rel = os.path.join(host, *[re.sub(r'[^A-Za-z0-9._+-]', '_', x) for x in parts])
    out = os.path.join(dest, rel)
    if os.path.exists(out) and os.path.getsize(out) == size:
        total += size; ok += 1; manifest.append(rel); continue
    if total + size > BUDGET: print('budget reached, skip', rel); continue
    if shutil.disk_usage(dest).free - size < MIN_FREE: print('low disk, stop'); break
    os.makedirs(os.path.dirname(out), exist_ok=True)
    try:
        req = urllib.request.Request(u, headers={'User-Agent': 'mmp-test/0.1'})
        n = 0
        with urllib.request.urlopen(req, timeout=60) as r, open(out + '.part', 'wb') as f:
            while True:
                b = r.read(1 << 20)
                if not b: break
                n += len(b)
                if n > MAX_FILE: raise RuntimeError('file too large')
                f.write(b)
        os.rename(out + '.part', out); total += n; ok += 1; manifest.append(rel)
    except Exception as e:
        fail.append((rel, str(e)))
        if os.path.exists(out + '.part'): os.remove(out + '.part')
    if ok % 50 == 0: print(ok, 'files', round(total / 1e9, 2), 'GB', flush=True)
record = 'download-' + os.path.splitext(os.path.basename(sys.argv[1]))[0] + '.json'
json.dump({'files': manifest, 'failed': fail}, open(os.path.join(dest, '..', record), 'w'), indent=1)
print('done', ok, 'files', round(total / 1e9, 2), 'GB; failed', len(fail), fail[:10])

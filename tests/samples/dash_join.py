# Joins each DASH representation (init segment, then media segments in number order) into one fragmented MP4.
#   python3 -I dash_join.py <streams folder of the BBC repo> <dest>
import os, re, sys, collections
src, dst = sys.argv[1], sys.argv[2]
os.makedirs(dst, exist_ok=True)
for stream in sorted(os.listdir(src)):
    d = os.path.join(src, stream, 'dash')
    if not os.path.isdir(d):
        continue
    reps = collections.defaultdict(dict)
    for f in os.listdir(d):
        m = re.match(r'.*-([a-z_0-9]+=\d+)(?:-(\d+)\.m4s|\.dash)$', f)
        if m:
            reps[m.group(1)][int(m.group(2)) if m.group(2) else 0] = f
    for rep, segs in sorted(reps.items()):
        if 0 not in segs:
            print('no init segment', stream, rep); continue
        out = os.path.join(dst, f"{stream}-{rep.replace('=', '-')}.mp4")
        with open(out, 'wb') as o:
            for n in sorted(segs):
                with open(os.path.join(d, segs[n]), 'rb') as i:
                    o.write(i.read())
        print(f"{os.path.getsize(out) / 1e6:7.2f} MB  {len(segs) - 1:3} segments  {os.path.basename(out)}")

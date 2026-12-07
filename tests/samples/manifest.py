# Builds <root>/manifest.json for soak.py, memory.py and verify.py: type (video, image, audio) and size of
# each file, from the file extension. Skips out/ and verify*/.
#   python3 -I manifest.py <root>
import json, os, sys
root = sys.argv[1]
V = {'mp4','m4v','mov','mkv','webm','avi','flv','3gp','ts','m2ts','mpg','mpeg','ogv','dv','ivf','h264','hevc','hevc10',
     'h261','h263','vvc','mjpeg','bin','swf','mts','wmv','vob','m2v','y4m','mxf','264','265','vp8','vp9'}
I = {'jpg','jpeg','png','gif','webp','heic','heif','avif','jxl','jp2','j2k','bmp','tif','tiff','tga','psd','psb','exr',
     'pfm','pbm','pcx','pxr','sct','jpe','ico','apng','jps','mpo','jpf','avifs'}
A = {'mp3','m4a','aac','flac','ogg','opus','wav','ac3','eac3','dts','mka'}
m = {}; other = []
for d, _, fs in os.walk(root):
    top = os.path.relpath(d, root).split(os.sep)[0]
    if top == 'out' or top.startswith('verify'): continue
    for f in fs:
        rel = os.path.relpath(os.path.join(d, f), root)
        if rel in ('manifest.json', 'soak-result.json'): continue
        ext = f.rsplit('.', 1)[-1].lower()
        size = os.path.getsize(os.path.join(d, f))
        if rel.startswith('overlay/'): m[rel] = {'type': 'image', 'kind': 'png-alpha', 'bytes': size}
        elif ext in A: m[rel] = {'type': 'audio', 'container': ext, 'bytes': size}
        elif ext in V: m[rel] = {'type': 'video', 'container': ext, 'bytes': size}
        elif ext in I:
            kind = 'gif-anim' if ext == 'gif' else 'webp-anim' if ext == 'webp' and 'anim' in f.lower() else ext
            m[rel] = {'type': 'image', 'kind': kind, 'bytes': size}
        else: other.append(rel)
json.dump(m, open(os.path.join(root, 'manifest.json'), 'w'), indent=0, sort_keys=True)
print(len(m), 'files:', sum(1 for v in m.values() if v['type'] == 'video'), 'video,',
      sum(1 for v in m.values() if v['type'] == 'image'), 'image,', sum(1 for v in m.values() if v['type'] == 'audio'), 'audio; not used:', other)

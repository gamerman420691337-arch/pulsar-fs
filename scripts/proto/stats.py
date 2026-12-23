import sys, json, hashlib, numpy as np
sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts'); import score as S
D = '/mnt/4tb/artifacts/Funscripts/expire/score/detections/'
NAMES = ["penis", "glans", "pussy", "butt", "anus", "breast", "navel", "hand", "face", "foot"]
for r in json.load(open('/mnt/4tb/artifacts/Funscripts/keep/score/references.json'))['videos']:
    for start in S.clips(S.load(r['script']), 3, 60):
        key = hashlib.sha256(f"{r['video']}|{start}|60".encode()).hexdigest()[:12]
        d = np.load(D + key + '.npz'); b = d['boxes']; n = int(d['frames'])
        cover = {NAMES[c]: len(set(b[(b[:, 1] == c) & (b[:, 2] > .4), 0])) / n for c in range(10)}
        print(f"{r['name'][:14]:14} {start/60:5.1f}m " + ' '.join(f"{k}:{v:.2f}" for k, v in cover.items() if v > .05))

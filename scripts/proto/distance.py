"""Old Pulsar tracker idea: stroke depth from the penis tip to the partner, scored against the references.

    uv run --no-project --with numpy --with scipy --with opencv-python-headless python -I scripts/proto/distance.py
VARIANT=base|sliding|dist|both
"""
import hashlib
import json
import os
import sys
from concurrent.futures import ProcessPoolExecutor

import numpy as np

sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts')
sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts/proto')
import score as S  # noqa: E402
import combine as K  # noqa: E402
from signals import C, ROOT, fill, track  # noqa: E402

VARIANT = os.environ.get('VARIANT', 'both')


def tip_distance(boxes, n, partner, penis):
    """Distance from the glans (else the top middle of the penis box) to the partner's centre.
    Tip hidden while it was last inside the partner box: full depth (the rolling minimum)."""
    glans = track(boxes, n, C['glans'], near=penis)
    tip = np.full((n, 2), np.nan)
    g = ~np.isnan(glans[:, 0])
    tip[g] = np.c_[(glans[g, 0] + glans[g, 2]) / 2, (glans[g, 1] + glans[g, 3]) / 2]
    p = ~g & ~np.isnan(penis[:, 0])
    tip[p] = np.c_[(penis[p, 0] + penis[p, 2]) / 2, penis[p, 1]]
    pc = np.c_[(partner[:, 0] + partner[:, 2]) / 2, (partner[:, 1] + partner[:, 3]) / 2]
    d = np.hypot(*(tip - pc).T)
    last, out, lo = None, d.copy(), np.nan
    for f in range(n):
        if not np.isnan(d[f]):
            last = tip[f]
            lo = d[f] if np.isnan(lo) else min(d[f], lo * 0.999 + d[f] * 0.001)
        elif last is not None and not np.isnan(partner[f, 0]) and not np.isnan(lo):
            x1, y1, x2, y2 = partner[f]
            if x1 - .05 <= last[0] <= x2 + .05 and y1 - .05 <= last[1] <= y2 + .05:
                out[f] = lo  # occluded inside
    return out


def candidates(boxes, n, fps, clip):
    out, contact, has_penis = K.candidates(boxes, n, fps, clip)
    if VARIANT in ('dist', 'both'):
        penis = track(boxes, n, C['penis'])
        for p in ['face', 'hand', 'pussy', 'butt', 'anus']:
            box = track(boxes, n, C[p], near=penis)
            d = tip_distance(boxes, n, box, penis)
            ok = ~np.isnan(d)
            if ok.mean() < 0.2:
                continue
            x, _ = fill(d)
            out[p + '_dist'] = (x, ok)  # far = top
    return out, contact, has_penis


def combine(cands, contact, has_penis, n, fps):
    sliding = ('breast', 'pussy', 'butt', 'anus') + (('face', 'hand') if VARIANT in ('sliding', 'both') else ())
    win, hop = int(K.WIN * fps), int(K.WIN * fps / 2)
    acc, wsum, picks = np.zeros(n), np.zeros(n), []
    shaped = {k: K.band(x, fps) for k, (x, _) in cands.items()}
    for s in range(0, max(1, n - hop), hop):
        e = min(n, s + win)
        q = {k: K.quality(y[s:e], fps) * cands[k][1][s:e].mean() for k, y in shaped.items()}
        best = 'penis_flow' if 'penis_flow' in q and has_penis[s:e].mean() > 0.3 else None
        touch = {p: c[s:e].mean() for p, c in contact.items()}
        if touch and best:
            p = max(touch, key=touch.get)
            if touch[p] > 0.3 and p in sliding:
                for k in (p + '_dist', p + '_y'):
                    if q.get(k, 0) >= q[best]:
                        best = k
                        break
        if best is None and not os.environ.get('GATE'):  # GATE: no penis, no motion
            best = max(q, key=q.get) if q and max(q.values()) > 0.05 else None
        if best is None:
            continue
        y = shaped[best][s:e]
        y = y / (np.sqrt(np.mean(y ** 2)) + 1e-9)
        h = np.hanning(e - s)
        acc[s:e] += y * h
        wsum[s:e] += h
        picks.append(best)
    from signals import shape
    return shape(acc / np.maximum(wsum, 0.05), fps), picks


def job(arg):
    ref, start = arg
    key = hashlib.sha256(f"{ref['video']}|{start}|60".encode()).hexdigest()[:12]
    d = np.load(ROOT + 'detections/' + key + '.npz')
    boxes, n, fps = d['boxes'], int(d['frames']), float(d['fps'])
    cands, contact, has_penis = candidates(boxes, n, fps, ROOT + 'clips/' + key + '.mp4')
    pos, picks = combine(cands, contact, has_penis, n, fps)
    t = np.arange(0, 60, S.STEP)
    truth = S.curve(S.load(ref['script']), start - ref.get('offset_s', 0.0), 60)
    return ref['name'], start, S.compare(truth, np.interp(t, np.arange(n) / fps, pos))['score'], picks


if __name__ == '__main__':
    refs = json.load(open('/mnt/4tb/artifacts/Funscripts/keep/score/references.json'))['videos']
    jobs = [(r, s) for r in refs for s in S.clips(S.load(r['script']), 3, 60)]
    with ProcessPoolExecutor(12) as ex:
        out = list(ex.map(job, jobs))
    for name, start, a, picks in out:
        common = max(set(picks), key=picks.count) if picks else '-'
        print(f"{name[:14]:14}{start / 60:6.1f}m score {a:5.1f}  mostly {common}")
    print(VARIANT, 'mean', round(np.mean([o[2] for o in out]), 1))

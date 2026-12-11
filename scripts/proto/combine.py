"""Pick, per stretch of video, the box signal that repeats most clearly; score the result.

    uv run --no-project --with numpy --with scipy --with opencv-python-headless python -I scripts/proto/combine.py
"""
import hashlib
import json
import sys
from concurrent.futures import ProcessPoolExecutor

import cv2
import numpy as np
from scipy.signal import butter, sosfiltfilt

sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts')
sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts/proto')
import score as S  # noqa: E402
from signals import C, ROOT, fill, shape, track  # noqa: E402

cv2.setNumThreads(1)
PARTNERS = ["face", "hand", "pussy", "butt", "anus", "breast"]
WIN = 8  # s


def flows(clip, rois, n):
    """Per region: mean vertical flow minus the frame median."""
    cap = cv2.VideoCapture(clip)
    prev = None
    out = {k: np.full(n, np.nan) for k in rois}
    for f in range(n):
        ok, frame = cap.read()
        if not ok:
            break
        g = cv2.cvtColor(cv2.resize(frame, (320, 180)), cv2.COLOR_BGR2GRAY)
        if prev is not None:
            fl = None
            for k, r in rois.items():
                if np.isnan(r[f, 0]):
                    continue
                if fl is None:
                    fl = cv2.calcOpticalFlowFarneback(prev, g, None, .5, 3, 15, 3, 5, 1.2, 0)
                    base = np.median(fl[..., 1])
                x1, y1, x2, y2 = (np.clip(r[f], 0, 1) * [320, 180, 320, 180]).astype(int)
                if x2 > x1 + 2 and y2 > y1 + 2:
                    out[k][f] = fl[y1:y2, x1:x2, 1].mean() - base
        prev = g
    return out


def band(x, fps):
    return sosfiltfilt(butter(2, [0.5, 5], 'band', fs=fps, output='sos'), x - x.mean())


def quality(y, fps):
    """How clearly a stretch repeats: the highest autocorrelation at a 0.2-2.5 s lag."""
    y = y - y.mean()
    if y.std() < 1e-9:
        return 0
    a = np.correlate(y, y, 'full')[len(y) - 1:]
    a /= a[0]
    lo, hi = int(0.2 * fps), min(int(2.5 * fps), len(a) - 1)
    return max(0.0, a[lo:hi].max()) if hi > lo else 0


def touching(a, b, grow=0.2):
    """Per frame: do the two boxes overlap, with `a` grown by `grow` of its size."""
    w, h = a[:, 2] - a[:, 0], a[:, 3] - a[:, 1]
    return ((a[:, 0] - grow * w < b[:, 2]) & (b[:, 0] < a[:, 2] + grow * w)
            & (a[:, 1] - grow * h < b[:, 3]) & (b[:, 1] < a[:, 3] + grow * h))


def candidates(boxes, n, fps, clip):
    penis = track(boxes, n, C['penis'])
    rois, out = {}, {}
    contact = {}
    wide = penis.copy()
    w = wide[:, 2] - wide[:, 0]
    wide[:, 0] -= w * 0.5
    wide[:, 2] += w * 0.5
    rois['penis_flow'] = wide
    for p in PARTNERS:
        box = track(boxes, n, C[p], near=penis)
        if (~np.isnan(box[:, 0])).mean() < 0.2:
            continue
        x, _ = fill(-(box[:, 1] + box[:, 3]) / 2)
        out[p + '_y'] = (x, ~np.isnan(box[:, 0]))
        contact[p] = touching(penis, box)
        rois[p + '_flow'] = box
    for k, v in flows(clip, rois, n).items():
        ok = ~np.isnan(v)
        if ok.mean() < 0.2:
            continue
        x, _ = fill(v)
        out[k] = (-np.cumsum(x), ok)
    return out, contact, ~np.isnan(penis[:, 0])


def combine_contact(cands, contact, has_penis, n, fps):
    """Per stretch: the partner touching the penis most; its position if it is a body (breast,
    pussy, butt, anus) that repeats at least as clearly as the motion near the penis; else that motion."""
    win, hop = int(WIN * fps), int(WIN * fps / 2)
    acc, wsum, picks = np.zeros(n), np.zeros(n), []
    shaped = {k: band(x, fps) for k, (x, _) in cands.items()}
    for s in range(0, max(1, n - hop), hop):
        e = min(n, s + win)
        q = {k: quality(y[s:e], fps) * cands[k][1][s:e].mean() for k, y in shaped.items()}
        best = 'penis_flow' if 'penis_flow' in q and has_penis[s:e].mean() > 0.3 else None
        touch = {p: c[s:e].mean() for p, c in contact.items()}
        if touch and best:
            p = max(touch, key=touch.get)
            if touch[p] > 0.3 and p in ('breast', 'pussy', 'butt', 'anus') and q.get(p + '_y', 0) >= q[best]:
                best = p + '_y'
        if best is None:
            best = max(q, key=q.get) if q and max(q.values()) > 0.05 else None
        if best is None:
            continue
        y = shaped[best][s:e]
        y = y / (np.sqrt(np.mean(y ** 2)) + 1e-9)
        h = np.hanning(e - s)
        acc[s:e] += y * h
        wsum[s:e] += h
        picks.append(best)
    return shape(acc / np.maximum(wsum, 0.05), fps), picks


def combine(cands, n, fps):
    win, hop = int(WIN * fps), int(WIN * fps / 2)
    acc, wsum, picks = np.zeros(n), np.zeros(n), []
    shaped = {k: band(x, fps) for k, (x, _) in cands.items()}
    for s in range(0, max(1, n - hop), hop):
        e = min(n, s + win)
        best, bq = None, 0.05
        for k, y in shaped.items():
            seen = cands[k][1][s:e].mean()
            q = quality(y[s:e], fps) * seen
            if q > bq:
                best, bq = k, q
        if best is None:
            continue
        y = shaped[best][s:e]
        y = y / (np.sqrt(np.mean(y ** 2)) + 1e-9)
        h = np.hanning(e - s)
        acc[s:e] += y * h
        wsum[s:e] += h
        picks.append(best)
    y = acc / np.maximum(wsum, 0.05)
    return shape(y, fps), picks


def job(arg):
    ref, start = arg
    key = hashlib.sha256(f"{ref['video']}|{start}|60".encode()).hexdigest()[:12]
    d = np.load(ROOT + 'detections/' + key + '.npz')
    boxes, n, fps = d['boxes'], int(d['frames']), float(d['fps'])
    cands, contact, has_penis = candidates(boxes, n, fps, ROOT + 'clips/' + key + '.mp4')
    pos, picks = combine_contact(cands, contact, has_penis, n, fps)
    t = np.arange(0, 60, S.STEP)
    script = S.load(ref['script'])
    truth = S.curve(script, start, 60)
    y = np.interp(t, np.arange(n) / fps, pos)
    r = S.compare(truth, y)
    # Is the reference itself shifted? Best lag over +-5 s.
    yc, tc = y - y.mean(), truth - truth.mean()
    lags = range(-250, 251, 5)
    corr = [np.corrcoef(np.roll(yc, L), tc)[0, 1] for L in lags]
    best = int(np.argmax(np.abs(corr)))
    return ref['name'], start, r['score'], S.compare(truth, 100 - y)['score'], picks, lags[best] * S.STEP, corr[best]


if __name__ == '__main__':
    refs = json.load(open('/mnt/4tb/artifacts/Funscripts/keep/score/references.json'))['videos']
    jobs = [(r, s) for r in refs for s in S.clips(S.load(r['script']), 3, 60)]
    with ProcessPoolExecutor(15) as ex:
        out = list(ex.map(job, jobs))
    for name, start, a, b, picks, lag, corr in out:
        common = max(set(picks), key=picks.count) if picks else '-'
        print(f"{name[:14]:14}{start / 60:6.1f}m score {a:5.1f} (flipped {b:5.1f})  mostly {common:12} "
              f"wide lag {lag:+.1f}s corr {corr:+.2f}")
    print('mean', round(np.mean([o[2] for o in out]), 1))

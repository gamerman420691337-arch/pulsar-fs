"""Try stroke signals built from detector boxes, score each against the reference scripts.

    uv run --no-project --with numpy --with scipy --with opencv-python-headless python -I scripts/proto/signals.py
"""
import hashlib
import json
import sys
from concurrent.futures import ProcessPoolExecutor

import cv2
import numpy as np
from scipy.signal import butter, sosfiltfilt

sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts')
import score as S  # noqa: E402

cv2.setNumThreads(1)
ROOT = '/mnt/4tb/artifacts/Funscripts/expire/score/'
NAMES = ["penis", "glans", "pussy", "butt", "anus", "breast", "navel", "hand", "face", "foot"]
C = {n: i for i, n in enumerate(NAMES)}
PARTNERS = ["face", "hand", "pussy", "butt", "anus", "breast"]


def track(boxes, n, cls, near=None, conf=0.3):
    """One box per frame for a class: the most confident, or the one nearest `near`. NaN where missing."""
    out = np.full((n, 4), np.nan)
    b = boxes[(boxes[:, 1] == cls) & (boxes[:, 2] > conf)]
    for f in range(n):
        rows = b[b[:, 0] == f]
        if not len(rows):
            continue
        if near is not None and not np.isnan(near[f, 0]):
            cx = (rows[:, 3] + rows[:, 5]) / 2
            cy = (rows[:, 4] + rows[:, 6]) / 2
            ncx, ncy = (near[f, 0] + near[f, 2]) / 2, (near[f, 1] + near[f, 3]) / 2
            rows = rows[[np.argmin((cx - ncx) ** 2 + (cy - ncy) ** 2)]]
        out[f] = rows[np.argmax(rows[:, 2]), 3:7]
    return out


def fill(x):
    ok = ~np.isnan(x)
    if ok.sum() < 2:
        return None, ok.mean()
    return np.interp(np.arange(len(x)), np.flatnonzero(ok), x[ok]), ok.mean()


def shape(x, fps):
    """Band-pass and scale to 5-95 using the local swing."""
    y = sosfiltfilt(butter(2, [0.5, 5], 'band', fs=fps, output='sos'), x - x.mean())
    k = int(2 * fps)
    env = np.sqrt(np.convolve(y ** 2, np.ones(k) / k, 'same')) * 1.41
    return np.clip(50 + 45 * y / np.maximum(env, 1e-9), 0, 100)


def roi_flow(clip, rois, n):
    """Mean vertical flow inside each frame's region, minus the whole-frame mean (camera motion)."""
    cap = cv2.VideoCapture(clip)
    prev, vy = None, np.full(n, np.nan)
    f = 0
    while True:
        ok, frame = cap.read()
        if not ok or f >= n:
            break
        g = cv2.cvtColor(cv2.resize(frame, (320, 180)), cv2.COLOR_BGR2GRAY)
        if prev is not None and not np.isnan(rois[f, 0]):
            fl = cv2.calcOpticalFlowFarneback(prev, g, None, .5, 3, 15, 3, 5, 1.2, 0)
            x1, y1, x2, y2 = (np.clip(rois[f], 0, 1) * [320, 180, 320, 180]).astype(int)
            if x2 > x1 + 2 and y2 > y1 + 2:
                vy[f] = fl[y1:y2, x1:x2, 1].mean() - np.median(fl[..., 1])
        prev = g
        f += 1
    return vy


def job(arg):
    ref, start = arg
    key = hashlib.sha256(f"{ref['video']}|{start}|60".encode()).hexdigest()[:12]
    d = np.load(ROOT + 'detections/' + key + '.npz')
    boxes, n, fps = d['boxes'], int(d['frames']), float(d['fps'])
    truth = S.curve(S.load(ref['script']), start, 60)
    t = np.arange(0, 60, S.STEP)
    res = {}

    def try_signal(name, x):
        x, cover = fill(x)
        if x is None or cover < 0.3:
            return
        y = np.interp(t, np.arange(n) / fps, shape(x, fps))
        a, b = S.compare(truth, y)['score'], S.compare(truth, 100 - y)['score']
        res[name] = (a, b, cover)

    penis = track(boxes, n, C['penis'])
    try_signal('penis_len', penis[:, 3] - penis[:, 1])
    try_signal('penis_top', -penis[:, 1])
    for p in PARTNERS:
        box = track(boxes, n, C[p], near=penis)
        try_signal(p + '_y', -(box[:, 1] + box[:, 3]) / 2)
        both = ~np.isnan(penis[:, 0]) & ~np.isnan(box[:, 0])
        rel = np.where(both, (penis[:, 3] - (box[:, 1] + box[:, 3]) / 2), np.nan)
        try_signal(p + '_to_base', rel)
    # Flow inside the contact area: the penis box widened, else the most-seen partner.
    roi = penis.copy()
    w = roi[:, 2] - roi[:, 0]
    roi[:, 0] -= w * 0.5
    roi[:, 2] += w * 0.5
    seen = {p: np.isnan(track(boxes, n, C[p])[:, 0]).mean() for p in PARTNERS}
    other = track(boxes, n, C[min(seen, key=seen.get)])
    roi = np.where(np.isnan(roi), other, roi)
    vy = roi_flow(ROOT + 'clips/' + key + '.mp4', roi, n)
    vy, cover = fill(vy)
    if vy is not None:
        try_signal('roi_flow', -np.cumsum(vy))
    return ref['name'], start, res


if __name__ == '__main__':
    refs = json.load(open('/mnt/4tb/artifacts/Funscripts/keep/score/references.json'))['videos']
    jobs = [(r, s) for r in refs for s in S.clips(S.load(r['script']), 3, 60)]
    with ProcessPoolExecutor(15) as ex:
        out = list(ex.map(job, jobs))
    names = sorted({k for *_, r in out for k in r})
    print(f"{'':22}" + ''.join(f"{k[:11]:>12}" for k in names))
    for name, start, r in out:
        print(f"{name[:14]:14}{start / 60:6.1f}m " + ''.join(
            f"{max(r[k][0], r[k][1]) * (1 if r[k][0] >= r[k][1] else -1):12.0f}" if k in r else f"{'':12}" for k in names))
    print(f"{'mean, sign fixed':22}" + ''.join(
        f"{np.mean([max(np.mean([r[k][0] for *_, r in out if k in r]), np.mean([r[k][1] for *_, r in out if k in r]))]):12.1f}"
        for k in names))
    json.dump(out, open(ROOT + 'signals.json', 'w'))

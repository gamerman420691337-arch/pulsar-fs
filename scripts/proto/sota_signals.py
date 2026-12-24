"""Score stroke signals from penis outlines and lip/hand keypoints (see sota_features.py).

Each signal alone, and added to the current combiner.
"""
import hashlib
import json
import os
import sys
from concurrent.futures import ProcessPoolExecutor

import cv2
import numpy as np

sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts')
sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts/proto')
import score as S  # noqa: E402
import combine as K  # noqa: E402
from signals import ROOT, fill, shape  # noqa: E402

cv2.setNumThreads(1)
MOUTH = list(range(71, 91))
HANDS = [list(range(91, 112)), list(range(112, 133))]
MW, MH = 160, 90


def centre(kps, idx, conf=0.3):
    k = kps[:, idx]
    ok = k[..., 2] > conf
    cnt = ok.sum(1)
    xy = np.where(ok[..., None], k[..., :2], 0).sum(1) / np.maximum(cnt, 1)[:, None]
    xy[cnt < max(3, len(idx) // 4)] = np.nan
    return xy


def along(xy, st):
    """Position of a point along the shaft: distance from the base end, in normalised units."""
    ax, c, lo = st[:, 0:2], st[:, 2:4], st[:, 4]
    return ((xy - c) * ax).sum(1) - lo


def across(xy, st):
    ax, c = st[:, 0:2], st[:, 2:4]
    d = xy - c
    return np.abs(d[:, 0] * ax[:, 1] - d[:, 1] * ax[:, 0])


def axis_flow(clip, masks, st, n):
    """Flow in a band around the outline, along the shaft, minus the frame median."""
    cap, prev, out = cv2.VideoCapture(clip), None, np.full(n, np.nan)
    k = np.ones((7, 7), np.uint8)
    for f in range(n):
        ok, fr = cap.read()
        if not ok:
            break
        g = cv2.cvtColor(cv2.resize(fr, (MW * 2, MH * 2)), cv2.COLOR_BGR2GRAY)
        if prev is not None and not np.isnan(st[f, 0]) and masks[f].any():
            fl = cv2.calcOpticalFlowFarneback(prev, g, None, .5, 3, 15, 3, 5, 1.2, 0)
            m = cv2.resize(masks[f].astype(np.uint8), (MW * 2, MH * 2), interpolation=cv2.INTER_NEAREST)
            band = (cv2.dilate(m, k, iterations=2) > 0) & ~(cv2.erode(m, k) > 0)
            if band.sum() > 10:
                proj = fl[..., 0] * st[f, 0] + fl[..., 1] * st[f, 1]
                out[f] = proj[band].mean() - np.median(proj)
        prev = g
    return out


def job(arg):
    ref, start = arg
    key = hashlib.sha256(f"{ref['video']}|{start}|60".encode()).hexdigest()[:12]
    d = np.load(ROOT + 'detections/' + key + '.npz')
    boxes, n, fps = d['boxes'], int(d['frames']), float(d['fps'])
    z = np.load(ROOT + f'sota/{key}.npz')
    st, kps = z['stats'].astype(float), z['kps'].astype(float)
    masks = np.unpackbits(z['masks'], axis=-1)[..., :MW].astype(bool)
    truth = S.curve(S.load(ref['script']), start - ref.get('offset_s', 0.0), 60)
    t = np.arange(0, 60, S.STEP)

    sig = {}
    sig['vis_len'] = st[:, 5] - st[:, 4]
    mouth = centre(kps, MOUTH)
    sig['mouth_along'] = np.where(across(mouth, st) < 0.15, along(mouth, st), np.nan)
    hands = [centre(kps, h) for h in HANDS]
    hand_along = np.full(n, np.nan)
    for h in hands:
        a, x = along(h, st), across(h, st)
        better = (x < 0.12) & (np.isnan(hand_along) | (x < 0.12))
        hand_along = np.where(better & ~np.isnan(a), a, hand_along)
    sig['hand_along'] = hand_along
    sig['axis_flow'] = None
    af = axis_flow(ROOT + 'clips/' + key + '.mp4', masks, st, n)
    if (~np.isnan(af)).mean() > 0.2:
        x, _ = fill(af)
        sig['axis_flow'] = np.where(np.isnan(af), np.nan, np.cumsum(x))  # measured sign: + matches the references

    alone = {}
    for name, x in sig.items():
        if x is None:
            continue
        xf, cover = fill(x)
        if xf is None or cover < 0.3:
            continue
        y = np.interp(t, np.arange(n) / fps, shape(xf, fps))
        alone[name] = (S.compare(truth, y)['score'], S.compare(truth, 100 - y)['score'], cover)

    # Added to the current combiner as candidates that may replace the motion near the penis.
    cands, contact, has_penis = K.candidates(boxes, n, fps, ROOT + 'clips/' + key + '.mp4')
    base_pos, _ = K.combine_contact(cands, contact, has_penis, n, fps)
    for name, x in sig.items():
        if x is not None and (~np.isnan(x)).mean() > 0.2:
            cands[name] = (fill(x)[0], ~np.isnan(x))
    win, hop = int(K.WIN * fps), int(K.WIN * fps / 2)
    acc, wsum, picks = np.zeros(n), np.zeros(n), []
    shaped = {k: K.band(v, fps) for k, (v, _) in cands.items()}
    extra = [k for k in ('mouth_along', 'hand_along', 'vis_len', 'axis_flow') if k in shaped]
    for s in range(0, max(1, n - hop), hop):
        e = min(n, s + win)
        q = {k: K.quality(y[s:e], fps) * cands[k][1][s:e].mean() for k, y in shaped.items()}
        best = 'penis_flow' if 'penis_flow' in q and has_penis[s:e].mean() > 0.3 else None
        if best is None:
            continue
        touch = {p: c[s:e].mean() for p, c in contact.items()}
        p = max(touch, key=touch.get) if touch else None
        if p and touch[p] > 0.3 and p in ('breast', 'pussy', 'butt', 'anus') and q.get(p + '_y', 0) >= q[best]:
            best = p + '_y'
        for k in extra:
            if q[k] > q[best] * float(os.environ.get('MARGIN', '1.2')):
                best = k
        y = shaped[best][s:e]
        y = y / (np.sqrt(np.mean(y ** 2)) + 1e-9)
        h = np.hanning(e - s)
        acc[s:e] += y * h
        wsum[s:e] += h
        picks.append(best)
    pos = shape(acc / np.maximum(wsum, 0.05), fps)
    both = S.compare(truth, np.interp(t, np.arange(n) / fps, pos))['score']
    base = S.compare(truth, np.interp(t, np.arange(n) / fps, base_pos))['score']
    return ref['name'], start, alone, base, both, picks


if __name__ == '__main__':
    refs = json.load(open('/mnt/4tb/artifacts/Funscripts/keep/score/references.json'))['videos']
    jobs = [(r, s) for r in refs for s in S.clips(S.load(r['script']), 3, 60)]
    with ProcessPoolExecutor(12) as ex:
        out = list(ex.map(job, jobs))
    names = ['vis_len', 'mouth_along', 'hand_along', 'axis_flow']
    print(f"{'':22}{'current':>9}{'+new':>7}" + ''.join(f"{k:>13}" for k in names))
    for name, start, alone, base, both, picks in out:
        cells = ''.join(f"{alone[k][0]:4.0f}/{alone[k][1]:<3.0f}{alone[k][2]:5.2f}".rjust(13) if k in alone else ' ' * 13 for k in names)
        common = max(set(picks), key=picks.count) if picks else '-'
        print(f"{name[:14]:14}{start / 60:6.1f}m {base:9.1f}{both:7.1f}{cells}  {common}")
    print(f"{'mean':22}{np.mean([o[3] for o in out]):9.1f}{np.mean([o[4] for o in out]):7.1f}")

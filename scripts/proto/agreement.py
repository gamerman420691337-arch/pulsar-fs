"""Where does a hand-made script follow what the video shows?

    python scripts/proto/agreement.py OUT_DIR VIDEO|SCRIPT[|OFFSET_S] ... (or @FILE with one per line)

A reference script is only good training or scoring material where it follows motion on screen.
Scripters often keep the device moving through cut-aways, talking and position changes ("fill-ins"),
and sometimes leave out motion that is on screen. This finds both, per 10 s window:

  follows  the script strokes and some part of the picture moves with it
  fill-in  the script strokes and nothing in the picture moves with it
  weak     in between
  missing  the script is still while part of the picture repeats a motion
  still    both still

The picture is split into a 4x3 grid; each cell's optical flow (camera pan removed) is compared
with the script's velocity, and the best cell and a small time shift (within 0.2 s) count.
The script is first moved by OFFSET_S (or by the best whole-video shift within 10 s if none is given).
Writes OUT_DIR/<video stem>.json with the windows and the spans to leave out.
"""
import json
import subprocess
import sys
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import cv2
import numpy as np
from scipy.signal import butter, sosfiltfilt

W, H, FPS, GX, GY = 192, 108, 30.0, 4, 3
WIN, STEP = 10.0, 5.0
FOLLOWS, FILL = 0.5, 0.3


def flows(video):
    proc = subprocess.Popen(["ffmpeg", "-v", "error", "-i", video, "-vf",
                             f"fps={FPS},scale={W}:{H},format=gray", "-f", "rawvideo", "-"],
                            stdout=subprocess.PIPE)
    cells, prev = [], None
    while True:
        buf = proc.stdout.read(W * H)
        if len(buf) < W * H:
            break
        f = np.frombuffer(buf, np.uint8).reshape(H, W)
        if prev is None:
            cells.append(np.zeros((GY * GX, 2), np.float32))
        else:
            fl = cv2.calcOpticalFlowFarneback(prev, f, None, .5, 3, 9, 3, 5, 1.2, 0)
            fl -= np.median(fl.reshape(-1, 2), 0)  # camera pan
            cells.append(fl.reshape(GY, H // GY, GX, W // GX, 2).mean((1, 3)).reshape(-1, 2))
        prev = f
    proc.wait(timeout=60)
    return np.array(cells)  # frames x cells x (vx, vy)


def script_curve(path, t, offset):
    acts = json.load(open(path))["actions"]
    at = np.array([a["at"] for a in acts]) / 1000 + offset
    pos = np.array([a["pos"] for a in acts], float)
    return np.interp(t, at, pos, left=pos[0], right=pos[-1]), at, pos


def turns(at, pos, a, b):
    """Reversals of at least 15 inside [a, b)."""
    p = pos[(at >= a) & (at < b)]
    if len(p) < 2:
        return 0
    ext, d, n = p[0], 0, 0
    for x in p[1:]:
        if d == 0:
            if abs(x - ext) >= 15:
                d, ext = (1 if x > ext else -1), x
        elif (x - ext) * d > 0:
            ext = x
        elif abs(x - ext) >= 15:
            n, d, ext = n + 1, -d, x
    return n


def best_corr(v, cells, lag):
    """Best |correlation| of script velocity v with any cell's vx or vy, within +-lag frames."""
    best = 0.0
    n = len(v)
    vz = (v - v.mean()) / (v.std() + 1e-9)
    for L in range(-lag, lag + 1):
        c = cells[max(0, L):n + min(0, L)]
        x = vz[max(0, -L):n - max(0, L)]
        cz = (c - c.mean(0)) / (c.std(0) + 1e-6)
        best = max(best, float(np.abs((cz * x[:, None, None]).mean(0)).max()))
    return best


def repeats(cells):
    """Strongest repeating motion in any cell: autocorrelation peak between 0.25 and 3 s."""
    best = 0.0
    lo, hi = int(0.25 * FPS), int(3 * FPS)
    for k in range(cells.shape[1]):
        for j in range(2):
            x = cells[:, k, j]
            if np.abs(x).mean() < 0.15:  # too little motion to count
                continue
            x = x - x.mean()
            ac = np.correlate(x, x, "full")[len(x) - 1:]
            ac = ac / (ac[0] + 1e-9)
            best = max(best, float(ac[lo:hi].max()))
    return best


def run(job):
    out_dir, video, script, offset = job
    cells = flows(video)
    n = len(cells)
    t = np.arange(n) / FPS
    sos = butter(2, [0.3, 5], "band", fs=FPS, output="sos")
    cells = sosfiltfilt(sos, cells, axis=0)
    if offset is None:  # whole-video shift: motion amount against script speed
        motion = sosfiltfilt(sos, np.abs(cells).sum((1, 2)))

        def fit(off):
            s = np.abs(np.gradient(script_curve(script, t, off)[0], t))
            return float(np.corrcoef(motion, sosfiltfilt(sos, s))[0, 1])
        best = max((fit(off), float(off)) for off in np.arange(-10, 10.01, 1 / FPS))
        # A steady rhythm fits as well one stroke later, so a shift has to earn its place.
        offset = best[1] if t[-1] >= 60 and best[0] > 0.3 and best[0] - fit(0.0) > 0.1 else 0.0
    curve, at, pos = script_curve(script, t, offset)
    vel = sosfiltfilt(sos, np.gradient(curve, t))
    w, rows = int(WIN * FPS), []
    for i0 in range(0, max(1, n - w + 1), int(STEP * FPS)):
        a, b = i0 / FPS, (i0 + w) / FPS
        k = turns(at, pos, a, b)
        moving = k >= 4
        follow = best_corr(vel[i0:i0 + w], cells[i0:i0 + w], int(0.2 * FPS)) if moving else 0.0
        rep = 0.0 if moving else repeats(cells[i0:i0 + w])
        label = ("follows" if follow >= FOLLOWS else "fill-in" if follow < FILL else "weak") if moving \
            else ("missing" if rep >= 0.6 else "still")
        rows.append({"start": round(a, 2), "end": round(b, 2), "turns": k, "follow": round(follow, 2),
                     "repeat": round(rep, 2), "label": label})
    # spans to leave out: fill-in and missing windows, merged
    leave = []
    for r in rows:
        if r["label"] in ("fill-in", "missing"):
            if leave and r["start"] <= leave[-1][1] and leave[-1][2] == r["label"]:
                leave[-1][1] = r["end"]
            else:
                leave.append([r["start"], r["end"], r["label"]])
    out = {"video": video, "script": script, "offset_s": round(offset, 3), "duration_s": round(n / FPS, 2),
           "windows": rows, "leave_out": leave}
    Path(out_dir, Path(video).stem + ".json").write_text(json.dumps(out, indent=1))
    share = {k: sum(r["label"] == k for r in rows) / max(1, len(rows))
             for k in ("follows", "weak", "fill-in", "missing", "still")}
    return Path(video).stem, offset, n / FPS, share


if __name__ == "__main__":
    out_dir = sys.argv[1]
    Path(out_dir).mkdir(parents=True, exist_ok=True)
    jobs = []
    args = [x for a in sys.argv[2:] for x in (Path(a[1:]).read_text().splitlines() if a.startswith("@") else [a]) if x]
    for arg in args:
        v, s, *o = arg.split("|")
        jobs.append((out_dir, v, s, float(o[0]) if o else None))
    with ProcessPoolExecutor(6) as ex:
        for name, off, dur, share in ex.map(run, jobs):
            print(f"{name[:28]:28s} {dur / 60:5.1f} min  shift {off:+5.2f}s  " +
                  "  ".join(f"{k} {v:4.0%}" for k, v in share.items()), flush=True)

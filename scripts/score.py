#!/usr/bin/env python3
"""Score generated funscripts against trusted ones, on short clips.

    score.py REFERENCES.json [--pulsar BIN] [--work DIR] [--save NAME] [--compare NAME]

REFERENCES.json: {"videos": [{"name": ..., "video": PATH, "script": PATH}, ...]}

Each video gives a few one-minute clips from its scripted part. The score (0-100) is
60% stroke timing, 20% stroke depth and 20% shape. Timing is corrected for luck: a script
whose strokes only line up by chance scores about 0. Needs numpy and ffmpeg.
"""
import argparse
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import numpy as np

STEP = 0.02  # s, resampled curves
SWING = 15  # smallest movement that counts as a stroke
LAG = 0.5  # s, search range for a constant delay


def load(path):
    actions = json.loads(Path(path).read_text())["actions"]
    points = {a["at"] / 1000: float(np.clip(a["pos"], 0, 100)) for a in actions}
    times = np.array(sorted(points))
    return times, np.array([points[t] for t in times])


def curve(script, start, length):
    times, positions = script
    grid = np.arange(0, length, STEP)
    if len(times) == 0:
        return np.full(len(grid), 50.0)
    return np.interp(grid + start, times, positions)


def turns(y):
    """Reversals of at least SWING: [(time, +1 top / -1 bottom, position)]."""
    out, high, low, seeking = [], 0, 0, 0
    for i, value in enumerate(y):
        if value > y[high]:
            high = i
        if value < y[low]:
            low = i
        if seeking >= 0 and y[high] - value >= SWING:
            out.append((high * STEP, 1, y[high]))
            seeking, low = -1, i
        elif seeking <= 0 and value - y[low] >= SWING:
            out.append((low * STEP, -1, y[low]))
            seeking, high = 1, i
        if seeking < 0:
            high = low
        elif seeking > 0:
            low = high
    return out


def match(reference, generated):
    """Pair reversals of the same kind, nearest first, each used once."""
    pairs = []
    rt = np.array([t for t, _, _ in reference])
    for i, (t, kind, _) in enumerate(reference):
        # Tolerance follows the local pace, so fast sections are not matched by luck.
        gaps = np.diff(rt[max(0, i - 1):i + 2])
        tolerance = min(0.15, 0.3 * gaps.min()) if len(gaps) else 0.15
        for j, (u, other, _) in enumerate(generated):
            if kind == other and abs(t - u) <= tolerance:
                pairs.append((abs(t - u), i, j))
    used_r, used_g, out = set(), set(), []
    for _, i, j in sorted(pairs):
        if i not in used_r and j not in used_g:
            used_r.add(i)
            used_g.add(j)
            out.append((i, j))
    return out


def f1(reference, generated):
    total = len(reference) + len(generated)
    return 2 * len(match(reference, generated)) / total if total else 1.0


def correlation(a, b):
    return 0.0 if a.std() < 1e-6 or b.std() < 1e-6 else float(np.corrcoef(a, b)[0, 1])


def compare(ref, gen):
    reference, generated = turns(ref), turns(gen)
    pairs = match(reference, generated)
    raw = f1(reference, generated)
    n = len(ref)
    luck = np.mean([f1(reference, turns(np.roll(gen, int(n * k / 24)))) for k in range(3, 22)])
    timing = max(0.0, (raw - luck) / (1 - luck)) if luck < 1 else 0.0
    depth = 0.0
    sizes = [abs(reference[i][2] - reference[i - 1][2]) - abs(generated[j][2] - generated[j - 1][2])
             for i, j in pairs if i and j]
    if sizes:
        depth = max(0.0, 1 - float(np.mean(np.abs(sizes))) / 50)
    shape = max(0.0, correlation(ref, gen))
    # The delay (and direction) that would fit best: a diagnosis, not part of the score.
    best = (0.0, 0)
    for k in range(-int(LAG / STEP), int(LAG / STEP) + 1):
        a, b = (ref[:n - k], gen[k:]) if k >= 0 else (ref[-k:], gen[:n + k])
        c = correlation(a, b)
        if abs(c) > abs(best[0]):
            best = (c, k)
    return {
        "score": 100 * (0.6 * timing + 0.2 * timing * depth + 0.2 * shape),
        "timing": 100 * timing, "depth": 100 * depth, "shape": 100 * shape,
        "found": 100 * len(pairs) / max(1, len(reference)),
        "real": 100 * len(pairs) / max(1, len(generated)),
        "ref_turns": len(reference), "gen_turns": len(generated),
        "best_lag_ms": round(best[1] * STEP * 1000), "best_corr": round(best[0], 2),
    }


def clips(script, count, length):
    """The middle of `count` equal parts of the script, moved to where it is busiest nearby."""
    times, _ = script
    first, last = times[0], times[-1]
    part = (last - first) / count
    out = []
    for k in range(count):
        options = np.arange(first + k * part, max(first + (k + 1) * part - length, first + k * part) + 1, 10)
        middle = first + (k + 0.5) * part - length / 2
        # Busy means motion throughout, not the fastest stretch.
        def rank(s):
            t = times[(times >= s) & (times <= s + length)]
            covered = len(set((t - s).astype(int) // 3)) / (length / 3)
            return (round(min(covered, 0.95), 1), -abs(s - middle))
        out.append(round(float(max(options, key=rank)), 3))
    return out


def self_test():
    t = np.arange(0, 60, STEP)
    phase = 2 * np.pi * np.cumsum(1.3 + 0.4 * np.sin(t / 5)) * STEP
    ref = 50 + 45 * np.sin(phase)
    score = lambda y: compare(ref, y)["score"]
    assert score(ref) > 99, score(ref)
    assert score(np.full_like(ref, 50)) == 0
    metronome = 50 + 45 * np.sin(2 * np.pi * 1.3 * t)
    assert score(metronome) < 20, score(metronome)
    assert score(100 - ref) < 5
    assert score(np.roll(ref, 2)) > 85  # 40 ms late is fine
    assert score(50 + 20 * np.sin(phase)) < score(ref) - 5  # too shallow costs
    missing = ref.copy()
    missing[len(ref) // 2:] = 50
    assert 25 < score(missing) < 75, score(missing)
    assert len(turns(ref)) >= 150


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("references", nargs="?")
    parser.add_argument("--pulsar", default=str(Path(__file__).resolve().parents[1] / "target/debug/pulsar"))
    parser.add_argument("--work", default="/mnt/4tb/artifacts/Funscripts/expire/score")
    parser.add_argument("--clips", type=int, default=3)
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--save", help="keep the result under this name")
    parser.add_argument("--compare", help="show the change from a saved result")
    parser.add_argument("--agreement", default="/mnt/4tb/artifacts/Funscripts/expire/score/agreement",
                        help="scripts/proto/agreement.py results: fill-in and missing stretches are not scored")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("generate", nargs="*", help="extra `pulsar generate` options, after --")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return print("ok")
    if not args.references:
        parser.error("REFERENCES.json is required")
    work = Path(args.work)
    (work / "clips").mkdir(parents=True, exist_ok=True)
    (work / "results").mkdir(exist_ok=True)
    out_dir = work / "generated" / (args.save or "latest")
    out_dir.mkdir(parents=True, exist_ok=True)
    rows = []
    # A private engine, so scoring never touches the real library or a Handy.
    with tempfile.TemporaryDirectory(prefix="pulsar-score-", dir="/tmp") as state:
        env = {k: v for k, v in os.environ.items() if not k.startswith("HANDY_")}
        env.update(PULSAR_STATE_DIR=state, PULSAR_NO_BLUETOOTH="1")
        log = open(work / "engine.log", "w")
        engine = subprocess.Popen([args.pulsar, "engine"], env=env, stdout=log, stderr=log)
        try:
            time.sleep(3)
            if engine.poll() is not None:
                sys.exit(f"engine did not start; see {work / 'engine.log'}")
            for ref in json.loads(Path(args.references).read_text())["videos"]:
                script = load(ref["script"])
                # A reference made for a slightly different cut of the video: move it onto this one.
                script = (script[0] + ref.get("offset_s", 0.0), script[1])
                # Where the reference makes up motion the video does not show, or leaves out motion it
                # does show, neither curve is scored.
                found = Path(args.agreement) / (Path(ref["video"]).stem + ".json")
                leave = json.loads(found.read_text())["leave_out"] if found.exists() else []
                for start in clips(script, args.clips, args.seconds):
                    key = hashlib.sha256(f"{ref['video']}|{start}|{args.seconds}".encode()).hexdigest()[:12]
                    clip, out = work / "clips" / f"{key}.mp4", out_dir / f"{key}.funscript"
                    if not clip.exists():
                        part = clip.with_suffix(".part.mp4")
                        subprocess.run(
                            ["ffmpeg", "-v", "error", "-y", "-ss", str(start), "-i", ref["video"], "-t", str(args.seconds),
                             "-map", "0:v:0", "-vf", "scale=-2:360", "-c:v", "libx264", "-crf", "18", "-preset", "veryfast",
                             "-pix_fmt", "yuv420p", "-an", str(part)], check=True, timeout=600, stdin=subprocess.DEVNULL)
                        part.rename(clip)
                    out.unlink(missing_ok=True)
                    began = time.time()
                    row = {"video": ref["name"], "start": start}
                    try:
                        run = subprocess.run([args.pulsar, "generate", str(clip), "-o", str(out), *args.generate],
                                             env=env, capture_output=True, text=True, timeout=600, stdin=subprocess.DEVNULL)
                        if not out.exists():
                            row["error"] = (run.stderr or run.stdout).strip()[-300:]
                    except subprocess.TimeoutExpired:
                        row["error"] = "timed out"
                    row["seconds"] = round(time.time() - began, 1)
                    generated = load(out) if out.exists() else (np.array([]), np.array([]))
                    truth = curve(script, start, args.seconds)
                    t = np.arange(0, args.seconds, STEP)
                    out_of_play = np.zeros(len(t), bool)
                    for a, b, _ in leave:
                        out_of_play |= (t + start >= a) & (t + start < b)
                    row["left_out"] = round(100 * float(out_of_play.mean()))
                    truth = np.where(out_of_play, 50.0, truth)
                    row.update(compare(truth, np.where(out_of_play, 50.0, curve(generated, 0, args.seconds))))
                    rate = max(1, len(turns(truth)) / 2) / args.seconds
                    row["metronome"] = compare(truth, 50 + 45 * np.sin(2 * np.pi * rate * t))["score"]
                    rows.append(row)
                    print(f"  {row['video'][:22]:22} {int(start // 60):3}:{int(start % 60):02}  score {row['score']:5.1f}  "
                          f"timing {row['timing']:4.0f}  depth {row['depth']:4.0f}  shape {row['shape']:4.0f}  "
                          f"strokes {row['gen_turns'] // 2}/{row['ref_turns'] // 2}  best lag {row['best_lag_ms']:+} ms "
                          f"({row['best_corr']:+.2f})  left out {row['left_out']}%  {row['seconds']}s  {row.get('error', '')}", flush=True)
        finally:
            engine.terminate()
            try:
                engine.wait(10)
            except subprocess.TimeoutExpired:
                engine.kill()
                engine.wait()
            log.close()
    if args.save:
        (work / "results" / f"{args.save}.json").write_text(json.dumps(rows, indent=1))
    old = {}
    if args.compare:
        for row in json.loads((work / "results" / f"{args.compare}.json").read_text()):
            old[(row["video"], row["start"])] = row["score"]
    print()
    keys = ["score", "timing", "depth", "shape", "found", "real", "metronome"]
    print(f"{'':24}" + "".join(f"{k:>11}" for k in keys) + ("     change" if old else ""))
    names = list(dict.fromkeys(r["video"] for r in rows))
    for name in names + ["ALL"]:
        group = [r for r in rows if name in ("ALL", r["video"])]
        line = f"{name[:23]:24}" + "".join(f"{np.mean([r[k] for r in group]):11.1f}" for k in keys)
        both = [r["score"] - old[(r["video"], r["start"])] for r in group if (r["video"], r["start"]) in old]
        print(line + (f"{np.mean(both):+11.1f}" if both else ""))
    failed = sum("error" in r for r in rows)
    if failed:
        print(f"\n{failed} of {len(rows)} clips failed to generate and scored as no motion.")


if __name__ == "__main__":
    main()

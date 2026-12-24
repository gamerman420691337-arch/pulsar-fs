"""Watch a generated script against the hand-made one.

    python scripts/proto/compare_video.py RESULT_NAME[,OTHER_RESULT] OUT_DIR [VIDEO_NAME ...]

For every clip of a saved scorer run (scripts/score.py --save RESULT_NAME), writes
OUT_DIR/<video> <m.ss>.mp4: the clip, a scrolling graph of the scripts 4 s either side
of now (hand-made white, the run orange, a second run green; shaded where the reference
is a fill-in and not scored), and a bar per script showing where it is at this moment.
"""
import hashlib
import json
import subprocess
import sys
from pathlib import Path

import cv2
import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import score as S  # noqa: E402

WORK = Path("/mnt/4tb/artifacts/Funscripts/expire/score")
REFS = Path("/mnt/4tb/artifacts/Funscripts/keep/score/references.json")
W, VH, GH, BAR = 640, 360, 170, 160
SPAN = 4.0
WHITE, ORANGE, GREY, SHADE = (235, 235, 235), (40, 150, 255), (90, 90, 90), (60, 40, 40)
GREEN = (90, 220, 90)


def curve_at(script, t):
    times, pos = script
    return np.interp(t, times, pos) if len(times) else np.full_like(t, 50.0)


def render(clip, out, ref_script, gens, start, leave, label):
    cap = cv2.VideoCapture(str(clip))
    fps = cap.get(cv2.CAP_PROP_FPS) or 30.0
    enc = subprocess.Popen(["ffmpeg", "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgr24",
                            "-s", f"{W + BAR}x{VH + GH}", "-r", str(fps), "-i", "-", "-c:v", "libx264",
                            "-crf", "23", "-preset", "veryfast", "-pix_fmt", "yuv420p", str(out)],
                           stdin=subprocess.PIPE)
    grid = np.linspace(-SPAN, SPAN, W)
    k = 0
    while True:
        ok, frame = cap.read()
        if not ok:
            break
        now = k / fps
        k += 1
        canvas = np.zeros((VH + GH, W + BAR, 3), np.uint8)
        canvas[:VH, :W] = cv2.resize(frame, (W, VH))
        g = canvas[VH:, :W]
        g[:] = (22, 18, 16)
        t = now + grid
        for a, b, _ in leave:  # reference not scored here
            x0, x1 = np.searchsorted(t + start, [a, b])
            g[:, x0:x1] = SHADE
        for level in (0, 50, 100):
            y = int(GH - 8 - level / 100 * (GH - 16))
            cv2.line(g, (0, y), (W, y), (45, 45, 45), 1)
        lines = [(ref_script, WHITE, start, "hand")] + [(g, c, 0.0, n) for (g, n), c in zip(gens, (ORANGE, GREEN))]
        for script, color, shift, _ in lines:
            y = GH - 8 - curve_at(script, t + shift) / 100 * (GH - 16)
            pts = np.stack([np.arange(W), y], 1).astype(np.int32)
            cv2.polylines(g, [pts], False, color, 2, cv2.LINE_AA)
        cv2.line(g, (W // 2, 0), (W // 2, GH), (0, 0, 220), 1)
        bars = canvas[:, W:]
        for i, (script, color, shift, tag) in enumerate(lines):
            p = float(curve_at(script, np.array([now + shift]))[0])
            x0 = 14 + i * 50
            top, bottom = 30, VH + GH - 30
            cv2.rectangle(bars, (x0, top), (x0 + 30, bottom), GREY, 1)
            y = int(bottom - p / 100 * (bottom - top))
            cv2.rectangle(bars, (x0 + 2, y), (x0 + 28, bottom - 1), color, -1)
            cv2.putText(bars, tag[:7], (x0 - 4, 20), cv2.FONT_HERSHEY_SIMPLEX, 0.38, color, 1, cv2.LINE_AA)
        cv2.putText(canvas, label, (8, VH + 16), cv2.FONT_HERSHEY_SIMPLEX, 0.45, (200, 200, 200), 1, cv2.LINE_AA)
        enc.stdin.write(canvas.tobytes())
    enc.stdin.close()
    enc.wait(timeout=120)


def main():
    names, out_dir, only = sys.argv[1].split(","), Path(sys.argv[2]), set(sys.argv[3:])
    out_dir.mkdir(parents=True, exist_ok=True)
    refs = {r["name"]: r for r in json.loads(REFS.read_text())["videos"]}
    runs = [{(r["video"], r["start"]): r for r in json.loads((WORK / "results" / f"{n}.json").read_text())} for n in names]
    name = names[0]
    for row in runs[0].values():
        if only and row["video"] not in only:
            continue
        ref, start = refs[row["video"]], row["start"]
        times, pos = S.load(ref["script"])
        ref_script = (times + ref.get("offset_s", 0.0), pos)
        key = hashlib.sha256(f"{ref['video']}|{start}|60".encode()).hexdigest()[:12]
        gens, scores = [], []
        for n, run in zip(names, runs):
            gen = WORK / "generated" / n / f"{key}.funscript"
            gens.append((S.load(gen) if gen.exists() else (np.array([]), np.array([])), n.split("-")[0]))
            scores.append(f"{n.split('-')[0]} {run[(row['video'], start)]['score']:.0f}")
        agreement = WORK / "agreement" / (Path(ref["video"]).stem + ".json")
        leave = json.loads(agreement.read_text())["leave_out"] if agreement.exists() else []
        out = out_dir / f"{row['video']} {int(start // 60)}.{int(start % 60):02d}.mp4"
        render(WORK / "clips" / f"{key}.mp4", out, ref_script, gens, start, leave, "score  " + "   ".join(scores))
        print(f"{out}  " + "  ".join(scores), flush=True)


if __name__ == "__main__":
    main()

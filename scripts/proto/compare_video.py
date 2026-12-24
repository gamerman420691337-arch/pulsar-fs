"""Watch a generated script against the hand-made one.

    python scripts/proto/compare_video.py RESULT_NAME OUT_DIR [VIDEO_NAME ...]

For every clip of a saved scorer run (scripts/score.py --save RESULT_NAME), writes
OUT_DIR/<video> <m.ss>.mp4: the clip, a scrolling graph of both scripts 4 s either side
of now (hand-made white, Pulsar orange; shaded where the reference is a fill-in and not
scored), and two bars on the right showing where each script is at this moment.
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
W, VH, GH, BAR = 640, 360, 170, 110
SPAN = 4.0
WHITE, ORANGE, GREY, SHADE = (235, 235, 235), (40, 150, 255), (90, 90, 90), (60, 40, 40)


def curve_at(script, t):
    times, pos = script
    return np.interp(t, times, pos) if len(times) else np.full_like(t, 50.0)


def render(clip, out, ref_script, gen_script, start, leave, row):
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
        for script, color, shift in ((ref_script, WHITE, start), (gen_script, ORANGE, 0.0)):
            y = GH - 8 - curve_at(script, t + shift) / 100 * (GH - 16)
            pts = np.stack([np.arange(W), y], 1).astype(np.int32)
            cv2.polylines(g, [pts], False, color, 2, cv2.LINE_AA)
        cv2.line(g, (W // 2, 0), (W // 2, GH), (0, 0, 220), 1)
        bars = canvas[:, W:]
        for i, (script, color, shift) in enumerate(((ref_script, WHITE, start), (gen_script, ORANGE, 0.0))):
            p = float(curve_at(script, np.array([now + shift]))[0])
            x0 = 18 + i * 48
            top, bottom = 30, VH + GH - 30
            cv2.rectangle(bars, (x0, top), (x0 + 30, bottom), GREY, 1)
            y = int(bottom - p / 100 * (bottom - top))
            cv2.rectangle(bars, (x0 + 2, y), (x0 + 28, bottom - 1), color, -1)
            cv2.putText(bars, ("hand", "pulsar")[i], (x0 - 6, 20), cv2.FONT_HERSHEY_SIMPLEX, 0.4, color, 1, cv2.LINE_AA)
        label = (f"score {row['score']:.0f}  timing {row['timing']:.0f}  depth {row['depth']:.0f}  "
                 f"shape {row['shape']:.0f}  strokes {row['gen_turns'] // 2}/{row['ref_turns'] // 2}")
        cv2.putText(canvas, label, (8, VH + 16), cv2.FONT_HERSHEY_SIMPLEX, 0.45, (200, 200, 200), 1, cv2.LINE_AA)
        enc.stdin.write(canvas.tobytes())
    enc.stdin.close()
    enc.wait(timeout=120)


def main():
    name, out_dir, only = sys.argv[1], Path(sys.argv[2]), set(sys.argv[3:])
    out_dir.mkdir(parents=True, exist_ok=True)
    refs = {r["name"]: r for r in json.loads(REFS.read_text())["videos"]}
    for row in json.loads((WORK / "results" / f"{name}.json").read_text()):
        if only and row["video"] not in only:
            continue
        ref, start = refs[row["video"]], row["start"]
        times, pos = S.load(ref["script"])
        ref_script = (times + ref.get("offset_s", 0.0), pos)
        key = hashlib.sha256(f"{ref['video']}|{start}|60".encode()).hexdigest()[:12]
        gen = WORK / "generated" / name / f"{key}.funscript"
        gen_script = S.load(gen) if gen.exists() else (np.array([]), np.array([]))
        agreement = WORK / "agreement" / (Path(ref["video"]).stem + ".json")
        leave = json.loads(agreement.read_text())["leave_out"] if agreement.exists() else []
        out = out_dir / f"{row['video']} {int(start // 60)}.{int(start % 60):02d}.mp4"
        render(WORK / "clips" / f"{key}.mp4", out, ref_script, gen_script, start, leave, row)
        print(f"{out}  score {row['score']:.1f}", flush=True)


if __name__ == "__main__":
    main()

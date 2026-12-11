"""Run the FunGen anatomy detector on every frame of the scoring clips.

    uv run --no-project --with onnxruntime --with opencv-python-headless --with numpy \
        python scripts/proto/detect.py MODEL.onnx CLIPS_DIR OUT_DIR

Writes OUT_DIR/<clip>.npz with per-frame boxes: frame, class, confidence, x1, y1, x2, y2
(coordinates 0-1 of the original frame).
"""
import sys
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import cv2
import numpy as np

NAMES = ["penis", "glans", "pussy", "butt", "anus", "breast", "navel", "hand", "face", "foot"]
SIZE = 640


def letterbox(frame):
    h, w = frame.shape[:2]
    scale = SIZE / max(h, w)
    nh, nw = round(h * scale), round(w * scale)
    canvas = np.full((SIZE, SIZE, 3), 114, np.uint8)
    top, left = (SIZE - nh) // 2, (SIZE - nw) // 2
    canvas[top:top + nh, left:left + nw] = cv2.resize(frame, (nw, nh), interpolation=cv2.INTER_LINEAR)
    blob = canvas[:, :, ::-1].transpose(2, 0, 1)[None].astype(np.float32) / 255
    return blob, scale, left, top


def decode(out, scale, left, top, w, h, conf=0.25):
    pred = out[0].T  # 8400 x 14
    boxes, scores = pred[:, :4], pred[:, 4:]
    cls = scores.argmax(1)
    best = scores.max(1)
    keep = best > conf
    boxes, cls, best = boxes[keep], cls[keep], best[keep]
    rows = []
    for c in np.unique(cls):
        m = cls == c
        b = boxes[m]
        xywh = np.stack([b[:, 0] - b[:, 2] / 2, b[:, 1] - b[:, 3] / 2, b[:, 2], b[:, 3]], 1)
        idx = cv2.dnn.NMSBoxes(xywh.tolist(), best[m].tolist(), conf, 0.45)
        for i in np.array(idx).reshape(-1):
            x1, y1, bw, bh = xywh[i]
            rows.append([c, best[m][i],
                         (x1 - left) / scale / w, (y1 - top) / scale / h,
                         (x1 + bw - left) / scale / w, (y1 + bh - top) / scale / h])
    return rows


def run(job):
    model, clip, out = job
    import onnxruntime as ort
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = 2
    session = ort.InferenceSession(model, opts, providers=["CPUExecutionProvider"])
    cap = cv2.VideoCapture(str(clip))
    fps = cap.get(cv2.CAP_PROP_FPS)
    rows, n = [], 0
    while True:
        ok, frame = cap.read()
        if not ok:
            break
        h, w = frame.shape[:2]
        blob, scale, left, top = letterbox(frame)
        for r in decode(session.run(None, {"images": blob})[0], scale, left, top, w, h):
            rows.append([n, *r])
        n += 1
    np.savez(out, boxes=np.array(rows, np.float32).reshape(-1, 7), fps=fps, frames=n, width=w, height=h)
    return clip.name, n, len(rows)


if __name__ == "__main__":
    model, clips, out = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3])
    out.mkdir(parents=True, exist_ok=True)
    jobs = [(model, c, out / (c.stem + ".npz")) for c in sorted(clips.glob("*.mp4"))
            if not c.name.endswith(".part.mp4") and not (out / (c.stem + ".npz")).exists()]
    with ProcessPoolExecutor(14) as ex:
        for name, n, k in ex.map(run, jobs):
            print(f"{name}: {n} frames, {k} boxes", flush=True)

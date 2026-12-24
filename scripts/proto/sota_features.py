"""Per frame: penis outline (SAM 2.1, prompted by the detector box) and lip/hand keypoints (RTMW).

    A venv with onnxruntime-gpu[cuda,cudnn] (rtmlib's CPU onnxruntime overridden away), rtmlib,
    torch, torchvision, pillow, transformers, numpy, scipy, opencv-python-headless.
Writes ROOT/sota/<key>.npz.
"""
import hashlib
import json
import os
import sys
import time

import cv2
import numpy as np
import torch

sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts')
sys.path.insert(0, '/home/brianklam/Projects/Funscripts/pulsar/scripts/proto')
import score as S  # noqa: E402
from signals import C, ROOT, track  # noqa: E402

MW, MH = 160, 90  # stored mask size
SAM = os.environ.get('SAM', 'facebook/sam2.1-hiera-small')


def frames(clip):
    cap, out = cv2.VideoCapture(clip), []
    while True:
        ok, f = cap.read()
        if not ok:
            return out
        out.append(f)


def outline_stats(mask):
    """Shaft axis (pointing up the frame), centroid, visible extent along the axis, area."""
    ys, xs = np.nonzero(mask)
    if len(xs) < 20:
        return [np.nan] * 8
    h, w = mask.shape
    pts = np.c_[xs / w, ys / h]
    c = pts.mean(0)
    u, s, vt = np.linalg.svd(pts - c, full_matrices=False)
    ax = vt[0] if vt[0][1] < 0 else -vt[0]  # tip end is the upper end
    proj = (pts - c) @ ax
    lo, hi = np.percentile(proj, [3, 97])
    return [ax[0], ax[1], c[0], c[1], lo, hi, len(xs) / (w * h), s[1] / max(s[0], 1e-9)]


def main():
    import onnxruntime
    onnxruntime.preload_dlls()  # CUDA libraries from the nvidia wheels
    from transformers import Sam2Model, Sam2Processor
    from rtmlib import Wholebody
    dev = 'cuda'
    model = Sam2Model.from_pretrained(SAM, torch_dtype=torch.bfloat16).to(dev).eval()
    proc = Sam2Processor.from_pretrained(SAM)
    body = Wholebody(mode='performance', backend='onnxruntime', device='cuda')
    os.makedirs(ROOT + 'sota', exist_ok=True)
    refs = json.load(open('/mnt/4tb/artifacts/Funscripts/keep/score/references.json'))['videos']
    for ref in refs:
        for start in S.clips(S.load(ref['script']), 3, 60):
            key = hashlib.sha256(f"{ref['video']}|{start}|60".encode()).hexdigest()[:12]
            out = ROOT + f'sota/{key}.npz'
            if os.path.exists(out):
                continue
            began = time.time()
            d = np.load(ROOT + 'detections/' + key + '.npz')
            boxes, n = d['boxes'], int(d['frames'])
            penis = track(boxes, n, C['penis'])
            imgs = frames(ROOT + 'clips/' + key + '.mp4')[:n]
            H, W = imgs[0].shape[:2]
            stats = np.full((n, 8), np.nan, np.float32)
            masks = np.zeros((n, MH, MW), bool)
            todo = [f for f in range(len(imgs)) if not np.isnan(penis[f, 0])]
            for i in range(0, len(todo), 16):
                fs = todo[i:i + 16]
                rgb = [cv2.cvtColor(imgs[f], cv2.COLOR_BGR2RGB) for f in fs]
                bx = [[(penis[f] * [W, H, W, H]).tolist()] for f in fs]
                inp = proc(images=rgb, input_boxes=bx, return_tensors='pt').to(dev)
                with torch.no_grad(), torch.autocast('cuda', dtype=torch.bfloat16):
                    o = model(**inp, multimask_output=False)
                ms = proc.post_process_masks(o.pred_masks.float().cpu(), inp['original_sizes'].cpu())
                for f, m in zip(fs, ms):
                    m = m[0, 0].numpy().astype(np.uint8)
                    small = cv2.resize(m, (MW, MH), interpolation=cv2.INTER_NEAREST).astype(bool)
                    masks[f] = small
                    stats[f] = outline_stats(m[::2, ::2])
            kps = np.full((n, 133, 3), np.nan, np.float32)
            for f in range(len(imgs)):
                k, s = body(imgs[f])
                if len(k):
                    best = int(np.argmax(s.mean(1)))
                    kps[f, :, :2] = k[best] / [W, H]
                    kps[f, :, 2] = s[best]
            np.savez_compressed(out, stats=stats, masks=np.packbits(masks, axis=-1), kps=kps, n=n)
            print(f"{ref['name'][:14]:14} {start / 60:5.1f}m  {len(todo)} outlined  {time.time() - began:5.0f}s", flush=True)


if __name__ == '__main__':
    main()

//! Stroke positions from anatomy boxes and the motion next to them.
//!
//! Classes follow the FunGen detector order (penis, glans, pussy, butt, anus,
//! breast, navel, hand, face, foot). Each frame records the penis box, the
//! partner boxes nearest to it and the vertical motion inside them. After the
//! last frame, each stretch of video takes the signal that fits it best: the
//! position of a body touching the penis (breasts, pussy, butt) when that
//! repeats clearly, otherwise the motion around the penis. The dense flow is
//! the old Pulsar tracker's Lucas-Kanade solver.

pub const PENIS: u32 = 0;
pub const PUSSY: u32 = 2;
pub const BUTT: u32 = 3;
pub const ANUS: u32 = 4;
pub const BREAST: u32 = 5;
pub const HAND: u32 = 7;
pub const FACE: u32 = 8;
/// Bodies that can be on the penis, in the order they are stored.
pub const PARTNERS: [u32; 6] = [FACE, HAND, PUSSY, BUTT, ANUS, BREAST];
/// Partners whose own position is a stroke (they slide along the penis).
const SLIDING: [u32; 4] = [PUSSY, BUTT, ANUS, BREAST];
const MIN_SCORE: f32 = 0.3;
const WINDOW_S: f64 = 8.0;
/// Share of a window's frames that must show a penis for the window to count as on screen.
/// Measured 2026-12-24 by holding GoblinScript's scripts still outside it: at 10% nothing in
/// the 18 scored clips is held and the still stretches with invented motion halve (14 to 7
/// of 20); at 30% (the stroke rule above) real strokes are held where the detector misses
/// the penis (filmed 68.2 to 66.3, drawn 47.1 to 34.3).
const ON_SCREEN_SHARE: f64 = 0.1;

#[derive(Clone, Copy, Debug)]
pub struct ContactBox {
    pub class: u32,
    pub score: f32,
    /// x1, y1, x2, y2 as fractions of the frame.
    pub bbox: [f32; 4],
}

#[derive(Clone, Debug, Default)]
struct Frame {
    time_s: f64,
    penis: Option<[f32; 4]>,
    partners: [Option<[f32; 4]>; 6],
    penis_flow: Option<f32>,
    partner_flow: [Option<f32>; 6],
}

/// Collects one video's frames, then turns them into positions.
#[derive(Default)]
pub struct ContactMotion {
    frames: Vec<Frame>,
    previous: Option<(Vec<u8>, usize, usize)>,
}

impl ContactMotion {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Add a frame: its time, grayscale pixels (row-major) and the detector's boxes.
    pub fn push(
        &mut self,
        time_s: f64,
        gray: &[u8],
        width: usize,
        height: usize,
        boxes: &[ContactBox],
        cut: bool,
    ) {
        let penis = best(boxes, PENIS, None);
        let mut frame = Frame {
            time_s,
            penis,
            ..Frame::default()
        };
        for (i, class) in PARTNERS.iter().enumerate() {
            frame.partners[i] = best(boxes, *class, penis);
        }
        let (small, sw, sh) = half(gray, width, height);
        if let Some((prev, pw, ph)) = &self.previous {
            if !cut && *pw == sw && *ph == sh {
                let wants = penis.is_some() || frame.partners.iter().any(Option::is_some);
                if wants {
                    let flow = dense_flow(prev, &small, sw, sh);
                    let base = median_v(&flow);
                    frame.penis_flow = penis.and_then(|b| {
                        let w = b[2] - b[0];
                        region_v(&flow, [b[0] - w * 0.5, b[1], b[2] + w * 0.5, b[3]], base)
                    });
                    for i in 0..PARTNERS.len() {
                        frame.partner_flow[i] = frame.partners[i].and_then(|b| region_v(&flow, b, base));
                    }
                }
            }
        }
        self.previous = Some((small, sw, sh));
        self.frames.push(frame);
    }

    /// Whether any frame had something to follow.
    pub fn has_evidence(&self) -> bool {
        self.frames
            .iter()
            .any(|f| f.penis.is_some() || f.partners.iter().any(Option::is_some))
    }

    /// One position (0-1, 1 = top) per pushed frame.
    pub fn positions(&self) -> Vec<f64> {
        self.motion().0
    }

    /// Positions, and per frame whether there is motion. Stretches without a penis on screen
    /// get none: they hold still at the middle.
    pub fn motion(&self) -> (Vec<f64>, Vec<bool>) {
        let n = self.frames.len();
        if n < 4 {
            return (vec![0.5; n], vec![false; n]);
        }
        let span = self.frames[n - 1].time_s - self.frames[0].time_s;
        let fps = if span > 0.0 { (n - 1) as f64 / span } else { 30.0 };
        let mut cands: Vec<Candidate> = Vec::new();
        let penis_seen: Vec<bool> = self.frames.iter().map(|f| f.penis.is_some()).collect();
        if let Some(c) = Candidate::flow(Kind::PenisFlow, self.frames.iter().map(|f| f.penis_flow), fps) {
            cands.push(c);
        }
        let mut touching: Vec<(usize, Vec<bool>)> = Vec::new();
        for i in 0..PARTNERS.len() {
            let seen: Vec<bool> = self.frames.iter().map(|f| f.partners[i].is_some()).collect();
            if fraction(&seen) < 0.2 {
                continue;
            }
            let y = self.frames.iter().map(|f| f.partners[i].map(|b| -(b[1] + b[3]) / 2.0));
            if let Some(c) = Candidate::level(Kind::PartnerY(i), y, fps) {
                cands.push(c);
            }
            if let Some(c) = Candidate::flow(Kind::PartnerFlow(i), self.frames.iter().map(|f| f.partner_flow[i]), fps) {
                cands.push(c);
            }
            touching.push((
                i,
                self.frames
                    .iter()
                    .map(|f| matches!((f.penis, f.partners[i]), (Some(a), Some(b)) if touches(a, b)))
                    .collect(),
            ));
        }
        let win = ((WINDOW_S * fps) as usize).clamp(8, n);
        let hop = (win / 2).max(1);
        let mut acc = vec![0.0; n];
        let mut weight = vec![0.0; n];
        let mut s = 0;
        loop {
            let e = (s + win).min(n);
            let score = |c: &Candidate| quality(&c.y[s..e], fps) * fraction(&c.seen[s..e]);
            let mut pick = cands
                .iter()
                .find(|c| c.kind == Kind::PenisFlow)
                .filter(|_| fraction(&penis_seen[s..e]) > 0.3);
            if let Some(current) = pick {
                let top = touching
                    .iter()
                    .map(|(i, t)| (*i, fraction(&t[s..e])))
                    .max_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((i, share)) = top {
                    if share > 0.3 && SLIDING.contains(&PARTNERS[i]) {
                        if let Some(c) = cands.iter().find(|c| c.kind == Kind::PartnerY(i)) {
                            if score(c) >= score(current) {
                                pick = Some(c);
                            }
                        }
                    }
                }
            }
            if let Some(c) = pick {
                let part = &c.y[s..e];
                let rms = (part.iter().map(|v| v * v).sum::<f64>() / part.len() as f64).sqrt() + 1e-9;
                let len = e - s;
                for (k, v) in part.iter().enumerate() {
                    let h = hann(k, len);
                    acc[s + k] += v / rms * h;
                    weight[s + k] += h;
                }
            }
            if e == n {
                break;
            }
            s += hop;
        }
        let y: Vec<f64> = acc.iter().zip(&weight).map(|(a, w)| a / w.max(0.05)).collect();
        let k = ((2.0 * fps) as usize).max(1);
        let power: Vec<f64> = y.iter().map(|v| v * v).collect();
        let env = moving_average(&power, k);
        let pos: Vec<f64> = y
            .iter()
            .zip(env)
            .map(|(v, p)| {
                let scale = p.sqrt() * std::f64::consts::SQRT_2;
                if scale < 1e-9 {
                    0.5
                } else {
                    (0.5 + 0.45 * v / scale).clamp(0.0, 1.0)
                }
            })
            .collect();
        let times: Vec<f64> = self.frames.iter().map(|f| f.time_s).collect();
        (steady_strokes(&times, &pos, MIN_STROKE), self.penis_on_screen())
    }

    /// Per frame, whether a penis is on screen: 8 s windows (half overlapping) where one is
    /// seen in [`ON_SCREEN_SHARE`] of the frames, Hann-weighted. The weight is taken against
    /// the windows' coverage, so the first and last second of a video are judged like the rest.
    pub fn penis_on_screen(&self) -> Vec<bool> {
        let n = self.frames.len();
        if n < 4 {
            return vec![false; n];
        }
        let span = self.frames[n - 1].time_s - self.frames[0].time_s;
        let fps = if span > 0.0 { (n - 1) as f64 / span } else { 30.0 };
        let seen: Vec<bool> = self.frames.iter().map(|f| f.penis.is_some()).collect();
        let win = ((WINDOW_S * fps) as usize).clamp(8, n);
        let hop = (win / 2).max(1);
        let (mut on, mut cover) = (vec![0.0; n], vec![0.0; n]);
        let mut s = 0;
        loop {
            let e = (s + win).min(n);
            let counts = fraction(&seen[s..e]) > ON_SCREEN_SHARE;
            for k in 0..e - s {
                // Offset by half a frame so no frame, the first included, gets zero weight.
                let h = (std::f64::consts::PI * (k as f64 + 0.5) / (e - s) as f64).sin().powi(2);
                cover[s + k] += h;
                if counts {
                    on[s + k] += h;
                }
            }
            if e == n {
                break;
            }
            s += hop;
        }
        on.iter().zip(&cover).map(|(w, c)| w / c.max(1e-9) > 0.25).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    PenisFlow,
    PartnerFlow(usize),
    PartnerY(usize),
}

struct Candidate {
    kind: Kind,
    /// Band-passed signal, one value per frame.
    y: Vec<f64>,
    seen: Vec<bool>,
}

impl Candidate {
    /// Vertical motion per frame; image y points down, so the position is minus its sum.
    fn flow(kind: Kind, values: impl Iterator<Item = Option<f32>>, fps: f64) -> Option<Self> {
        let (filled, seen) = fill(values)?;
        let mut total = 0.0;
        let level: Vec<f64> = filled
            .iter()
            .map(|v| {
                total -= v;
                total
            })
            .collect();
        Some(Self { kind, y: band(&level, fps), seen })
    }

    fn level(kind: Kind, values: impl Iterator<Item = Option<f32>>, fps: f64) -> Option<Self> {
        let (filled, seen) = fill(values)?;
        Some(Self { kind, y: band(&filled, fps), seen })
    }
}

/// Fill gaps by straight lines; None when under a fifth of frames have a value.
fn fill(values: impl Iterator<Item = Option<f32>>) -> Option<(Vec<f64>, Vec<bool>)> {
    let raw: Vec<Option<f64>> = values.map(|v| v.map(f64::from)).collect();
    let seen: Vec<bool> = raw.iter().map(Option::is_some).collect();
    if fraction(&seen) < 0.2 {
        return None;
    }
    let known: Vec<(usize, f64)> = raw.iter().enumerate().filter_map(|(i, v)| v.map(|v| (i, v))).collect();
    let mut out = vec![0.0; raw.len()];
    let mut j = 0;
    for (i, slot) in out.iter_mut().enumerate() {
        while j + 1 < known.len() && known[j + 1].0 <= i {
            j += 1;
        }
        let (i0, v0) = known[j];
        *slot = if i <= i0 || j + 1 == known.len() {
            v0
        } else {
            let (i1, v1) = known[j + 1];
            v0 + (v1 - v0) * (i - i0) as f64 / (i1 - i0) as f64
        };
    }
    Some((out, seen))
}

fn fraction(flags: &[bool]) -> f64 {
    if flags.is_empty() {
        0.0
    } else {
        flags.iter().filter(|f| **f).count() as f64 / flags.len() as f64
    }
}

/// Smallest stroke kept, as a share of full travel; smaller back-and-forth moves are noise.
pub const MIN_STROKE: f64 = 0.15;

/// Drop reversals smaller than `min`: a turn counts only once the signal has moved `min`
/// back from its last extreme. The kept turning points are joined by straight lines.
pub fn smooth_reversals(times: &[f64], pos: &[f64], min: f64) -> Vec<f64> {
    if pos.len() < 3 || times.len() != pos.len() {
        return pos.to_vec();
    }
    let keep = reversal_points(pos, min);
    let values: Vec<f64> = keep.iter().map(|&i| pos[i]).collect();
    connect(times, &keep, &values)
}

/// Half-strokes in a row before a rhythm counts as steady.
pub const STEADY_MIN: usize = 6;

/// Like [`smooth_reversals`], and a steady rhythm keeps one stroke: in a run of at least
/// [`STEADY_MIN`] half-strokes whose length and size stay near the run's median, every top
/// takes the run's median top and every bottom its median bottom. Only a real change of
/// rhythm or depth ends a run, so the stroke holds until the motion itself changes.
pub fn steady_strokes(times: &[f64], pos: &[f64], min: f64) -> Vec<f64> {
    if pos.len() < 3 || times.len() != pos.len() {
        return pos.to_vec();
    }
    let keep = reversal_points(pos, min);
    let mut values: Vec<f64> = keep.iter().map(|&i| pos[i]).collect();
    let m = keep.len();
    let mut s = 0;
    while s + 1 < m {
        let mut e = s + 1;
        let mut durs = vec![times[keep[e]] - times[keep[s]]];
        let mut amps = vec![(pos[keep[e]] - pos[keep[s]]).abs()];
        while e + 1 < m {
            let d = times[keep[e + 1]] - times[keep[e]];
            let a = (pos[keep[e + 1]] - pos[keep[e]]).abs();
            let (md, ma) = (median(&durs), median(&amps));
            if d < 0.65 * md || d > 1.5 * md || a < 0.6 * ma || a > 1.6 * ma {
                break;
            }
            durs.push(d);
            amps.push(a);
            e += 1;
        }
        if e - s >= STEADY_MIN {
            let top = |j: usize| {
                let next = if j < e { pos[keep[j + 1]] } else { pos[keep[j - 1]] };
                pos[keep[j]] > next
            };
            let tops: Vec<f64> = (s..=e).filter(|&j| top(j)).map(|j| pos[keep[j]]).collect();
            let bottoms: Vec<f64> = (s..=e).filter(|&j| !top(j)).map(|j| pos[keep[j]]).collect();
            let (hi, lo) = (median(&tops), median(&bottoms));
            for j in s..=e {
                values[j] = if top(j) { hi } else { lo };
            }
        }
        s = e;
    }
    connect(times, &keep, &values)
}

fn median(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Indices of the turning points that survive [`smooth_reversals`], plus both ends.
fn reversal_points(pos: &[f64], min: f64) -> Vec<usize> {
    let n = pos.len();
    let mut keep = vec![0];
    let mut ext = 0;
    let mut dir = 0.0_f64;
    for i in 1..n {
        let d = pos[i] - pos[ext];
        if dir == 0.0 {
            if d.abs() >= min {
                dir = d.signum();
                ext = i;
            } else if d.abs() > 0.0 && (pos[i] - pos[0]).abs() >= (pos[ext] - pos[0]).abs() {
                ext = i;
            }
        } else if d * dir >= 0.0 {
            ext = i;
        } else if -d * dir >= min {
            keep.push(ext);
            dir = -dir;
            ext = i;
        }
    }
    keep.push(ext);
    keep.push(n - 1);
    keep.dedup();
    keep
}

/// Straight lines between the points `keep[j]` placed at `values[j]`, sampled at every time.
fn connect(times: &[f64], keep: &[usize], values: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(times.len());
    let mut j = 0;
    for i in 0..times.len() {
        while j + 1 < keep.len() - 1 && keep[j + 1] <= i {
            j += 1;
        }
        let (a, b) = (j, (j + 1).min(keep.len() - 1));
        let (ta, tb) = (times[keep[a]], times[keep[b]]);
        if b == a || tb <= ta {
            out.push(values[a]);
        } else {
            let f = ((times[i] - ta) / (tb - ta)).clamp(0.0, 1.0);
            out.push(values[a] + (values[b] - values[a]) * f);
        }
    }
    out
}

fn hann(k: usize, len: usize) -> f64 {
    if len < 2 {
        1.0
    } else {
        0.5 - 0.5 * (2.0 * std::f64::consts::PI * k as f64 / (len - 1) as f64).cos()
    }
}

/// Centered moving average, shrinking at the ends.
fn moving_average(x: &[f64], k: usize) -> Vec<f64> {
    let mut prefix = vec![0.0; x.len() + 1];
    for (i, v) in x.iter().enumerate() {
        prefix[i + 1] = prefix[i] + v;
    }
    let half = k / 2;
    (0..x.len())
        .map(|i| {
            let a = i.saturating_sub(half);
            let b = (i + half + 1).min(x.len());
            (prefix[b] - prefix[a]) / (b - a) as f64
        })
        .collect()
}

/// Keep 0.5-5 Hz: second-order Butterworth high- and low-pass, run forwards and
/// backwards so strokes are not delayed.
fn band(x: &[f64], fps: f64) -> Vec<f64> {
    let high = biquad(0.5, fps, true);
    let low = biquad(5.0_f64.min(fps * 0.45), fps, false);
    filtfilt(&filtfilt(x, high), low)
}

/// RBJ cookbook biquad coefficients (b0, b1, b2, a1, a2), Q = 1/sqrt(2).
fn biquad(cutoff: f64, fps: f64, high: bool) -> [f64; 5] {
    let w = 2.0 * std::f64::consts::PI * cutoff / fps;
    let (sin, cos) = w.sin_cos();
    let alpha = sin / std::f64::consts::SQRT_2;
    let a0 = 1.0 + alpha;
    let (b0, b1) = if high {
        ((1.0 + cos) / 2.0, -(1.0 + cos))
    } else {
        ((1.0 - cos) / 2.0, 1.0 - cos)
    };
    [b0 / a0, b1 / a0, b0 / a0, -2.0 * cos / a0, (1.0 - alpha) / a0]
}

fn filtfilt(x: &[f64], c: [f64; 5]) -> Vec<f64> {
    let n = x.len();
    if n < 2 {
        return x.to_vec();
    }
    // Odd extension at both ends to settle the filter before real samples.
    let pad = (n - 1).min(64);
    let mut ext = Vec::with_capacity(n + 2 * pad);
    ext.extend((1..=pad).rev().map(|i| 2.0 * x[0] - x[i]));
    ext.extend_from_slice(x);
    ext.extend((1..=pad).map(|i| 2.0 * x[n - 1] - x[n - 1 - i]));
    let run = |v: &mut Vec<f64>| {
        let (mut x1, mut x2, mut y1, mut y2) = (v[0], v[0], v[0], v[0]);
        let gain = (c[0] + c[1] + c[2]) / (1.0 + c[3] + c[4]);
        if gain.abs() < 1e-9 {
            y1 = 0.0;
            y2 = 0.0;
        } else {
            y1 *= gain;
            y2 *= gain;
        }
        for s in v.iter_mut() {
            let x0 = *s;
            let y0 = c[0] * x0 + c[1] * x1 + c[2] * x2 - c[3] * y1 - c[4] * y2;
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
            *s = y0;
        }
    };
    run(&mut ext);
    ext.reverse();
    run(&mut ext);
    ext.reverse();
    ext[pad..pad + n].to_vec()
}

/// How clearly a stretch repeats: its highest autocorrelation at a 0.2-2.5 s lag.
fn quality(y: &[f64], fps: f64) -> f64 {
    let n = y.len();
    let mean = y.iter().sum::<f64>() / n.max(1) as f64;
    let c: Vec<f64> = y.iter().map(|v| v - mean).collect();
    let zero: f64 = c.iter().map(|v| v * v).sum();
    if zero < 1e-12 {
        return 0.0;
    }
    let lo = ((0.2 * fps) as usize).max(1);
    let hi = ((2.5 * fps) as usize).min(n.saturating_sub(1));
    (lo..hi)
        .map(|lag| c[..n - lag].iter().zip(&c[lag..]).map(|(a, b)| a * b).sum::<f64>() / zero)
        .fold(0.0, f64::max)
}

/// The most confident box of a class, or the one nearest `near` when given.
fn best(boxes: &[ContactBox], class: u32, near: Option<[f32; 4]>) -> Option<[f32; 4]> {
    let center = |b: &[f32; 4]| ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0);
    let candidates = boxes.iter().filter(|b| b.class == class && b.score > MIN_SCORE);
    match near {
        Some(n) => {
            let (nx, ny) = center(&n);
            candidates
                .min_by(|a, b| {
                    let (ax, ay) = center(&a.bbox);
                    let (bx, by) = center(&b.bbox);
                    ((ax - nx).powi(2) + (ay - ny).powi(2)).total_cmp(&((bx - nx).powi(2) + (by - ny).powi(2)))
                })
                .map(|b| b.bbox)
        }
        None => candidates.max_by(|a, b| a.score.total_cmp(&b.score)).map(|b| b.bbox),
    }
}

/// Do two boxes overlap, with `a` grown by a fifth of its size.
fn touches(a: [f32; 4], b: [f32; 4]) -> bool {
    let (w, h) = ((a[2] - a[0]) * 0.2, (a[3] - a[1]) * 0.2);
    a[0] - w < b[2] && b[0] < a[2] + w && a[1] - h < b[3] && b[1] < a[3] + h
}

/// Half-size grayscale by 2x2 averaging.
fn half(gray: &[u8], width: usize, height: usize) -> (Vec<u8>, usize, usize) {
    let (w, h) = (width / 2, height / 2);
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let i = 2 * y * width + 2 * x;
            let s = u16::from(gray[i]) + u16::from(gray[i + 1]) + u16::from(gray[i + width]) + u16::from(gray[i + width + 1]);
            out[y * w + x] = (s / 4) as u8;
        }
    }
    (out, w, h)
}

pub struct FlowField {
    pub width: usize,
    pub height: usize,
    pub u: Vec<f32>,
    pub v: Vec<f32>,
}

/// Dense Lucas-Kanade flow, 7x7 window, refined coarse to fine over three
/// levels so fast strokes are not lost (the old Pulsar tracker's solver, plus a pyramid).
pub fn dense_flow(p0: &[u8], p1: &[u8], width: usize, height: usize) -> FlowField {
    let size = width * height;
    let mut field = FlowField { width, height, u: vec![0.0; size], v: vec![0.0; size] };
    if width < 12 || height < 12 || p0.len() < size || p1.len() < size {
        return field;
    }
    let mut a = vec![(p0[..size].iter().map(|&p| f32::from(p)).collect::<Vec<_>>(), width, height)];
    let mut b = vec![(p1[..size].iter().map(|&p| f32::from(p)).collect::<Vec<_>>(), width, height)];
    for _ in 0..2 {
        let (img, w, h) = a.last().unwrap();
        let next = down(img, *w, *h);
        let (img, w, h) = b.last().unwrap();
        let other = down(img, *w, *h);
        a.push(next);
        b.push(other);
    }
    let (_, cw, ch) = a[a.len() - 1];
    let (mut u, mut v) = (vec![0.0f32; cw * ch], vec![0.0f32; cw * ch]);
    for level in (0..a.len()).rev() {
        let (img0, w, h) = &a[level];
        let (img1, _, _) = &b[level];
        if level + 1 < a.len() {
            let (_, pw, ph) = &a[level + 1];
            (u, v) = up(&u, &v, *pw, *ph, *w, *h);
        }
        for _ in 0..2 {
            lk_step(img0, img1, *w, *h, &mut u, &mut v);
        }
    }
    field.u = u;
    field.v = v;
    field
}

fn down(img: &[f32], w: usize, h: usize) -> (Vec<f32>, usize, usize) {
    let (nw, nh) = (w / 2, h / 2);
    let mut out = vec![0.0; nw * nh];
    for y in 0..nh {
        for x in 0..nw {
            let i = 2 * y * w + 2 * x;
            out[y * nw + x] = (img[i] + img[i + 1] + img[i + w] + img[i + w + 1]) * 0.25;
        }
    }
    (out, nw, nh)
}

fn up(u: &[f32], v: &[f32], w: usize, h: usize, nw: usize, nh: usize) -> (Vec<f32>, Vec<f32>) {
    let (mut uu, mut vv) = (vec![0.0; nw * nh], vec![0.0; nw * nh]);
    for y in 0..nh {
        for x in 0..nw {
            let i = (y / 2).min(h - 1) * w + (x / 2).min(w - 1);
            uu[y * nw + x] = u[i] * 2.0;
            vv[y * nw + x] = v[i] * 2.0;
        }
    }
    (uu, vv)
}

fn sample(img: &[f32], w: usize, h: usize, x: f32, y: f32) -> f32 {
    let x = x.clamp(0.0, (w - 1) as f32);
    let y = y.clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let top = img[y0 * w + x0] * (1.0 - fx) + img[y0 * w + x1] * fx;
    let bottom = img[y1 * w + x0] * (1.0 - fx) + img[y1 * w + x1] * fx;
    top * (1.0 - fy) + bottom * fy
}

/// One Lucas-Kanade update of (u, v) against `p1` warped by the current flow.
fn lk_step(p0: &[f32], p1: &[f32], width: usize, height: usize, u: &mut [f32], v: &mut [f32]) {
    let size = width * height;
    let mut warped = vec![0.0f32; size];
    for y in 0..height {
        for x in 0..width {
            let i = y * width + x;
            warped[i] = sample(p1, width, height, x as f32 + u[i], y as f32 + v[i]);
        }
    }
    // Products of gradients: xx, xy, yy, xt, yt.
    let mut prod = vec![[0.0f32; 5]; size];
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let i = y * width + x;
            let ix = (p0[i + 1] - p0[i - 1] + warped[i + 1] - warped[i - 1]) * 0.25;
            let iy = (p0[i + width] - p0[i - width] + warped[i + width] - warped[i - width]) * 0.25;
            let it = warped[i] - p0[i];
            prod[i] = [ix * ix, ix * iy, iy * iy, ix * it, iy * it];
        }
    }
    let r = 3usize;
    let mut horizontal = vec![[0.0f32; 5]; size];
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let (a, b) = (x.saturating_sub(r).max(1), (x + r).min(width - 2));
            let mut s = [0.0f32; 5];
            for k in a..=b {
                for (acc, p) in s.iter_mut().zip(prod[y * width + k]) {
                    *acc += p;
                }
            }
            horizontal[y * width + x] = s;
        }
    }
    let lambda = 0.05f32;
    for y in 1..height - 1 {
        let (a, b) = (y.saturating_sub(r).max(1), (y + r).min(height - 2));
        for x in 1..width - 1 {
            let mut s = [0.0f32; 5];
            for ny in a..=b {
                for (acc, p) in s.iter_mut().zip(horizontal[ny * width + x]) {
                    *acc += p;
                }
            }
            let (sxx, sxy, syy, sxt, syt) = (s[0] + lambda, s[1], s[2] + lambda, s[3], s[4]);
            let det = sxx * syy - sxy * sxy;
            if det.abs() > 1e-6 {
                let i = y * width + x;
                u[i] = (u[i] - (syy * sxt - sxy * syt) / det).clamp(-30.0, 30.0);
                v[i] = (v[i] - (-sxy * sxt + sxx * syt) / det).clamp(-30.0, 30.0);
            }
        }
    }
}

/// Median vertical flow over a sparse grid: the camera's own motion.
fn median_v(flow: &FlowField) -> f32 {
    let mut values: Vec<f32> = flow.v.iter().step_by(7).copied().collect();
    if values.is_empty() {
        return 0.0;
    }
    let mid = values.len() / 2;
    *values.select_nth_unstable_by(mid, f32::total_cmp).1
}

/// Mean vertical flow inside a box (fractions of the frame), minus `base`.
fn region_v(flow: &FlowField, b: [f32; 4], base: f32) -> Option<f32> {
    let to = |v: f32, n: usize| ((v.clamp(0.0, 1.0)) * n as f32) as usize;
    let (x1, x2) = (to(b[0], flow.width), to(b[2], flow.width));
    let (y1, y2) = (to(b[1], flow.height), to(b[3], flow.height));
    if x2 < x1 + 2 || y2 < y1 + 2 {
        return None;
    }
    let mut sum = 0.0;
    for y in y1..y2 {
        sum += flow.v[y * flow.width + x1..y * flow.width + x2].iter().sum::<f32>();
    }
    Some(sum / ((x2 - x1) * (y2 - y1)) as f32 - base)
}

#[cfg(test)]
mod tests {
    #[test]
    fn drops_small_reversals_and_keeps_strokes() {
        let times: Vec<f64> = (0..300).map(|i| i as f64 / 30.0).collect();
        let pos: Vec<f64> = times
            .iter()
            .enumerate()
            .map(|(i, t)| 0.5 + 0.4 * (t * std::f64::consts::TAU).sin() + if i % 2 == 0 { 0.04 } else { -0.04 })
            .collect();
        let out = super::smooth_reversals(&times, &pos, super::MIN_STROKE);
        let turns = out.windows(3).filter(|w| (w[1] - w[0]) * (w[2] - w[1]) < 0.0).count();
        assert!((18..=22).contains(&turns), "{turns} turns");
    }

    #[test]
    fn steady_rhythm_keeps_one_stroke_and_a_new_depth_starts_a_new_one() {
        // 1.2 strokes a second; depth wobbles stroke to stroke, then gets much shallower at 10 s.
        let times: Vec<f64> = (0..600).map(|i| f64::from(i) / 30.0).collect();
        let pos: Vec<f64> = times
            .iter()
            .map(|t| {
                let wobble = [0.36, 0.44, 0.40, 0.33, 0.45, 0.38][(t * 2.4) as usize % 6];
                let size = if *t < 10.0 { wobble } else { 0.15 };
                0.5 + size * (t * 1.2 * std::f64::consts::TAU).sin()
            })
            .collect();
        let out = super::steady_strokes(&times, &pos, 0.15);
        let peaks = |a: f64, b: f64| -> Vec<f64> {
            (1..out.len() - 1)
                .filter(|&i| times[i] > a && times[i] < b && out[i] > out[i - 1] && out[i] >= out[i + 1])
                .map(|i| out[i])
                .collect()
        };
        let early = peaks(0.5, 9.5);
        assert!(early.len() >= 8 && early.iter().all(|p| (p - early[0]).abs() < 1e-9), "{early:?}");
        let late = peaks(11.0, 19.5);
        assert!(late.iter().all(|p| *p < 0.7), "{late:?}");
    }

    use super::*;

    #[test]
    fn follows_a_box_moving_up_and_down() {
        let (w, h) = (64usize, 64usize);
        let mut motion = ContactMotion::new();
        for f in 0..300 {
            let t = f as f64 / 30.0;
            let y = 0.4 + 0.1 * (2.0 * std::f64::consts::PI * 1.5 * t).sin();
            let boxes = [
                ContactBox { class: PENIS, score: 0.9, bbox: [0.4, 0.5, 0.6, 0.9] },
                ContactBox { class: PUSSY, score: 0.9, bbox: [0.35, y as f32 - 0.1, 0.65, y as f32 + 0.1] },
            ];
            motion.push(t, &vec![128u8; w * h], w, h, &boxes, false);
        }
        let p = motion.positions();
        let truth: Vec<f64> = (0..300).map(|f| -(2.0 * std::f64::consts::PI * 1.5 * f as f64 / 30.0).sin()).collect();
        let mean = p.iter().sum::<f64>() / p.len() as f64;
        let corr: f64 = p.iter().zip(&truth).map(|(a, b)| (a - mean) * b).sum();
        assert!(corr > 0.0, "box moving down should move the position down");
    }
}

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
        let n = self.frames.len();
        if n < 4 {
            return vec![0.5; n];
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
            if pick.is_none() {
                pick = cands
                    .iter()
                    .map(|c| (c, score(c)))
                    .filter(|(_, q)| *q > 0.05)
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(c, _)| c);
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
        y.iter()
            .zip(env)
            .map(|(v, p)| {
                let scale = p.sqrt() * std::f64::consts::SQRT_2;
                if scale < 1e-9 {
                    0.5
                } else {
                    (0.5 + 0.45 * v / scale).clamp(0.0, 1.0)
                }
            })
            .collect()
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

/// Keep roughly 0.5-5 Hz: remove the 2 s average, then smooth over 0.1 s.
fn band(x: &[f64], fps: f64) -> Vec<f64> {
    let slow = moving_average(x, ((2.0 * fps) as usize).max(3));
    let fast: Vec<f64> = x.iter().zip(slow).map(|(v, s)| v - s).collect();
    moving_average(&fast, ((0.1 * fps) as usize).max(1))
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

/// Dense Lucas-Kanade flow with a 7x7 window (from the old Pulsar tracker).
pub fn dense_flow(p0: &[u8], p1: &[u8], width: usize, height: usize) -> FlowField {
    let size = width * height;
    let mut field = FlowField { width, height, u: vec![0.0; size], v: vec![0.0; size] };
    if width < 3 || height < 3 || p0.len() < size || p1.len() < size {
        return field;
    }
    // Products of gradients: xx, xy, yy, xt, yt.
    let mut prod = vec![[0.0f32; 5]; size];
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let i = y * width + x;
            let g = |p: &[u8], a: usize, b: usize| f32::from(p[a]) - f32::from(p[b]);
            let ix = (g(p0, i + 1, i - 1) + g(p1, i + 1, i - 1)) * 0.25;
            let iy = (g(p0, i + width, i - width) + g(p1, i + width, i - width)) * 0.25;
            let it = f32::from(p1[i]) - f32::from(p0[i]);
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
                for (acc, v) in s.iter_mut().zip(prod[y * width + k]) {
                    *acc += v;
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
                for (acc, v) in s.iter_mut().zip(horizontal[ny * width + x]) {
                    *acc += v;
                }
            }
            let (sxx, sxy, syy, sxt, syt) = (s[0] + lambda, s[1], s[2] + lambda, s[3], s[4]);
            let det = sxx * syy - sxy * sxy;
            if det.abs() > 1e-6 {
                let i = y * width + x;
                field.u[i] = (-(syy * sxt - sxy * syt) / det).clamp(-30.0, 30.0);
                field.v[i] = (-(-sxy * sxt + sxx * syt) / det).clamp(-30.0, 30.0);
            }
        }
    }
    field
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

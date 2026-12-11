//! Replay saved detector boxes through ContactMotion, to compare with the prototype.
//!     contact_replay CLIP.mp4 BOXES.json OUT.funscript [HOLD]
//! BOXES.json: {"fps": f, "frames": n, "boxes": [[frame, class, score, x1, y1, x2, y2], ...]}
use pulsar_core::contact_motion::{ContactBox, ContactMotion};
use std::io::Read;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let hold: usize = args.get(4).map_or(1, |h| h.parse().unwrap());
    let data: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&args[2]).unwrap()).unwrap();
    let fps = data["fps"].as_f64().unwrap();
    let frames = data["frames"].as_u64().unwrap() as usize;
    let mut per_frame = vec![Vec::new(); frames];
    for b in data["boxes"].as_array().unwrap() {
        let v: Vec<f64> = b.as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
        let f = v[0] as usize;
        if f < frames {
            per_frame[f].push(ContactBox { class: v[1] as u32, score: v[2] as f32, bbox: [v[3] as f32, v[4] as f32, v[5] as f32, v[6] as f32] });
        }
    }
    let (w, h) = (640usize, 360usize);
    let mut child = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i", &args[1], "-vf", "scale=640:360", "-f", "rawvideo", "-pix_fmt", "gray", "-"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut motion = ContactMotion::new();
    let mut buf = vec![0u8; w * h];
    let mut held: Vec<ContactBox> = Vec::new();
    let mut f = 0;
    while f < frames && out.read_exact(&mut buf).is_ok() {
        if f % hold == 0 {
            held = per_frame[f].clone();
        }
        motion.push(f as f64 / fps, &buf, w, h, &held, false);
        f += 1;
    }
    let _ = child.kill();
    let pos = motion.positions();
    let actions: Vec<serde_json::Value> = pos
        .iter()
        .enumerate()
        .map(|(i, p)| serde_json::json!({"at": (i as f64 / fps * 1000.0).round() as i64, "pos": (p * 100.0).round() as i64}))
        .collect();
    std::fs::write(&args[3], serde_json::json!({"actions": actions}).to_string()).unwrap();
}

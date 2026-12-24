//! What the loaded script does, drawn for the viewer: a speed heatmap on the seek bar,
//! a scrolling stroke graph around the playhead, and a bar that moves like the device.
//! Presentation only: it reads the funscript file the player was given.

use eframe::egui::{self, Color32, Pos2, Rect, Stroke};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

/// Seconds of script shown either side of the playhead.
const SPAN_MS: f64 = 5_000.0;

#[derive(Default)]
pub(crate) struct StrokeView {
    path: String,
    modified: Option<SystemTime>,
    checked: Option<Instant>,
    /// Action times in milliseconds and positions 0..=100, sorted by time.
    times: Vec<f64>,
    pos: Vec<f32>,
    /// Drawn upside down, matching what the device is sent.
    inverted: bool,
}

impl StrokeView {
    /// Follow `path`: read it when it changes, and again when the file is rewritten.
    pub(crate) fn follow(&mut self, path: &str) {
        let path = path.trim();
        let recheck = self.checked.is_none_or(|at| at.elapsed() > Duration::from_secs(2));
        if path == self.path && !recheck {
            return;
        }
        self.checked = Some(Instant::now());
        let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if path == self.path && modified == self.modified {
            return;
        }
        self.path = path.to_owned();
        self.modified = modified;
        (self.times, self.pos) = read(Path::new(path)).unwrap_or_default();
        if self.inverted {
            self.pos.iter_mut().for_each(|p| *p = 100.0 - *p);
        }
    }

    /// Draw the script upside down, as the device plays it.
    pub(crate) fn set_inverted(&mut self, on: bool) {
        if on != self.inverted {
            self.inverted = on;
            self.pos.iter_mut().for_each(|p| *p = 100.0 - *p);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.times.len() < 2
    }

    /// Script position (0..=100) at `ms`.
    pub(crate) fn position_at(&self, ms: f64) -> Option<f32> {
        if self.is_empty() {
            return None;
        }
        let i = self.times.partition_point(|t| *t <= ms);
        Some(if i == 0 {
            self.pos[0]
        } else if i == self.times.len() {
            self.pos[i - 1]
        } else {
            let (t0, t1) = (self.times[i - 1], self.times[i]);
            let f = ((ms - t0) / (t1 - t0)) as f32;
            self.pos[i - 1] + (self.pos[i] - self.pos[i - 1]) * f
        })
    }

    /// Colour the seek bar by how fast the script moves in each part of the video.
    pub(crate) fn paint_heatmap(&self, painter: &egui::Painter, bar: Rect, duration_ms: u64) {
        if self.is_empty() || duration_ms == 0 {
            return;
        }
        let slices = (bar.width() / 3.0).clamp(1.0, 400.0) as usize;
        let step = duration_ms as f64 / slices as f64;
        let mut travel = vec![0.0_f64; slices];
        for i in 1..self.times.len() {
            let (t0, t1) = (self.times[i - 1], self.times[i]);
            let moved = f64::from((self.pos[i] - self.pos[i - 1]).abs());
            if t1 <= t0 || moved == 0.0 {
                continue;
            }
            // Spread the move over the slices it crosses, by time.
            let (first, last) = ((t0 / step) as usize, ((t1 / step) as usize).min(slices - 1));
            for (s, slot) in travel.iter_mut().enumerate().take(last + 1).skip(first) {
                let (a, b) = ((s as f64 * step).max(t0), ((s + 1) as f64 * step).min(t1));
                if b > a {
                    *slot += moved * (b - a) / (t1 - t0);
                }
            }
        }
        for (s, moved) in travel.iter().enumerate() {
            let speed = (moved / (step / 1000.0)) as f32;
            if speed < 5.0 {
                continue;
            }
            let x0 = bar.left() + bar.width() * s as f32 / slices as f32;
            let x1 = bar.left() + bar.width() * (s + 1) as f32 / slices as f32;
            painter.rect_filled(
                Rect::from_min_max(egui::pos2(x0, bar.top()), egui::pos2(x1, bar.bottom())),
                0.0,
                speed_color(speed),
            );
        }
    }

    /// The script 5 s either side of `now_ms`, lines coloured by speed, with the playhead
    /// in the middle and a dot where the device is now.
    pub(crate) fn graph(&self, ui: &mut egui::Ui, now_ms: f64, height: f32) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 3.0, Color32::from_rgb(14, 16, 22));
        for level in [0.0, 0.5, 1.0] {
            let y = rect.bottom() - 4.0 - level * (rect.height() - 8.0);
            painter.line_segment([egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)], Stroke::new(1.0_f32, Color32::from_gray(38)));
        }
        let to_screen = |ms: f64, p: f32| -> Pos2 {
            egui::pos2(
                rect.center().x + ((ms - now_ms) / SPAN_MS) as f32 * rect.width() / 2.0,
                rect.bottom() - 4.0 - p / 100.0 * (rect.height() - 8.0),
            )
        };
        if !self.is_empty() {
            let first = self.times.partition_point(|t| *t < now_ms - SPAN_MS).saturating_sub(1);
            let last = (self.times.partition_point(|t| *t <= now_ms + SPAN_MS) + 1).min(self.times.len());
            for i in first + 1..last {
                let (t0, t1) = (self.times[i - 1], self.times[i]);
                let speed = if t1 > t0 { (self.pos[i] - self.pos[i - 1]).abs() / ((t1 - t0) / 1000.0) as f32 } else { 0.0 };
                let color = if speed < 5.0 { Color32::from_gray(120) } else { speed_color(speed) };
                painter.line_segment([to_screen(t0, self.pos[i - 1]), to_screen(t1, self.pos[i])], Stroke::new(2.0_f32, color));
            }
        } else {
            painter.text(rect.center(), egui::Align2::CENTER_CENTER, "No script loaded", egui::FontId::proportional(13.0), Color32::from_gray(110));
        }
        painter.line_segment(
            [egui::pos2(rect.center().x, rect.top()), egui::pos2(rect.center().x, rect.bottom())],
            Stroke::new(1.0_f32, Color32::from_rgb(230, 60, 60)),
        );
        if let Some(p) = self.position_at(now_ms) {
            painter.circle_filled(to_screen(now_ms, p), 5.0, Color32::WHITE);
        }
    }

    /// A bar that rises and falls with the script, like the device.
    pub(crate) fn position_bar(&self, ui: &mut egui::Ui, now_ms: f64, height: f32) {
        ui.vertical_centered(|ui| {
            ui.set_width(28.0);
            ui.label(egui::RichText::new("Stroke").small());
            let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, (height - 40.0).max(60.0)), egui::Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 3.0, Color32::from_gray(45));
            if let Some(p) = self.position_at(now_ms) {
                let top = rect.bottom() - p / 100.0 * rect.height();
                painter.rect_filled(Rect::from_min_max(egui::pos2(rect.left(), top), rect.max), 3.0, Color32::from_rgb(230, 60, 60));
            }
        });
    }
}

fn read(path: &Path) -> Option<(Vec<f64>, Vec<f32>)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 64 << 20 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let mut points: Vec<(f64, f32)> = value
        .get("actions")?
        .as_array()?
        .iter()
        .filter_map(|a| Some((a.get("at")?.as_f64()?, a.get("pos")?.as_f64()?.clamp(0.0, 100.0) as f32)))
        .filter(|(at, _)| at.is_finite() && *at >= 0.0)
        .collect();
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    points.dedup_by(|a, b| a.0 == b.0);
    Some(points.into_iter().unzip())
}

/// Heatmap colour for a speed in position units per second: blue for slow strokes,
/// through green and yellow, to red for the fastest.
pub(crate) fn speed_color(speed: f32) -> Color32 {
    const STOPS: [(f32, [u8; 3]); 6] = [
        (0.0, [40, 60, 120]),
        (80.0, [30, 144, 255]),
        (160.0, [34, 190, 90]),
        (260.0, [240, 210, 40]),
        (360.0, [245, 130, 30]),
        (480.0, [230, 45, 45]),
    ];
    let speed = speed.max(0.0);
    for pair in STOPS.windows(2) {
        let ((s0, c0), (s1, c1)) = (pair[0], pair[1]);
        if speed <= s1 {
            let f = (speed - s0) / (s1 - s0);
            let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * f).round() as u8;
            return Color32::from_rgb(mix(c0[0], c1[0]), mix(c0[1], c1[1]), mix(c0[2], c1[2]));
        }
    }
    let [r, g, b] = STOPS[STOPS.len() - 1].1;
    Color32::from_rgb(r, g, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_sorted_actions_and_interpolates() {
        let dir = std::env::temp_dir().join(format!("pulsar-stroke-view-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.funscript");
        std::fs::write(&file, r#"{"actions":[{"at":1000,"pos":100},{"at":0,"pos":0},{"at":2000,"pos":0}]}"#).unwrap();
        let mut view = StrokeView::default();
        view.follow(file.to_str().unwrap());
        assert_eq!(view.position_at(500.0), Some(50.0));
        assert_eq!(view.position_at(1500.0), Some(50.0));
        assert_eq!(view.position_at(5000.0), Some(0.0));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn faster_is_redder() {
        assert!(speed_color(500.0).r() > speed_color(50.0).r());
        assert!(speed_color(50.0).b() > speed_color(500.0).b());
    }
}

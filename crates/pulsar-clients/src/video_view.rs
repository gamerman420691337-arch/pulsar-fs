//! In-app video: ffmpeg decodes frames into an egui texture, following the Engine's
//! playback position (mpv stays the audio/clock master without a window).

use eframe::egui::{self, Color32, Sense, Vec2};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

const FPS: u64 = 30;
const MAX_WIDTH: u32 = 1280;
/// Restart decoding when the shown frame drifts this far from the clock.
const RESYNC_MS: u64 = 600;

struct Decoder {
    start_ms: u64,
    rx: Receiver<(u64, Vec<u8>)>,
    pending: Option<(u64, Vec<u8>)>,
    cancel: Arc<AtomicBool>,
    newest_ms: u64,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

pub(crate) struct VideoView {
    path: Option<PathBuf>,
    size: Option<(u32, u32)>,
    texture: Option<egui::TextureHandle>,
    decoder: Option<Decoder>,
    anchor_ms: u64,
    anchor_at: Instant,
    playing: bool,
    last_status_ms: u64,
    shown_ms: Option<u64>,
    pending_seek: Option<(u64, Instant)>,
    pub(crate) fullscreen: bool,
}

impl VideoView {
    pub(crate) fn new() -> Self {
        Self {
            path: None,
            size: None,
            texture: None,
            decoder: None,
            anchor_ms: 0,
            anchor_at: Instant::now(),
            playing: false,
            last_status_ms: u64::MAX,
            shown_ms: None,
            pending_seek: None,
            fullscreen: false,
        }
    }

    fn clock(&self) -> u64 {
        if self.playing {
            self.anchor_ms + self.anchor_at.elapsed().as_millis() as u64
        } else {
            self.anchor_ms
        }
    }

    /// Current picture position (smoothly interpolated while playing).
    pub(crate) fn position_ms(&self) -> u64 {
        self.clock()
    }

    /// Show `position_ms` right away while the Engine seeks.
    pub(crate) fn jump(&mut self, position_ms: u64) {
        self.anchor_ms = position_ms;
        self.anchor_at = Instant::now();
        self.pending_seek = Some((position_ms, Instant::now()));
    }

    /// Follow the Engine's reported state.
    pub(crate) fn sync(&mut self, video: Option<&Path>, position_ms: u64, playing: bool) {
        let video = video.filter(|p| p.is_file()).map(Path::to_path_buf);
        if video != self.path {
            self.path = video;
            self.size = self.path.as_deref().and_then(probe_size);
            self.decoder = None;
            self.texture = None;
            self.shown_ms = None;
        }
        if let Some((target, at)) = self.pending_seek {
            if target.abs_diff(position_ms) > 1_500 && at.elapsed().as_millis() < 4_000 {
                return; // the Engine has not caught up with the seek yet
            }
            self.pending_seek = None;
        }
        if playing != self.playing || position_ms != self.last_status_ms {
            let predicted = self.clock();
            // Ignore small status jitter while playing so the picture stays smooth.
            let jump = predicted.abs_diff(position_ms);
            if playing != self.playing || !playing || jump > 250 {
                self.anchor_ms = position_ms;
                self.anchor_at = Instant::now();
            }
            self.playing = playing;
            self.last_status_ms = position_ms;
        }
    }

    fn start_decoder(&mut self, at_ms: u64) {
        let (Some(path), Some((width, height))) = (self.path.clone(), self.size) else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel(6);
        let stop = cancel.clone();
        thread::spawn(move || {
            let child = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-ss"])
                .arg(format!("{:.3}", at_ms as f64 / 1000.0))
                .arg("-i")
                .arg(&path)
                .args(["-an", "-sn", "-vf"])
                .arg(format!("scale={width}:{height},fps={FPS}"))
                .args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let Ok(mut child) = child else { return };
            let frame_bytes = (width * height * 4) as usize;
            let mut index = 0u64;
            let result = (|| -> Option<()> {
                let stdout = child.stdout.as_mut()?;
                loop {
                    if stop.load(Ordering::SeqCst) {
                        return None;
                    }
                    let mut frame = vec![0u8; frame_bytes];
                    stdout.read_exact(&mut frame).ok()?;
                    let ts = at_ms + index * 1000 / FPS;
                    index += 1;
                    tx.send((ts, frame)).ok()?;
                }
            })();
            let _ = result;
            kill(&mut child);
        });
        self.decoder = Some(Decoder {
            start_ms: at_ms,
            rx,
            pending: None,
            cancel,
            newest_ms: at_ms,
        });
    }

    /// Pick the frame for the current clock and upload it.
    fn advance(&mut self, context: &egui::Context) {
        if self.path.is_none() || self.size.is_none() {
            return;
        }
        let clock = self.clock();
        let restart = match &self.decoder {
            None => true,
            Some(d) => d.start_ms > clock + 300 || clock > d.newest_ms + RESYNC_MS + 1000,
        };
        if restart || (!self.playing && self.shown_ms.is_some_and(|s| s.abs_diff(clock) > 100)) {
            self.decoder = None;
            self.shown_ms = None;
            self.start_decoder(clock);
        }
        let Some(decoder) = self.decoder.as_mut() else { return };
        let mut chosen: Option<(u64, Vec<u8>)> = None;
        loop {
            let next = match decoder.pending.take() {
                Some(frame) => Some(frame),
                None => decoder.rx.try_recv().ok(),
            };
            let Some(frame) = next else { break };
            decoder.newest_ms = decoder.newest_ms.max(frame.0);
            // Paused: the first frame at the position. Playing: the newest frame not in the future.
            if frame.0 <= clock || (!self.playing && self.shown_ms.is_none() && chosen.is_none()) {
                let paused_done = !self.playing;
                chosen = Some(frame);
                if paused_done {
                    break;
                }
            } else {
                decoder.pending = Some(frame);
                break;
            }
        }
        if let (Some((ts, rgba)), Some((width, height))) = (chosen, self.size) {
            let image = egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
            match &mut self.texture {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => self.texture = Some(context.load_texture("pulsar-video", image, egui::TextureOptions::LINEAR)),
            }
            self.shown_ms = Some(ts);
        }
        if self.playing || self.shown_ms.is_none() {
            context.request_repaint_after(std::time::Duration::from_millis(15));
        }
    }

    /// Draw the video into `size`. Double-click toggles fullscreen.
    pub(crate) fn ui(&mut self, ui: &mut egui::Ui, size: Vec2) {
        self.advance(ui.ctx());
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 4.0, Color32::BLACK);
        match (&self.texture, self.size) {
            (Some(texture), Some((width, height))) => {
                let aspect = width as f32 / height as f32;
                let mut fit = rect.size();
                if fit.x / fit.y > aspect {
                    fit.x = fit.y * aspect;
                } else {
                    fit.y = fit.x / aspect;
                }
                let target = egui::Rect::from_center_size(rect.center(), fit);
                painter.image(
                    texture.id(),
                    target,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            _ => {
                let text = if self.path.is_some() { "Loading video…" } else { "Choose a video in Library → Videos" };
                painter.text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(18.0), Color32::GRAY);
            }
        }
        if response.double_clicked() {
            self.fullscreen = !self.fullscreen;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        }
        if self.fullscreen && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.fullscreen = false;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
    }
}

fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Output frame size: source size scaled down to at most MAX_WIDTH, even dimensions.
fn probe_size(path: &Path) -> Option<(u32, u32)> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0"])
        .arg(path)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.trim().split(',');
    let width: u32 = parts.next()?.trim().parse().ok()?;
    let height: u32 = parts.next()?.trim().parse().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let out_width = width.min(MAX_WIDTH) & !1;
    let out_height = ((u64::from(height) * u64::from(out_width) / u64::from(width)) as u32).max(2) & !1;
    Some((out_width, out_height))
}

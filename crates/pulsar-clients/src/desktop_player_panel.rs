//! Responsive presentation for the Engine-owned local video/Handy player.
use crate::{motion::ResponseBody, EngineApi, SessionClient};
use eframe::egui;
use pulsar_protocol::{
    ClimaxMotion, ClimaxPreset, Command, DesktopPlaybackAction, LoopRange, DesktopPlaybackStatus, ProjectId, DESKTOP_SYNC_OFFSET_LIMIT_MS,
};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
enum Lane {
    Normal,
    Urgent,
    Stop,
}
struct Job {
    id: u64,
    action: DesktopPlaybackAction,
    query: bool,
    lane: Lane,
}
struct Reply {
    id: u64,
    query: bool,
    lane: Lane,
    result: Result<DesktopPlaybackStatus, String>,
}

pub(crate) struct PlayerPanel {
    video: String,
    script: String,
    auto_script: bool,
    max_speed: u16,
    min_pct: u8,
    max_pct: u8,
    sync_offset_ms: i16,
    seek_ms: u64,
    seek_edited: bool,
    status: DesktopPlaybackStatus,
    error: Option<String>,
    normal: SyncSender<Job>,
    urgent: SyncSender<Job>,
    stop: SyncSender<Job>,
    replies: Receiver<Reply>,
    normal_pending: usize,
    urgent_pending: usize,
    stop_pending: bool,
    next_id: u64,
    applied_id: u64,
    last_poll: Instant,
    /// Turn the Handy on automatically when a video with a script opens.
    pub(crate) auto_enable: bool,
    connection_key: Option<String>,
    connection_sent: bool,
    queued: std::collections::VecDeque<DesktopPlaybackAction>,
    video_view: pulsar_video::VideoView,
    /// Live stroke length (the speed bar), percent.
    stroke_pct: u8,
    stroke_dirty: bool,
    /// Seek bar drag position, 0..1.
    scrub: Option<f32>,
    /// A file chooser that is open: (is_script, result).
    picking: Option<mpsc::Receiver<(bool, Option<PathBuf>)>>,
    logged_error: Option<String>,
    /// Marked loop section in the current video.
    loop_start: Option<u64>,
    loop_end: Option<u64>,
    climax: ClimaxPreset,
    climax_file: PathBuf,
/// The loaded script, drawn as a heatmap, a stroke graph and a moving bar.
    strokes: crate::stroke_view::StrokeView,
}

impl PlayerPanel {
    pub(crate) fn new(endpoint: PathBuf, bootstrap: PathBuf) -> Self {
        let climax_file = endpoint.with_file_name("climax.json");
        let climax = std::fs::read(&climax_file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ClimaxPreset>(&bytes).ok())
            .unwrap_or_default();
        let (normal, normal_rx) = mpsc::sync_channel(2);
        let (urgent, urgent_rx) = mpsc::sync_channel(4);
        let (stop, stop_rx) = mpsc::sync_channel(1);
        let (reply_tx, replies) = mpsc::channel();
        let mut error = None;
        for (name, requests) in [
            ("pulsar-player-rpc", normal_rx),
            ("pulsar-player-urgent", urgent_rx),
            ("pulsar-player-stop", stop_rx),
        ] {
            let endpoint = endpoint.clone();
            let bootstrap = bootstrap.clone();
            let reply_tx = reply_tx.clone();
            if let Err(failure) = std::thread::Builder::new()
                .name(name.into())
                .spawn(move || worker(endpoint, bootstrap, requests, reply_tx))
            {
                error = Some(format!("Could not start player controls: {failure}"));
            }
        }
        let video = std::env::var_os("PULSAR_DEMO_VIDEO")
            .map(|p| PathBuf::from(p).to_string_lossy().into_owned())
            .unwrap_or_default();
        let script = std::env::var_os("PULSAR_DEMO_SCRIPT")
            .map(|p| PathBuf::from(p).to_string_lossy().into_owned());
        let auto_script = script.is_none();
        let script = script.unwrap_or_else(|| adjacent_script(&video));
        Self {
            video,
            script,
            auto_script,
            max_speed: 400,
            min_pct: 0,
            max_pct: 100,
            sync_offset_ms: 0,
            auto_enable: true,
            connection_key: crate::desktop::handy_keychain::load(),
            connection_sent: false,
            queued: std::collections::VecDeque::new(),
            video_view: pulsar_video::VideoView::new(),
            stroke_pct: 100,
            stroke_dirty: false,
            scrub: None,
            picking: None,
            logged_error: None,
            loop_start: None,
            loop_end: None,
            climax,
            climax_file,
                        strokes: Default::default(),
seek_ms: 0,
            seek_edited: false,
            status: DesktopPlaybackStatus::default(),
            error,
            normal,
            urgent,
            stop,
            replies,
            normal_pending: 0,
            urgent_pending: 0,
            stop_pending: false,
            next_id: 1,
            applied_id: 0,
            last_poll: Instant::now(),
        }
    }

    pub(crate) fn selected_media(&self) -> Option<PathBuf> {
        let path = PathBuf::from(self.video.trim());
        path.is_absolute().then_some(path)
    }

    fn rpc_pending(&self) -> bool {
        self.normal_pending != 0 || self.urgent_pending != 0 || self.stop_pending || !self.queued.is_empty()
    }

    /// Device state for the status bar: (connected, armed, playing).
    pub(crate) fn device_state(&self) -> (bool, bool, bool) {
        (self.status.connected, self.status.armed, self.status.playing)
    }

    pub(crate) fn busy(&self) -> bool {
        self.rpc_pending() || self.status.busy
    }

    pub(crate) fn needs_repaint(&self) -> bool {
        self.status.loaded || self.status.media_review.is_some() || self.busy() || !self.queued.is_empty()
    }

    pub(crate) fn session_controls(&mut self, ui: &mut egui::Ui) {
        if !self.status.armed
            && !self.status.playing
            && self.status.media_review.is_none()
            && !self.busy()
        {
            return;
        }
        if self.status.armed {
            ui.label(format!(
                "{} · {} s left",
                if self.status.assistant_grant.is_some() {
                    "Assistant Handy control"
                } else {
                    "Handy enabled"
                },
                self.status.expires_in_ms.div_ceil(1000)
            ));
        }
        if self.status.limits_applied {
            ui.label("Motion limited");
        }
        if ui.button(egui::RichText::new("STOP").strong()).clicked() {
            self.send(DesktopPlaybackAction::Stop, Lane::Stop);
        }
        if let Some(error) = &self.error {
            ui.colored_label(egui::Color32::YELLOW, error);
        }
    }

    fn send(&mut self, action: DesktopPlaybackAction, lane: Lane) {
        if matches!(lane, Lane::Stop) && self.stop_pending {
            return;
        }
        let query = matches!(action, DesktopPlaybackAction::Status);
        let job = Job {
            id: self.next_id,
            action,
            query,
            lane,
        };
        self.next_id = self.next_id.saturating_add(1);
        let sender = match lane {
            Lane::Normal => &self.normal,
            Lane::Urgent => &self.urgent,
            Lane::Stop => &self.stop,
        };
        match sender.try_send(job) {
            Ok(()) => {
                match lane {
                    Lane::Normal => self.normal_pending += 1,
                    Lane::Urgent => self.urgent_pending += 1,
                    Lane::Stop => self.stop_pending = true,
                }
                if !query {
                    self.error = None;
                }
            }
            Err(_) if query => {}
            Err(_) => self.error = Some("Player controls are busy or unavailable.".into()),
        }
    }

    /// Queue a normal-lane action; queued actions are sent one at a time, in order.
    fn enqueue(&mut self, action: DesktopPlaybackAction) {
        self.queued.push_back(action);
        self.drain_queue();
    }

    fn drain_queue(&mut self) {
        if !self.connection_sent {
            if let Some(key) = self.connection_key.as_deref() {
                if let Ok(connection_key) = pulsar_protocol::HandyConnectionKey::new(key) {
                    self.queued.push_front(DesktopPlaybackAction::SetHandyConnection { connection_key });
                }
            }
            self.connection_sent = true;
        }
        if self.stroke_dirty && self.urgent_pending == 0 {
            self.stroke_dirty = false;
            self.send(
                DesktopPlaybackAction::SetStroke {
                    percent: self.stroke_pct,
                },
                Lane::Urgent,
            );
        }
        if self.normal_pending == 0 {
            if let Some(action) = self.queued.pop_front() {
                self.send(action, Lane::Normal);
            }
        }
    }

    /// Store a new connection key and hand it to the engine.
    pub(crate) fn set_connection_key(&mut self, key: &str) -> Result<(), String> {
        let connection_key = pulsar_protocol::HandyConnectionKey::new(key).map_err(|e| e.to_string())?;
        crate::desktop::handy_keychain::store(key.trim())?;
        self.connection_key = Some(key.trim().to_string());
        self.connection_sent = true;
        self.enqueue(DesktopPlaybackAction::SetHandyConnection { connection_key });
        Ok(())
    }

    pub(crate) fn has_connection_key(&self) -> bool {
        self.connection_key.is_some() || std::env::var_os("HANDY_CONNECTION_KEY").is_some()
    }

    fn arm_action(&self) -> DesktopPlaybackAction {
        DesktopPlaybackAction::Arm {
            enabled: true,
            max_speed: self.max_speed,
            min_pct: self.min_pct,
            max_pct: self.max_pct,
        }
    }

    pub(crate) fn poll(&mut self, watch_reviews: bool) {
        self.drain_queue();
        loop {
            match self.replies.try_recv() {
                Ok(reply) => {
                    match reply.lane {
                        Lane::Normal => self.normal_pending = self.normal_pending.saturating_sub(1),
                        Lane::Urgent => self.urgent_pending = self.urgent_pending.saturating_sub(1),
                        Lane::Stop => self.stop_pending = false,
                    }
                    if reply.id < self.applied_id {
                        continue;
                    }
                    self.applied_id = reply.id;
                    match reply.result {
                        Ok(status) => {
                            if !reply.query {
                                self.error = None;
                                self.seek_edited = false;
                            }
                            if !self.seek_edited {
                                self.seek_ms = status.position_ms;
                            }
                            self.status = status;
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        // Queued user actions go before the next status check.
        self.drain_queue();
        if let Some(error) = &self.error {
            if self.logged_error.as_ref() != Some(error) {
                eprintln!("pulsar player: {error}");
                self.logged_error = Some(error.clone());
            }
        }
        if (watch_reviews
            || self.status.loaded
            || self.status.busy
            || self.status.media_review.is_some())
            && !self.rpc_pending()
            && self.last_poll.elapsed() >= Duration::from_millis(250)
        {
            self.last_poll = Instant::now();
            self.send(DesktopPlaybackAction::Status, Lane::Normal);
        }
    }

    /// Open a video (with its script, if any) and start playing at once.
    pub(crate) fn play_files(&mut self, video: &Path, script: Option<&Path>) {
        self.error = None;
        // A whole-video loop carries over to the next video; a section does not.
        let keep_loop = self
            .status
            .loop_range
            .is_some_and(|range| range.start_ms == 0 && range.end_ms.is_none());
        self.loop_start = None;
        self.loop_end = None;
        self.video = video.display().to_string();
        match script {
            Some(script) => {
                self.script = script.display().to_string();
                self.auto_script = false;
                self.enqueue(DesktopPlaybackAction::Open {
                    video: video.to_path_buf(),
                    script: script.to_path_buf(),
                });
                if self.auto_enable && self.has_connection_key() && !self.status.armed {
                    self.enqueue(self.arm_action());
                }
            }
            None => {
                self.script.clear();
                self.enqueue(DesktopPlaybackAction::OpenMedia {
                    video: video.to_path_buf(),
                });
            }
        }
        if keep_loop {
            self.send_loop(Some(LoopRange {
                start_ms: 0,
                end_ms: None,
            }));
        }
        self.enqueue(DesktopPlaybackAction::Play {
            sync_offset_ms: self.sync_offset_ms,
        });
    }

    fn open(&mut self) {
        if self.auto_script || self.script.trim().is_empty() {
            self.script = adjacent_script(&self.video);
        }
        let video = PathBuf::from(self.video.trim());
        let script = PathBuf::from(self.script.trim());
        if !video.is_absolute() || !script.is_absolute() {
            self.error = Some("Choose absolute local video and funscript paths.".into());
            return;
        }
        self.loop_start = None;
        self.loop_end = None;
        self.enqueue(DesktopPlaybackAction::Open { video, script });
        if self.auto_enable && self.has_connection_key() {
            self.enqueue(self.arm_action());
        }
    }

    fn media_review_ui(&mut self, ui: &mut egui::Ui, consent: &Path) {
        if let Some(review) = self.status.media_review.clone() {
            ui.label(format!(
                "Present {} locally with video and audio. Handy will be disabled.",
                review.video_name
            ));
            ui.small(format!(
                "{} bytes · SHA-256 {}",
                review.byte_len, review.sha256
            ));
            let same_selection = consent == review.consent_path.as_path();
            if !same_selection {
                ui.label("The consent selection changed. Review the video again to continue.");
            }
            if ui
                .add_enabled(
                    same_selection && !self.busy(),
                    egui::Button::new("Confirm and play"),
                )
                .clicked()
            {
                self.send(
                    DesktopPlaybackAction::ConfirmMediaReview {
                        review: review.review,
                    },
                    Lane::Normal,
                );
            }
        }
        let video = PathBuf::from(self.video.trim());
        if ui
            .add_enabled(
                video.is_absolute() && consent.is_absolute() && !self.busy(),
                egui::Button::new("Review video for presentation"),
            )
            .clicked()
        {
            self.send(
                DesktopPlaybackAction::PrepareMediaReview {
                    video,
                    consent: consent.to_path_buf(),
                },
                Lane::Normal,
            );
        }
    }

    /// Open the system file chooser for a video (or a funscript) without blocking the UI.
    fn pick(&mut self, script: bool) {
        let (tx, rx) = mpsc::channel();
        let start = PathBuf::from(self.video.trim())
            .parent()
            .filter(|dir| dir.is_dir())
            .map(Path::to_path_buf);
        std::thread::spawn(move || {
            let _ = tx.send((script, choose_file(script, start.as_deref())));
        });
        self.picking = Some(rx);
    }

    /// A chosen video plays straight away (with the funscript beside it, if any).
    fn poll_picker(&mut self) {
        let Some(rx) = &self.picking else { return };
        let Ok((script, chosen)) = rx.try_recv() else { return };
        self.picking = None;
        let Some(path) = chosen else { return };
        if script {
            self.script = path.display().to_string();
            self.auto_script = false;
            let video = PathBuf::from(self.video.trim());
            if video.is_file() {
                self.play_files(&video, Some(&path));
            }
        } else {
            self.video = path.display().to_string();
            let beside = adjacent_script(&self.video);
            let script = (!beside.is_empty() && Path::new(&beside).is_file()).then(|| PathBuf::from(&beside));
            self.play_files(&path, script.as_deref());
        }
    }

    /// Vertical speed bar: top = full stroke, bottom = short and slow. Applied live.
    fn speed_bar(&mut self, ui: &mut egui::Ui, height: f32) {
        ui.vertical_centered(|ui| {
            ui.set_width(56.0);
            ui.label(egui::RichText::new("Speed").small());
            ui.spacing_mut().slider_width = (height - 60.0).max(80.0);
            let bar = ui.add(
                egui::Slider::new(&mut self.stroke_pct, 10..=100)
                    .vertical()
                    .show_value(false),
            );
            if bar.changed() {
                self.stroke_dirty = true;
            }
            ui.label(egui::RichText::new(format!("{}%", self.stroke_pct)).strong());
        });
    }

    fn toggle_play(&mut self) {
        if self.status.playing {
            self.send(DesktopPlaybackAction::Pause, Lane::Urgent);
        } else {
            self.enqueue(DesktopPlaybackAction::Play {
                sync_offset_ms: self.sync_offset_ms,
            });
        }
    }

    fn send_loop(&mut self, range: Option<LoopRange>) {
        self.queued
            .retain(|action| !matches!(action, DesktopPlaybackAction::SetLoop { .. }));
        self.enqueue(DesktopPlaybackAction::SetLoop { range });
    }

    /// The marked section, or the whole video.
    fn marked_loop(&self) -> LoopRange {
        LoopRange {
            start_ms: self.loop_start.unwrap_or(0),
            end_ms: self.loop_end,
        }
    }

    fn toggle_loop(&mut self) {
        let range = self
            .status
            .loop_range
            .is_none()
            .then(|| self.marked_loop());
        self.send_loop(range);
    }

    fn mark_loop_start(&mut self) {
        let now = self.video_view.position_ms();
        self.loop_start = Some(now);
        if self.loop_end.is_some_and(|end| end < now + 1_000) {
            self.loop_end = None;
        }
        if self.status.loop_range.is_some() {
            self.send_loop(Some(self.marked_loop()));
        }
    }

    /// Marking the end starts looping the section.
    fn mark_loop_end(&mut self) {
        let now = self.video_view.position_ms();
        if now < self.loop_start.unwrap_or(0) + 1_000 {
            self.error = Some("The loop end must be at least 1 second after its start.".into());
            return;
        }
        self.loop_end = Some(now);
        self.send_loop(Some(self.marked_loop()));
    }

    fn clear_loop_section(&mut self) {
        self.loop_start = None;
        self.loop_end = None;
        self.send_loop(None);
    }

    fn send_climax(&mut self, on: bool) {
        self.queued
            .retain(|action| !matches!(action, DesktopPlaybackAction::SetClimax { .. }));
        self.enqueue(DesktopPlaybackAction::SetClimax {
            preset: on.then_some(self.climax),
        });
    }

    fn toggle_invert(&mut self) {
        let on = !self.status.inverted;
        self.queued
            .retain(|action| !matches!(action, DesktopPlaybackAction::SetInvert { .. }));
        self.enqueue(DesktopPlaybackAction::SetInvert { on });
    }

    fn toggle_climax(&mut self) {
        let on = !self.status.climax;
        self.send_climax(on);
        if !on {
            return;
        }
        let enable = !self.status.armed;
        if enable {
            self.enqueue(self.arm_action());
        }
        if enable || !self.status.playing {
            self.enqueue(DesktopPlaybackAction::Play {
                sync_offset_ms: self.sync_offset_ms,
            });
        }
    }

    fn loop_and_climax(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let looping = self.status.loop_range.is_some();
        if ui
            .selectable_label(looping, egui::RichText::new("🔁 Loop").strong())
            .on_hover_text("Repeat the video, or the marked section (L)")
            .clicked()
        {
            self.toggle_loop();
        }
        if ui
            .button("[ Start")
            .on_hover_text("Start the loop section here ([)")
            .clicked()
        {
            self.mark_loop_start();
        }
        if ui
            .button("End ]")
            .on_hover_text("End the section here and loop it (])")
            .clicked()
        {
            self.mark_loop_end();
        }
        if self.loop_start.is_some() || self.loop_end.is_some() {
            let end = self.loop_end.map_or("end".to_string(), clock_text);
            ui.label(
                egui::RichText::new(format!(
                    "{}–{end}",
                    clock_text(self.loop_start.unwrap_or(0))
                ))
                .monospace(),
            );
            if ui.button("✖").on_hover_text("Clear the section").clicked() {
                self.clear_loop_section();
            }
        }
        ui.separator();
        if ui
            .selectable_label(self.status.climax, egui::RichText::new("🔥 Climax").strong())
            .on_hover_text("Switch the Handy to your climax motion; click again for the script (C)")
            .clicked()
        {
            self.toggle_climax();
        }
        let before = self.climax;
        ui.menu_button("⚙", |ui| {
            ui.set_min_width(240.0);
            ui.strong("Climax preset");
            for (motion, name) in [
                (ClimaxMotion::Full, "Full strokes"),
                (ClimaxMotion::Short, "Short strokes at the top"),
                (ClimaxMotion::Build, "Build up over 30 seconds"),
            ] {
                ui.radio_value(&mut self.climax.motion, motion, name);
            }
            ui.add(
                egui::Slider::new(&mut self.climax.strokes_per_min, 30..=240)
                    .text("strokes/min"),
            );
            let span = match self.climax.motion {
                ClimaxMotion::Short => 45,
                _ => 100,
            };
            let reachable = u32::from(self.max_speed) * 30 / span;
            if u32::from(self.climax.strokes_per_min) > reachable {
                ui.small(format!("The speed cap holds this motion to about {reachable}."));
            }
        });
        if self.climax != before {
            if let Ok(json) = serde_json::to_vec(&self.climax) {
                let _ = std::fs::write(&self.climax_file, json);
            }
            if self.status.climax {
                self.send_climax(true);
            }
        }
        ui.separator();
        if ui
            .selectable_label(self.status.inverted, egui::RichText::new("↕ Invert").strong())
            .on_hover_text("Play the script upside down: top becomes bottom (I)")
            .clicked()
        {
            self.toggle_invert();
        }
    }

    fn seek_to(&mut self, position_ms: u64) {
        let position_ms = position_ms.min(self.status.duration_ms.saturating_sub(500));
        self.video_view.jump(position_ms);
        // Only the newest seek matters.
        self.queued
            .retain(|action| !matches!(action, DesktopPlaybackAction::Seek { .. }));
        self.enqueue(DesktopPlaybackAction::Seek { position_ms });
    }

    fn seek_by(&mut self, delta_ms: i64) {
        let now = self.video_view.position_ms() as i64;
        self.seek_to((now + delta_ms).max(0) as u64);
    }

    /// YouTube-style controls: seek bar, time, play/pause, ±10 s, fullscreen.
    fn transport(&mut self, ui: &mut egui::Ui) {
        let duration = self.status.duration_ms;
        let position = self.video_view.position_ms().min(duration);
        // Seek bar.
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 18.0),
            egui::Sense::click_and_drag(),
        );
        let bar = egui::Rect::from_center_size(rect.center(), egui::vec2(rect.width(), 6.0));
        let fraction_at = |x: f32| ((x - bar.left()) / bar.width()).clamp(0.0, 1.0);
        if let Some(pointer) = response.interact_pointer_pos() {
            if response.dragged() || response.is_pointer_button_down_on() {
                self.scrub = Some(fraction_at(pointer.x));
            }
        }
        if (response.drag_stopped() || response.clicked()) && duration > 0 {
            if let Some(fraction) = self.scrub.take().or_else(|| {
                response.interact_pointer_pos().map(|p| fraction_at(p.x))
            }) {
                self.seek_to((f64::from(fraction) * duration as f64) as u64);
            }
        }
        let shown = match (self.scrub, duration) {
            (Some(fraction), _) => fraction,
            (None, 0) => 0.0,
            (None, d) => position as f32 / d as f32,
        };
        let painter = ui.painter();
        let accent = egui::Color32::from_rgb(230, 60, 60);
        painter.rect_filled(bar, 3.0, egui::Color32::from_gray(70));
        if (self.loop_start.is_some() || self.loop_end.is_some()) && duration > 0 {
            let x = |ms: u64| bar.left() + bar.width() * (ms.min(duration) as f32 / duration as f32);
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(x(self.loop_start.unwrap_or(0)), rect.top()),
                    egui::pos2(x(self.loop_end.unwrap_or(duration)), rect.bottom()),
                ),
                2.0,
                egui::Color32::from_rgba_unmultiplied(255, 200, 60, 70),
            );
        }
        let heat = !self.strokes.is_empty();
        if heat {
            // Speed heatmap: blue slow, green, yellow, red fast; the played part is lightened.
            self.strokes.paint_heatmap(painter, bar, duration);
        }
        painter.rect_filled(
            egui::Rect::from_min_max(bar.min, egui::pos2(bar.left() + bar.width() * shown, bar.bottom())),
            3.0,
            if heat { egui::Color32::from_rgba_unmultiplied(255, 255, 255, 50) } else { accent },
        );
        painter.circle_filled(egui::pos2(bar.left() + bar.width() * shown, bar.center().y), 7.0, accent);
        if let (Some(hover), true) = (response.hover_pos(), duration > 0) {
            let at = (f64::from(fraction_at(hover.x)) * duration as f64) as u64;
            response.on_hover_text_at_pointer(clock_text(at));
        }
        if !self.strokes.is_empty() {
            self.strokes.graph(ui, position as f64, 64.0);
        }
        // Buttons and time.
        ui.horizontal(|ui| {
            let big = |text: &str| egui::RichText::new(text).size(20.0);
            if ui.button(big("⏪")).on_hover_text("Back 10 s (←)").clicked() {
                self.seek_by(-10_000);
            }
            let play = if self.status.playing { "⏸" } else { "▶" };
            if ui.button(big(play)).on_hover_text("Play / pause (Space)").clicked() {
                self.toggle_play();
            }
            if ui.button(big("⏩")).on_hover_text("Forward 10 s (→)").clicked() {
                self.seek_by(10_000);
            }
            ui.label(
                egui::RichText::new(format!("{} / {}", clock_text(position), clock_text(duration)))
                    .monospace(),
            );
            ui.label(
                egui::RichText::new(format!("−{} left", clock_text(duration.saturating_sub(position))))
                    .monospace()
                    .weak(),
            );
            ui.add_enabled_ui(self.status.loaded, |ui| self.loop_and_climax(ui));
            if self.status.connected && self.status.bluetooth {
                ui.label(egui::RichText::new("Handy: Bluetooth").color(egui::Color32::LIGHT_GREEN));
            } else if self.status.connected {
                ui.label(egui::RichText::new("Handy: internet (slow)").color(egui::Color32::YELLOW))
                    .on_hover_text(
                        "Pulsar keeps looking for the Handy over Bluetooth and switches when it finds it.",
                    );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if self.video_view.fullscreen { "Exit fullscreen" } else { "⛶ Fullscreen" };
                if ui.button(label).on_hover_text("F").clicked() {
                    self.set_fullscreen(ui.ctx(), !self.video_view.fullscreen);
                }
            });
        });
        self.keys(ui.ctx());
    }

    fn set_fullscreen(&mut self, context: &egui::Context, on: bool) {
        self.video_view.fullscreen = on;
        context.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    /// Space, ←/→ (10 s), ↑/↓ (speed), F (fullscreen) unless a text box has focus.
    fn keys(&mut self, context: &egui::Context) {
        if context.wants_keyboard_input() || !self.status.loaded {
            return;
        }
        let (space, left, right, up, down, f) = context.input(|i| {
            (
                i.key_pressed(egui::Key::Space),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::F),
            )
        });
        if space {
            self.toggle_play();
        }
        if left {
            self.seek_by(-10_000);
        }
        if right {
            self.seek_by(10_000);
        }
        if up || down {
            let step: i16 = if up { 10 } else { -10 };
            self.stroke_pct = (i16::from(self.stroke_pct) + step).clamp(10, 100) as u8;
            self.stroke_dirty = true;
        }
        let (l, open, close, c, inv) = context.input(|i| {
            let plain = !i.modifiers.command && !i.modifiers.alt;
            (
                plain && i.key_pressed(egui::Key::L),
                plain && i.key_pressed(egui::Key::OpenBracket),
                plain && i.key_pressed(egui::Key::CloseBracket),
                plain && i.key_pressed(egui::Key::C),
                plain && i.key_pressed(egui::Key::I),
            )
        });
        if inv {
            self.toggle_invert();
        }
        if l {
            self.toggle_loop();
        }
        if open {
            self.mark_loop_start();
        }
        if close {
            self.mark_loop_end();
        }
        if c {
            self.toggle_climax();
        }
        if f {
            self.set_fullscreen(context, !self.video_view.fullscreen);
        }
    }

    /// Video with the speed bar beside it, then the transport controls.
    fn video_block(&mut self, ui: &mut egui::Ui, height: f32) {
        self.strokes.set_inverted(self.status.inverted);
        self.strokes.follow(&self.script);
        let width = ui.available_width() - 96.0;
        let now = self.video_view.position_ms() as f64;
        ui.horizontal(|ui| {
            self.video_view.ui(ui, egui::vec2(width, height));
            self.strokes.position_bar(ui, now, height);
            self.speed_bar(ui, height);
        });
        self.transport(ui);
    }

    fn sync_video(&mut self) {
        let video = PathBuf::from(self.video.trim());
        let loaded = self.status.loaded && video.is_absolute();
        self.video_view.sync(
            loaded.then_some(video.as_path()),
            self.status.position_ms,
            self.status.playing,
        );
    }

    pub(crate) fn fullscreen(&self) -> bool {
        self.video_view.fullscreen
    }

    /// Full-window video with the controls under it.
    pub(crate) fn fullscreen_ui(&mut self, ui: &mut egui::Ui) {
        self.sync_video();
        let height = ui.available_height() - 64.0;
        self.video_block(ui, height);
    }

    pub(crate) fn ui(&mut self, ui: &mut egui::Ui, consent: &Path, project: Option<&ProjectId>) {
        self.sync_video();
        let width = ui.available_width() - 96.0;
        let height = (width * 9.0 / 16.0).min(ui.available_height() * 0.62).max(160.0);
        self.video_block(ui, height);
        ui.small("Double-click the video for fullscreen. Drop files here, or open them from Library → Videos.");
        for file in ui.input(|input| input.raw.dropped_files.clone()) {
            if let Some(path) = file.path {
                if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("funscript"))
                {
                    self.script = path.to_string_lossy().into_owned();
                    self.auto_script = false;
                } else {
                    self.video = path.to_string_lossy().into_owned();
                    if self.auto_script {
                        self.script = adjacent_script(&self.video);
                    }
                }
            }
        }
        self.poll_picker();
        egui::Grid::new("desktop-player-files")
            .num_columns(3)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Local video");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.video)
                            .char_limit(4096)
                            .desired_width(f32::INFINITY),
                    )
                    .changed()
                    && self.auto_script
                {
                    self.script = adjacent_script(&self.video);
                }
                if ui
                    .add_enabled(self.picking.is_none(), egui::Button::new("📂 Browse…"))
                    .clicked()
                {
                    self.pick(false);
                }
                ui.end_row();
                ui.label("Funscript");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.script)
                            .char_limit(4096)
                            .desired_width(f32::INFINITY),
                    )
                    .changed()
                {
                    self.auto_script = self.script.trim().is_empty();
                }
                if ui
                    .add_enabled(self.picking.is_none(), egui::Button::new("📂 Browse…"))
                    .clicked()
                {
                    self.pick(true);
                }
                ui.end_row();
            });
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.busy(), egui::Button::new("Open video + script"))
                .clicked()
            {
                self.open();
            }
            if ui
                .add_enabled(!self.busy(), egui::Button::new("Open video only"))
                .clicked()
            {
                let video = PathBuf::from(self.video.trim());
                if video.is_absolute() {
                    self.loop_start = None;
                    self.loop_end = None;
                    self.send(DesktopPlaybackAction::OpenMedia { video }, Lane::Normal);
                } else {
                    self.error = Some("Choose an absolute local video path.".into());
                }
            }
            if ui
                .add_enabled(
                    self.status.loaded || self.status.busy,
                    egui::Button::new("Close player"),
                )
                .clicked()
            {
                self.send(DesktopPlaybackAction::Close, Lane::Urgent);
            }
            if self.busy() {
                ui.spinner();
            }
        });
        if consent.is_absolute() || self.status.media_review.is_some() {
            self.media_review_ui(ui, consent);
        }
        ui.separator();
        let assistant_project = project.filter(|_| consent.is_absolute());
        ui.horizontal(|ui| {
            let mut enabled = self.status.armed;
            if ui
                .add_enabled(
                    self.status.loaded
                        && !self.status.script_name.is_empty()
                        && (!self.busy() || enabled),
                    egui::Checkbox::new(
                        &mut enabled,
                        if self.status.assistant_grant.is_some()
                            || (!self.status.armed && assistant_project.is_some())
                        {
                            "Enable Handy for assistant"
                        } else {
                            "Enable Handy"
                        },
                    ),
                )
                .changed()
            {
                let lane = if enabled { Lane::Normal } else { Lane::Urgent };
                let action = if let Some(project) = assistant_project.filter(|_| enabled) {
                    DesktopPlaybackAction::ArmAssistant {
                        project: project.clone(),
                        consent: consent.to_path_buf(),
                        max_speed: self.max_speed,
                        min_pct: self.min_pct,
                        max_pct: self.max_pct,
                        sync_offset_ms: self.sync_offset_ms,
                    }
                } else {
                    DesktopPlaybackAction::Arm {
                        enabled,
                        max_speed: self.max_speed,
                        min_pct: self.min_pct,
                        max_pct: self.max_pct,
                    }
                };
                self.send(action, lane);
            }
            ui.checkbox(&mut self.auto_enable, "Turn on automatically")
                .on_hover_text("Enable the Handy whenever a video with a script opens");

            let state = if self.status.playing {
                "Playing"
            } else if self.status.assistant_grant.is_some() {
                "Assistant Handy control enabled"
            } else if self.status.armed {
                "Handy enabled"
            } else if self.status.loaded {
                "Paused / Handy disabled"
            } else {
                "No media loaded"
            };
            ui.strong(state);
            if self.status.limits_applied {
                ui.label("Motion limited by the configured speed or stroke range");
            }
            if self.status.armed {
                ui.label(format!(
                    "Session expires in {} s",
                    self.status.expires_in_ms / 1000
                ));
            }
        });
        ui.add_enabled_ui(!self.status.armed && !self.busy(), |ui| {
            ui.horizontal(|ui| {
                ui.label("Speed cap");
                ui.add(
                    egui::DragValue::new(&mut self.max_speed)
                        .range(1..=400)
                        .custom_formatter(|v, _| format!("{v:.0} units/s ({:.0} mm/s)", v * 1.25))
                        .custom_parser(|text| text.split_whitespace().next()?.parse().ok()),
                );
                ui.label("Stroke range");
                ui.add(
                    egui::DragValue::new(&mut self.min_pct)
                        .range(0..=99)
                        .suffix("%"),
                );
                ui.label("to");
                ui.add(
                    egui::DragValue::new(&mut self.max_pct)
                        .range(1..=100)
                        .suffix("%"),
                );
            });
        });
        ui.add_enabled_ui(!self.status.playing && !self.busy(), |ui| {
            ui.horizontal(|ui| {
                ui.label("Handy sync offset");
                ui.add(
                    egui::DragValue::new(&mut self.sync_offset_ms)
                        .range(-DESKTOP_SYNC_OFFSET_LIMIT_MS..=DESKTOP_SYNC_OFFSET_LIMIT_MS)
                        .suffix(" ms"),
                );
                if ui.button("Reset").clicked() {
                    self.sync_offset_ms = 0;
                }
                ui.small("Negative = earlier, positive = later");
            });
        });
        ui.small("Credentials: HANDY_API_KEY and HANDY_CONNECTION_KEY, supplied by secrets run.");
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.status.loaded && !self.busy(),
                    egui::Button::new("Play"),
                )
                .clicked()
            {
                self.send(
                    DesktopPlaybackAction::Play {
                        sync_offset_ms: self.sync_offset_ms,
                    },
                    Lane::Normal,
                );
            }
            if ui
                .add_enabled(self.status.loaded, egui::Button::new("Pause"))
                .clicked()
            {
                self.send(DesktopPlaybackAction::Pause, Lane::Urgent);
            }
            if ui.button(egui::RichText::new("STOP").strong()).clicked() {
                self.send(DesktopPlaybackAction::Stop, Lane::Stop);
            }
            ui.label(format!(
                "{:.2} / {:.2} s",
                self.status.position_ms as f64 / 1000.0,
                self.status.duration_ms as f64 / 1000.0
            ));
        });
        ui.add_enabled_ui(self.status.loaded, |ui| {
            let end = self.status.duration_ms.max(1);
            self.seek_ms = self.seek_ms.min(end);
            if ui
                .add(egui::Slider::new(&mut self.seek_ms, 0..=end).text("Seek (ms)"))
                .changed()
            {
                self.seek_edited = true;
            }
            if ui
                .add_enabled(!self.busy(), egui::Button::new("Apply seek"))
                .clicked()
            {
                self.send(
                    DesktopPlaybackAction::Seek {
                        position_ms: self.seek_ms,
                    },
                    Lane::Normal,
                );
            }
        });
        if self.status.loaded {
            ui.label(format!(
                "{} · {}",
                self.status.video_name, self.status.script_name
            ));
        }
        if !self.status.message.is_empty() {
            ui.label(&self.status.message);
        }
        if let Some(error) = &self.error {
            ui.colored_label(egui::Color32::LIGHT_RED, error);
        }
        if self.needs_repaint() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
    }
}

impl Drop for PlayerPanel {
    fn drop(&mut self) {
        // Never join or perform IPC on the GUI thread; the Engine also expires a
        // lost controller's heartbeat independently of this best-effort close.
        let _ = self.urgent.try_send(Job {
            id: self.next_id,
            action: DesktopPlaybackAction::Close,
            query: false,
            lane: Lane::Urgent,
        });
    }
}

fn adjacent_script(video: &str) -> String {
    if video.trim().is_empty() {
        String::new()
    } else {
        Path::new(video.trim())
            .with_extension("funscript")
            .to_string_lossy()
            .into_owned()
    }
}

fn worker(
    endpoint: PathBuf,
    bootstrap: PathBuf,
    requests: Receiver<Job>,
    replies: mpsc::Sender<Reply>,
) {
    let mut client: Option<SessionClient> = None;
    while let Ok(job) = requests.recv() {
        let result = (|| -> anyhow::Result<DesktopPlaybackStatus> {
            if client.is_none() {
                client = Some(SessionClient::connect(&endpoint, &bootstrap)?);
            }
            let directory = bootstrap
                .parent()
                .ok_or_else(|| anyhow::anyhow!("Engine state directory is missing"))?;
            let owner_proof =
                crate::project_package::read_local_owner_proof(directory, "handy-owner.token")?;
            let client = client.as_mut().expect("connected client");
            let budget = match job.lane {
                Lane::Normal => Duration::from_secs(15),
                Lane::Urgent | Lane::Stop => Duration::from_secs(5),
            };
            client.set_operation_deadline(Some(Instant::now() + budget));
            match client.execute(
                Command::DesktopPlayback {
                    action: job.action,
                    owner_proof,
                },
                None,
                None,
            )? {
                ResponseBody::DesktopPlayback(status) => Ok(*status),
                _ => anyhow::bail!("Engine returned an unexpected player response"),
            }
        })()
        .map_err(|error| error.to_string().chars().take(1000).collect());
        if replies
            .send(Reply {
                id: job.id,
                query: job.query,
                lane: job.lane,
                result,
            })
            .is_err()
        {
            break;
        }
    }
}

/// Ask the desktop (zenity, else kdialog) for a video or funscript file.
fn choose_file(script: bool, start: Option<&Path>) -> Option<PathBuf> {
    let (title, patterns) = if script {
        ("Choose a funscript", "*.funscript *.json")
    } else {
        ("Choose a video", "*.mp4 *.mkv *.webm *.mov *.avi *.m4v *.wmv *.flv *.ts")
    };
    let mut zenity = std::process::Command::new("zenity");
    zenity
        .arg("--file-selection")
        .arg(format!("--title={title}"))
        .arg(format!("--file-filter={title} | {patterns}"))
        .arg("--file-filter=All files | *");
    if let Some(dir) = start {
        zenity.arg(format!("--filename={}/", dir.display()));
    }
    let mut kdialog = std::process::Command::new("kdialog");
    kdialog
        .arg("--getopenfilename")
        .arg(start.unwrap_or(Path::new(".")))
        .arg(format!("{patterns}|{title}"));
    for mut command in [zenity, kdialog] {
        if let Ok(output) = command.stderr(std::process::Stdio::null()).output() {
            let chosen = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return (output.status.success() && !chosen.is_empty()).then(|| PathBuf::from(chosen));
        }
    }
    None
}

/// 1:05 or 1:02:03.
fn clock_text(ms: u64) -> String {
    let seconds = ms / 1000;
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturated_urgent_queue_does_not_block_stop() {
        let (normal, _normal_rx) = mpsc::sync_channel(0);
        let (urgent, _urgent_rx) = mpsc::sync_channel(0);
        let (stop, stop_rx) = mpsc::sync_channel(1);
        let (reply_tx, replies) = mpsc::channel();
        let mut panel = PlayerPanel {
            video: String::new(),
            script: String::new(),
            auto_script: false,
            max_speed: 150,
            min_pct: 35,
            max_pct: 65,
            sync_offset_ms: 0,
            seek_ms: 0,
            seek_edited: false,
            status: DesktopPlaybackStatus::default(),
            error: None,
            normal,
            urgent,
            stop,
            replies,
            normal_pending: 0,
            urgent_pending: 0,
            stop_pending: false,
            next_id: 1,
            applied_id: 0,
            last_poll: Instant::now(),
            auto_enable: true,
            connection_key: None,
            connection_sent: true,
            queued: std::collections::VecDeque::new(),
            video_view: pulsar_video::VideoView::new(),
            stroke_pct: 100,
            stroke_dirty: false,
            scrub: None,
            picking: None,
            logged_error: None,
            loop_start: None,
            loop_end: None,
            climax: ClimaxPreset::default(),
            climax_file: PathBuf::new(),
                strokes: Default::default(),
};

        panel.send(DesktopPlaybackAction::Pause, Lane::Urgent);
        assert!(panel.error.is_some());
        panel.send(DesktopPlaybackAction::Stop, Lane::Stop);
        panel.send(DesktopPlaybackAction::Stop, Lane::Stop);
        let job = stop_rx.try_recv().unwrap();
        assert!(matches!(job.action, DesktopPlaybackAction::Stop));
        assert!(stop_rx.try_recv().is_err());
        assert!(panel.stop_pending);

        reply_tx
            .send(Reply {
                id: job.id,
                query: false,
                lane: Lane::Stop,
                result: Ok(DesktopPlaybackStatus::default()),
            })
            .unwrap();
        panel.poll(false);
        assert!(!panel.stop_pending);
    }

    #[test]
    fn adjacent_script_keeps_the_selected_local_directory() {
        assert_eq!(adjacent_script("/media/clip.mp4"), "/media/clip.funscript");
        assert_eq!(
            adjacent_script("  /media/clip.webm  "),
            "/media/clip.funscript"
        );
        assert_eq!(adjacent_script(""), "");
    }
}

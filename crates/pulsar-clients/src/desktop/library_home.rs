//! Library home: a thumbnail grid of local folders and Stash scenes. A click plays the video.

use eframe::egui::{self, Color32, RichText, Sense, Vec2};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

const VIDEO_EXTENSIONS: [&str; 7] = ["mp4", "mkv", "webm", "mov", "avi", "m4v", "wmv"];
const CARD_WIDTH: f32 = 220.0;
const THUMB_HEIGHT: f32 = 124.0;
const CARD_HEIGHT: f32 = THUMB_HEIGHT + 52.0;
const THUMB_WORKERS: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Local,
    Stash,
}

#[derive(Clone)]
struct Item {
    title: String,
    video: PathBuf,
    script: Option<PathBuf>,
    thumb_url: Option<String>,
    missing: bool,
    /// File size in bytes (0 when unknown); used to spot duplicates.
    size: u64,
    /// How the script was found.
    link: Link,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Link {
    #[default]
    SameName,
    /// Picked by name similarity.
    Matched,
    /// Linked by the user.
    Linked,
}

enum Message {
    Folder(Option<PathBuf>),
    Items(Source, Result<Vec<Item>, String>),
    /// The user chose a funscript for a video (None: cancelled).
    Linked(PathBuf, Option<PathBuf>),
    /// A generation run finished.
    Generated(PathBuf, Result<PathBuf, String>),
    /// What the running generation is doing now.
    GenerationStage(String),
    Thumb(PathBuf, Option<egui::ColorImage>),
}

/// What the library asks the rest of the app to do.
pub(crate) enum LibraryAction {
    Play { video: PathBuf, script: Option<PathBuf> },
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Saved {
    folders: Vec<PathBuf>,
    stash_endpoint: Option<String>,
    #[serde(default)]
    advanced: bool,
    #[serde(default)]
    welcomed: bool,
    /// Video → funscript links made by the user.
    #[serde(default)]
    links: std::collections::BTreeMap<PathBuf, PathBuf>,
}

/// Background script generation, one video at a time.
#[derive(Default)]
struct Generation {
    queue: std::collections::VecDeque<PathBuf>,
    current: Option<(PathBuf, Arc<std::sync::atomic::AtomicBool>)>,
    stage: Option<String>,
    done: usize,
    failed: Vec<(PathBuf, String)>,
}

pub(crate) struct LibraryHome {
    source: Source,
    folders: Vec<PathBuf>,
    folder_input: String,
    stash_endpoint: String,
    local: Vec<Item>,
    stash: Vec<Item>,
    search: String,
    scripted_only: bool,
    loading: HashSet<u8>,
    error: Option<String>,
    tx: Sender<Message>,
    rx: Receiver<Message>,
    thumb_jobs: Sender<(PathBuf, Option<String>)>,
    thumbs: HashMap<PathBuf, egui::TextureHandle>,
    thumb_requested: HashSet<PathBuf>,
    loaded_once: bool,
    picking: bool,
    advanced: bool,
    welcomed: bool,
    links: std::collections::BTreeMap<PathBuf, PathBuf>,
    generation: Generation,
    duplicates_hidden: usize,
}

impl LibraryHome {
    pub(crate) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let (thumb_jobs, jobs_rx) = mpsc::channel::<(PathBuf, Option<String>)>();
        let jobs_rx = Arc::new(Mutex::new(jobs_rx));
        for _ in 0..THUMB_WORKERS {
            let jobs = jobs_rx.clone();
            let tx = tx.clone();
            thread::spawn(move || loop {
                let job = jobs.lock().ok().and_then(|rx| rx.recv().ok());
                let Some((video, url)) = job else { return };
                let image = make_thumbnail(&video, url.as_deref());
                if tx.send(Message::Thumb(video, image)).is_err() {
                    return;
                }
            });
        }
        let saved: Saved = std::fs::read(config_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            source: Source::Local,
            folders: saved.folders,
            folder_input: String::new(),
            stash_endpoint: saved
                .stash_endpoint
                .unwrap_or_else(|| "http://localhost:9999/graphql".into()),
            local: Vec::new(),
            stash: Vec::new(),
            search: String::new(),
            scripted_only: false,
            loading: HashSet::new(),
            error: None,
            tx,
            rx,
            thumb_jobs,
            thumbs: HashMap::new(),
            thumb_requested: HashSet::new(),
            loaded_once: false,
            picking: false,
            advanced: saved.advanced,
            welcomed: saved.welcomed,
            links: saved.links,
            generation: Generation::default(),
            duplicates_hidden: 0,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        !self.loading.is_empty() || self.generation.current.is_some()
    }

    /// Bottom-bar text for background work.
    pub(crate) fn job_label(&self) -> Option<String> {
        if let Some((video, _)) = &self.generation.current {
            let total = self.generation.done + self.generation.queue.len() + 1;
            return Some(format!(
                "Generating script {} of {}: {}{}",
                self.generation.done + 1,
                total,
                video.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned()),
                self.generation.stage.as_ref().map_or_else(String::new, |s| format!(" — {s}"))
            ));
        }
        (!self.loading.is_empty()).then(|| "Loading library".to_string())
    }

    fn generating(&self, video: &Path) -> Option<&'static str> {
        if self.generation.current.as_ref().is_some_and(|(v, _)| v == video) {
            Some("Generating…")
        } else if self.generation.queue.contains(&video.to_path_buf()) {
            Some("Queued")
        } else {
            None
        }
    }

    fn queue_generation(&mut self, video: PathBuf) {
        if self.generating(&video).is_none() {
            self.generation.queue.push_back(video);
        }
        self.start_next_generation();
    }

    fn stop_generation(&mut self) {
        self.generation.queue.clear();
        if let Some((_, cancel)) = &self.generation.current {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn start_next_generation(&mut self) {
        if self.generation.current.is_some() {
            return;
        }
        let Some(video) = self.generation.queue.pop_front() else {
            return;
        };
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.generation.current = Some((video.clone(), cancel.clone()));
        self.generation.stage = None;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let stages = tx.clone();
            let result = generate_script(&video, &cancel, &mut |line| {
                let _ = stages.send(Message::GenerationStage(line));
            });
            let _ = tx.send(Message::Generated(video, result));
        });
    }

    fn link_script(&mut self, video: &Path) {
        let tx = self.tx.clone();
        let video = video.to_path_buf();
        thread::spawn(move || {
            let chosen = choose_funscript(video.parent());
            let _ = tx.send(Message::Linked(video, chosen));
        });
    }

    fn set_link(&mut self, video: PathBuf, script: Option<PathBuf>) {
        match &script {
            Some(script) => {
                self.links.insert(video.clone(), script.clone());
            }
            None => {
                self.links.remove(&video);
            }
        }
        self.save();
        for item in self.local.iter_mut().chain(self.stash.iter_mut()) {
            if item.video == video {
                match &script {
                    Some(script) => {
                        item.script = Some(script.clone());
                        item.link = Link::Linked;
                    }
                    None => {
                        item.script = script_beside(&item.video);
                        item.link = Link::SameName;
                    }
                }
            }
        }
    }

    pub(crate) fn advanced(&self) -> bool {
        self.advanced
    }

    pub(crate) fn set_advanced(&mut self, advanced: bool) {
        self.advanced = advanced;
        self.save();
    }

    pub(crate) fn welcomed(&self) -> bool {
        self.welcomed
    }

    pub(crate) fn set_welcomed(&mut self) {
        self.welcomed = true;
        self.save();
    }

    pub(crate) fn folders(&self) -> &[PathBuf] {
        &self.folders
    }

    pub(crate) fn stash_scene_count(&self) -> Option<usize> {
        (!self.stash.is_empty()).then_some(self.stash.len())
    }

    pub(crate) fn stash_endpoint(&self) -> &str {
        &self.stash_endpoint
    }

    /// Open the system folder chooser; the chosen folder is added when it returns.
    pub(crate) fn pick_folder(&mut self) {
        if self.picking {
            return;
        }
        self.picking = true;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Message::Folder(choose_folder()));
        });
    }

    pub(crate) fn picking(&self) -> bool {
        self.picking
    }

    pub(crate) fn poll(&mut self, context: &egui::Context) {
        if !self.loaded_once {
            self.loaded_once = true;
            if self.folders.is_empty() {
                self.source = Source::Stash;
            }
            self.refresh(Source::Local);
            self.refresh(Source::Stash);
        }
        while let Ok(message) = self.rx.try_recv() {
            match message {
                Message::Folder(folder) => {
                    self.picking = false;
                    if let Some(folder) = folder {
                        self.add_folder(folder);
                    }
                }
                Message::Linked(video, Some(script)) => self.set_link(video, Some(script)),
                Message::Linked(_, None) => {}
                Message::GenerationStage(line) => self.generation.stage = Some(line),
                Message::Generated(video, result) => {
                    self.generation.current = None;
                    self.generation.stage = None;
                    match result {
                        Ok(script) => {
                            self.generation.done += 1;
                            self.set_link(video, Some(script));
                        }
                        Err(error) => {
                            self.generation.done += 1;
                            self.error = Some(format!(
                                "Could not generate a script for {}: {error}",
                                video.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
                            ));
                            self.generation.failed.push((video, error));
                        }
                    }
                    if self.generation.queue.is_empty() {
                        self.generation.done = 0;
                    }
                    self.start_next_generation();
                }
                Message::Items(source, result) => {
                    self.loading.remove(&(source as u8));
                    match result {
                        Ok(items) => match source {
                            Source::Local => self.local = items,
                            Source::Stash => self.stash = items,
                        },
                        Err(error) => self.error = Some(error),
                    }
                }
                Message::Thumb(video, Some(image)) => {
                    let texture = context.load_texture(
                        video.to_string_lossy(),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.thumbs.insert(video, texture);
                }
                Message::Thumb(_, None) => {}
            }
            context.request_repaint();
        }
        if self.busy() {
            context.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn save(&self) {
        let saved = Saved {
            folders: self.folders.clone(),
            stash_endpoint: Some(self.stash_endpoint.clone()),
            advanced: self.advanced,
            welcomed: self.welcomed,
            links: self.links.clone(),
        };
        let path = config_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&saved) {
            let _ = std::fs::write(path, bytes);
        }
    }

    fn refresh(&mut self, source: Source) {
        self.loading.insert(source as u8);
        self.error = None;
        let tx = self.tx.clone();
        match source {
            Source::Local => {
                let folders = self.folders.clone();
                let links = self.links.clone();
                thread::spawn(move || {
                    let mut items = Vec::new();
                    for folder in &folders {
                        scan_folder(folder, 0, &mut items);
                    }
                    resolve_scripts(&mut items, &links);
                    items.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
                    let _ = tx.send(Message::Items(Source::Local, Ok(items)));
                });
            }
            Source::Stash => {
                let endpoint = self.stash_endpoint.clone();
                let links = self.links.clone();
                thread::spawn(move || {
                    let result = fetch_stash(&endpoint).map(|mut items| {
                        resolve_scripts(&mut items, &links);
                        items
                    });
                    let _ = tx.send(Message::Items(Source::Stash, result));
                });
            }
        }
    }

    fn add_folder(&mut self, folder: PathBuf) {
        if folder.is_dir() && !self.folders.contains(&folder) {
            self.folders.push(folder);
            self.save();
            self.source = Source::Local;
            self.refresh(Source::Local);
        } else if !folder.is_dir() {
            self.error = Some(format!("Not a folder: {}", folder.display()));
        }
    }

    pub(crate) fn ui(&mut self, ui: &mut egui::Ui) -> Option<LibraryAction> {
        for file in ui.input(|input| input.raw.dropped_files.clone()) {
            if let Some(path) = file.path {
                if path.is_dir() {
                    self.add_folder(path);
                }
            }
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.source, Source::Local, RichText::new("This computer").size(16.0));
            ui.selectable_value(&mut self.source, Source::Stash, RichText::new("Stash").size(16.0));
            ui.add_space(16.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Search videos…")
                    .desired_width(240.0),
            );
            ui.checkbox(&mut self.scripted_only, "Only with script");
            if self.busy() {
                ui.spinner();
            } else if ui.button("⟳ Refresh").clicked() {
                self.refresh(self.source);
            }
        });
        match self.source {
            Source::Local => {
                ui.horizontal(|ui| {
                    if ui.add_enabled(!self.picking, egui::Button::new("📁 Choose folder…")).clicked() {
                        self.pick_folder();
                    }
                    ui.label("or paste a path:");
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut self.folder_input)
                            .hint_text("paste a folder path, or drop a folder on this window")
                            .desired_width(360.0),
                    );
                    let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui.button("Add").clicked() || enter) && !self.folder_input.trim().is_empty() {
                        let folder = PathBuf::from(self.folder_input.trim());
                        self.folder_input.clear();
                        self.add_folder(folder);
                    }
                });
                let mut remove = None;
                ui.horizontal_wrapped(|ui| {
                    for (index, folder) in self.folders.iter().enumerate() {
                        let name = folder.file_name().map_or_else(
                            || folder.display().to_string(),
                            |n| n.to_string_lossy().into_owned(),
                        );
                        if ui
                            .button(format!("📁 {name}  ✕"))
                            .on_hover_text(format!("{}\nClick to remove from the library", folder.display()))
                            .clicked()
                        {
                            remove = Some(index);
                        }
                    }
                });
                if let Some(index) = remove {
                    self.folders.remove(index);
                    self.save();
                    self.refresh(Source::Local);
                }
            }
            Source::Stash => {
                ui.horizontal(|ui| {
                    ui.label("Stash address:");
                    let field = ui.add(egui::TextEdit::singleline(&mut self.stash_endpoint).desired_width(300.0));
                    if field.lost_focus() {
                        self.save();
                    }
                });
            }
        }
        if let Some(error) = &self.error {
            ui.colored_label(Color32::from_rgb(230, 120, 90), error);
        }
        ui.separator();

        let needle = self.search.to_lowercase();
        let scripted_only = self.scripted_only;
        let items: Vec<Item> = match self.source {
            Source::Local => &self.local,
            Source::Stash => &self.stash,
        }
        .iter()
        .filter(|item| !scripted_only || item.script.is_some())
        .filter(|item| needle.is_empty() || item.title.to_lowercase().contains(&needle))
        .cloned()
        .collect();
        let before = items.len();
        let items = dedupe(items);
        self.duplicates_hidden = before - items.len();

        let unscripted: Vec<PathBuf> = items
            .iter()
            .filter(|item| item.script.is_none() && !item.missing && self.generating(&item.video).is_none())
            .map(|item| item.video.clone())
            .collect();
        ui.horizontal(|ui| {
            if !unscripted.is_empty()
                && ui
                    .button(format!("✨ Generate scripts for {} videos without one", unscripted.len()))
                    .on_hover_text("Runs in the background, one video at a time. Each script is saved beside its video.")
                    .clicked()
            {
                for video in unscripted {
                    self.queue_generation(video);
                }
            }
            if let Some(label) = self.job_label().filter(|_| self.generation.current.is_some()) {
                ui.spinner();
                ui.label(label);
                if ui.button("Stop").clicked() {
                    self.stop_generation();
                }
            }
            if self.duplicates_hidden > 0 {
                ui.label(
                    RichText::new(format!("{} likely duplicates hidden", self.duplicates_hidden)).weak(),
                )
                .on_hover_text("Same file size or the same name apart from quality tags. The copy with a script is shown.");
            }
        });

        if items.is_empty() && !self.busy() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                let hint = match self.source {
                    Source::Local if self.folders.is_empty() => {
                        "Add a folder with your videos to get started.\nVideos with a .funscript beside them play on your device."
                    }
                    Source::Stash => "No Stash scenes found. Check that Stash is running and the address above is right.",
                    _ => "No videos match.",
                };
                ui.label(RichText::new(hint).size(16.0).weak());
            });
            return None;
        }

        let mut action = None;
        let columns = ((ui.available_width() + 12.0) / (CARD_WIDTH + 12.0)).floor().max(1.0) as usize;
        let rows = items.len().div_ceil(columns);
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, CARD_HEIGHT + 12.0, rows, |ui, range| {
            for row in range {
                ui.horizontal(|ui| {
                    for item in items.iter().skip(row * columns).take(columns) {
                        match self.card(ui, item) {
                            CardAction::Play => {
                                action = Some(LibraryAction::Play {
                                    video: item.video.clone(),
                                    script: item.script.clone(),
                                });
                            }
                            CardAction::Generate => self.queue_generation(item.video.clone()),
                            CardAction::Link => self.link_script(&item.video),
                            CardAction::Unlink => self.set_link(item.video.clone(), None),
                            CardAction::None => {}
                        }
                        ui.add_space(12.0);
                    }
                });
                ui.add_space(12.0);
            }
        });
        action
    }

    /// Draws one card and reports what the user did with it.
    fn card(&mut self, ui: &mut egui::Ui, item: &Item) -> CardAction {
        let (rect, response) = ui.allocate_exact_size(Vec2::new(CARD_WIDTH, CARD_HEIGHT), Sense::click());
        if !self.thumb_requested.contains(&item.video) && !item.missing {
            self.thumb_requested.insert(item.video.clone());
            let _ = self.thumb_jobs.send((item.video.clone(), item.thumb_url.clone()));
        }
        let painter = ui.painter_at(rect);
        let hovered = response.hovered() && !item.missing;
        let background = if hovered { Color32::from_gray(52) } else { Color32::from_gray(34) };
        painter.rect_filled(rect, 8.0, background);
        let thumb_rect = egui::Rect::from_min_size(rect.min, Vec2::new(CARD_WIDTH, THUMB_HEIGHT));
        match self.thumbs.get(&item.video) {
            Some(texture) => {
                painter.image(
                    texture.id(),
                    thumb_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            None => {
                painter.rect_filled(thumb_rect, 8.0, Color32::from_gray(24));
                painter.text(thumb_rect.center(), egui::Align2::CENTER_CENTER, "🎞", egui::FontId::proportional(28.0), Color32::from_gray(90));
            }
        }
        if hovered {
            painter.text(thumb_rect.center(), egui::Align2::CENTER_CENTER, "▶", egui::FontId::proportional(42.0), Color32::from_white_alpha(220));
        }
        let title = truncate(&item.title, 30);
        painter.text(
            egui::pos2(rect.min.x + 8.0, thumb_rect.max.y + 8.0),
            egui::Align2::LEFT_TOP,
            title,
            egui::FontId::proportional(14.0),
            Color32::from_gray(225),
        );
        let generating = self.generating(&item.video);
        let (badge, color) = if item.missing {
            ("File not found", Color32::from_rgb(200, 110, 90))
        } else if let Some(state) = generating {
            (state, Color32::from_rgb(220, 180, 80))
        } else if item.script.is_some() {
            match item.link {
                Link::SameName => ("● Script", Color32::from_rgb(90, 200, 120)),
                Link::Matched => ("● Script (matched by name)", Color32::from_rgb(120, 190, 220)),
                Link::Linked => ("● Script (linked)", Color32::from_rgb(90, 200, 120)),
            }
        } else {
            ("No script", Color32::from_gray(130))
        };
        painter.text(
            egui::pos2(rect.min.x + 8.0, thumb_rect.max.y + 30.0),
            egui::Align2::LEFT_TOP,
            badge,
            egui::FontId::proportional(12.0),
            color,
        );
        let mut result = CardAction::None;
        if !item.missing && item.script.is_none() && generating.is_none() {
            let button = egui::Rect::from_min_size(
                egui::pos2(rect.max.x - 92.0, thumb_rect.max.y + 26.0),
                Vec2::new(84.0, 20.0),
            );
            if ui
                .put(button, egui::Button::new(RichText::new("✨ Generate").small()))
                .on_hover_text("Make a script for this video in the background")
                .clicked()
            {
                result = CardAction::Generate;
            }
        }
        let hover = match &item.script {
            Some(script) => format!(
                "{}\nScript: {}\nRight-click to link a different funscript",
                item.video.display(),
                script.display()
            ),
            None => format!("{}\nRight-click to link a funscript", item.video.display()),
        };
        let response = response.on_hover_text(hover);
        response.context_menu(|ui| {
            if ui.button("🔗 Link a funscript…").clicked() {
                result = CardAction::Link;
                ui.close_menu();
            }
            if item.link == Link::Linked && ui.button("Remove link").clicked() {
                result = CardAction::Unlink;
                ui.close_menu();
            }
            if !item.missing && generating.is_none() && ui.button("✨ Generate a new script").clicked() {
                result = CardAction::Generate;
                ui.close_menu();
            }
        });
        if response.clicked() && !item.missing {
            result = CardAction::Play;
        }
        result
    }
}

enum CardAction {
    None,
    Play,
    Generate,
    Link,
    Unlink,
}

/// Words of a file name without extension, quality tags and punctuation.
fn name_words(name: &str) -> Vec<String> {
    const NOISE: &[&str] = &[
        "4k", "uhd", "hd", "fhd", "sd", "x264", "x265", "h264", "h265", "hevc", "avc", "web", "webrip",
        "webdl", "dl", "bluray", "mp4", "mkv", "funscript", "the", "a", "and", "of", "remux", "hq", "lq",
        "60fps", "30fps", "vr", "sbs", "180", "360", "lr", "tb", "fisheye", "script",
    ];
    let stem = Path::new(name).file_stem().map_or_else(|| name.to_string(), |s| s.to_string_lossy().into_owned());
    stem.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter(|w| !NOISE.contains(w))
        // 1080p, 720p, 2160p
        .filter(|w| !(w.ends_with('p') && w.len() >= 4 && w[..w.len() - 1].chars().all(|c| c.is_ascii_digit())))
        .map(str::to_string)
        .collect()
}

/// How alike two names are, 0..1 (shared words over all words, with a bonus for containment).
fn name_similarity(a: &[String], b: &[String]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let a_set: HashSet<&String> = a.iter().collect();
    let b_set: HashSet<&String> = b.iter().collect();
    let shared = a_set.intersection(&b_set).count() as f32;
    let jaccard = shared / a_set.union(&b_set).count() as f32;
    let smaller = a_set.len().min(b_set.len()) as f32;
    let contained = shared / smaller;
    if contained >= 1.0 && smaller >= 2.0 {
        jaccard.max(0.75)
    } else {
        jaccard
    }
}

/// Fill in scripts: user links first, then a same-name funscript, then the most similar
/// funscript name in the same folder (or anywhere in the library when unambiguous).
fn resolve_scripts(items: &mut [Item], links: &std::collections::BTreeMap<PathBuf, PathBuf>) {
    let mut dirs: HashSet<PathBuf> = HashSet::new();
    for item in items.iter() {
        if let Some(dir) = item.video.parent() {
            dirs.insert(dir.to_path_buf());
        }
    }
    let mut scripts: Vec<(PathBuf, Vec<String>)> = Vec::new();
    for dir in &dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("funscript")) {
                let words = name_words(&path.to_string_lossy());
                scripts.push((path, words));
            }
        }
    }
    let used: HashSet<PathBuf> = items
        .iter()
        .filter_map(|item| item.script.clone())
        .chain(links.values().cloned())
        .collect();
    for item in items.iter_mut() {
        if let Some(script) = links.get(&item.video).filter(|s| s.is_file()) {
            item.script = Some(script.clone());
            item.link = Link::Linked;
            continue;
        }
        if item.script.is_some() || item.missing {
            continue;
        }
        let words = name_words(&item.video.to_string_lossy());
        let mut best: Option<(f32, &PathBuf)> = None;
        let mut runner_up = 0.0f32;
        for (path, script_words) in &scripts {
            if used.contains(path) {
                continue;
            }
            let mut score = name_similarity(&words, script_words);
            if path.parent() == item.video.parent() {
                score += 0.1;
            }
            if best.is_none_or(|(b, _)| score > b) {
                runner_up = best.map_or(runner_up, |(b, _)| b);
                best = Some((score, path));
            } else {
                runner_up = runner_up.max(score);
            }
        }
        if let Some((score, path)) = best {
            if score >= 0.6 && score - runner_up >= 0.1 {
                item.script = Some(path.clone());
                item.link = Link::Matched;
            }
        }
    }
}

/// Hide likely duplicates: same file, same size, or the same name apart from quality tags.
/// Keeps the copy with a script, then one that exists, then the larger file.
fn dedupe(items: Vec<Item>) -> Vec<Item> {
    let rank = |item: &Item| (item.script.is_some(), !item.missing, item.size);
    let mut kept: Vec<Item> = Vec::new();
    let mut by_path: HashMap<PathBuf, usize> = HashMap::new();
    let mut by_size: HashMap<u64, usize> = HashMap::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for item in items {
        let path = std::fs::canonicalize(&item.video).unwrap_or_else(|_| item.video.clone());
        let name = name_words(&item.video.to_string_lossy()).join(" ");
        let existing = by_path
            .get(&path)
            .or_else(|| (item.size > 1_000_000).then(|| by_size.get(&item.size)).flatten())
            .or_else(|| (!name.is_empty()).then(|| by_name.get(&name)).flatten())
            .copied();
        match existing {
            Some(index) => {
                if rank(&item) > rank(&kept[index]) {
                    kept[index] = item;
                }
            }
            None => {
                let index = kept.len();
                by_path.insert(path, index);
                if item.size > 1_000_000 {
                    by_size.insert(item.size, index);
                }
                if !name.is_empty() {
                    by_name.insert(name, index);
                }
                kept.push(item);
            }
        }
    }
    kept
}

/// Draft a script for one video: GoblinScript when it is installed (crate::goblin), else
/// `pulsar generate`. The script goes beside the video when that folder is writable,
/// otherwise into Pulsar's own folder.
fn generate_script(
    video: &Path,
    cancel: &std::sync::atomic::AtomicBool,
    stage: &mut dyn FnMut(String),
) -> Result<PathBuf, String> {
    let beside = video.with_extension("funscript");
    let writable = video.parent().is_some_and(|dir| {
        let probe = dir.join(".pulsar-write-check");
        let ok = std::fs::OpenOptions::new().write(true).create_new(true).open(&probe).is_ok();
        let _ = std::fs::remove_file(&probe);
        ok
    });
    let output = if writable && !beside.exists() {
        beside
    } else {
        let dir = cache_dir().with_file_name("generated");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        dir.join(video.with_extension("funscript").file_name().unwrap_or_default())
    };
    if crate::goblin::binary().is_some() {
        return crate::goblin::generate(video, &output, cancel, stage)
            .map(|()| output)
            .map_err(|e| truncate(&e.to_string(), 200));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(exe)
        .arg("generate")
        .arg(video)
        .arg("-o")
        .arg(&output)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start the generator: {e}"))?;
    let stderr = child.stderr.take();
    let reader = thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut stderr) = stderr {
            let _ = std::io::Read::read_to_string(&mut stderr, &mut text);
        }
        text
    });
    loop {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("stopped".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = reader.join().unwrap_or_default();
                if status.success() && output.is_file() {
                    return Ok(output);
                }
                let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("generator failed");
                return Err(truncate(last.trim(), 160));
            }
            Ok(None) => thread::sleep(std::time::Duration::from_millis(200)),
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Ask the desktop for a funscript file.
fn choose_funscript(start: Option<&Path>) -> Option<PathBuf> {
    let mut zenity = Command::new("zenity");
    zenity
        .args(["--file-selection", "--title=Link a funscript", "--file-filter=Funscripts | *.funscript *.json", "--file-filter=All files | *"]);
    if let Some(dir) = start {
        zenity.arg(format!("--filename={}/", dir.display()));
    }
    let mut kdialog = Command::new("kdialog");
    kdialog
        .arg("--getopenfilename")
        .arg(start.unwrap_or(Path::new(".")))
        .arg("*.funscript *.json|Funscripts");
    for mut command in [zenity, kdialog] {
        if let Ok(output) = command.stderr(std::process::Stdio::null()).output() {
            let chosen = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return (output.status.success() && !chosen.is_empty()).then(|| PathBuf::from(chosen));
        }
    }
    None
}

/// Ask the desktop for a folder with zenity or kdialog. None if cancelled or unavailable.
fn choose_folder() -> Option<PathBuf> {
    let attempts: [(&str, &[&str]); 2] = [
        ("zenity", &["--file-selection", "--directory", "--title=Choose your videos folder"]),
        ("kdialog", &["--getexistingdirectory", "."]),
    ];
    for (program, args) in attempts {
        if let Ok(output) = Command::new(program).args(args).stderr(std::process::Stdio::null()).output() {
            let chosen = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return (output.status.success() && !chosen.is_empty()).then(|| PathBuf::from(chosen));
        }
    }
    None
}

fn config_path() -> PathBuf {
    if let Some(state) = std::env::var_os("PULSAR_STATE_DIR") {
        return PathBuf::from(state).join("library.json");
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("pulsar").join("library.json")
}

fn cache_dir() -> PathBuf {
    if let Some(state) = std::env::var_os("PULSAR_STATE_DIR") {
        return PathBuf::from(state).join("thumbnails");
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"));
    base.join("pulsar").join("thumbnails")
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max - 1).collect::<String>())
    }
}

fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.iter().any(|v| e.eq_ignore_ascii_case(v)))
}

fn script_beside(video: &Path) -> Option<PathBuf> {
    let script = video.with_extension("funscript");
    script.is_file().then_some(script)
}

fn scan_folder(folder: &Path, depth: usize, items: &mut Vec<Item>) {
    if depth > 8 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if path.is_dir() {
            scan_folder(&path, depth + 1, items);
        } else if is_video(&path) {
            items.push(Item {
                title: path.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned()),
                script: script_beside(&path),
                size: entry.metadata().map_or(0, |m| m.len()),
                video: path,
                thumb_url: None,
                missing: false,
                link: Link::SameName,
            });
        }
    }
}

fn is_web_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn fetch_stash(endpoint: &str) -> Result<Vec<Item>, String> {
    if !is_web_url(endpoint) {
        return Err("The Stash address must start with http:// or https://".into());
    }
    let query = r#"{"query":"{findScenes(filter:{per_page:-1,sort:\"title\",direction:ASC}){scenes{title interactive files{path} paths{screenshot}}}}"}"#;
    let output = Command::new("curl")
        .args(["-s", "-m", "30", "-H", "Content-Type: application/json", "--data-binary", query, "--", endpoint])
        .output()
        .map_err(|e| format!("Could not run curl to reach Stash: {e}"))?;
    if !output.status.success() {
        return Err(format!("Could not reach Stash at {endpoint}. Is it running?"));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|_| format!("Stash at {endpoint} sent an unexpected reply."))?;
    let scenes = value["data"]["findScenes"]["scenes"]
        .as_array()
        .ok_or_else(|| "Stash returned no scene list.".to_string())?;
    let mut items = Vec::new();
    for scene in scenes {
        let Some(path) = scene["files"][0]["path"].as_str() else { continue };
        let video = PathBuf::from(path);
        let title = scene["title"]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| video.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned()));
        let missing = !video.is_file();
        items.push(Item {
            title,
            script: if missing { None } else { script_beside(&video) },
            thumb_url: scene["paths"]["screenshot"].as_str().map(str::to_string),
            size: std::fs::metadata(&video).map_or(0, |m| m.len()),
            video,
            missing,
            link: Link::SameName,
        });
    }
    Ok(items)
}

fn make_thumbnail(video: &Path, url: Option<&str>) -> Option<egui::ColorImage> {
    let dir = cache_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let key = Sha256::digest(video.to_string_lossy().as_bytes());
    let file = dir.join(format!("{:x}.jpg", key));
    if !file.is_file() {
        let ok = match url {
            Some(url) if is_web_url(url) => Command::new("curl")
                .args(["-s", "-f", "-m", "20", "-o"])
                .arg(&file)
                .arg("--")
                .arg(url)
                .status()
                .is_ok_and(|s| s.success()),
            Some(_) => false,
            None => Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-y", "-ss", "8", "-i"])
                .arg(video)
                .args(["-frames:v", "1", "-vf", "scale=440:-2:out_range=full,format=yuvj420p", "-q:v", "5"])
                .arg(&file)
                .status()
                .is_ok_and(|s| s.success()),
        };
        if !ok || !file.is_file() {
            let _ = std::fs::remove_file(&file);
            return None;
        }
    }
    let image = image::open(&file).ok()?.thumbnail(440, 248).to_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw()))
}

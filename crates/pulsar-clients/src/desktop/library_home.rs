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
}

enum Message {
    Folder(Option<PathBuf>),
    Items(Source, Result<Vec<Item>, String>),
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
        }
    }

    pub(crate) fn busy(&self) -> bool {
        !self.loading.is_empty()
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
                thread::spawn(move || {
                    let mut items = Vec::new();
                    for folder in &folders {
                        scan_folder(folder, 0, &mut items);
                    }
                    items.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
                    let _ = tx.send(Message::Items(Source::Local, Ok(items)));
                });
            }
            Source::Stash => {
                let endpoint = self.stash_endpoint.clone();
                thread::spawn(move || {
                    let _ = tx.send(Message::Items(Source::Stash, fetch_stash(&endpoint)));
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
                        if self.card(ui, item) {
                            action = Some(LibraryAction::Play {
                                video: item.video.clone(),
                                script: item.script.clone(),
                            });
                        }
                        ui.add_space(12.0);
                    }
                });
                ui.add_space(12.0);
            }
        });
        action
    }

    /// Draws one card; returns true when it was clicked to play.
    fn card(&mut self, ui: &mut egui::Ui, item: &Item) -> bool {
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
        let (badge, color) = if item.missing {
            ("File not found", Color32::from_rgb(200, 110, 90))
        } else if item.script.is_some() {
            ("● Script", Color32::from_rgb(90, 200, 120))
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
        let response = response.on_hover_text(item.video.display().to_string());
        response.clicked() && !item.missing
    }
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
                video: path,
                thumb_url: None,
                missing: false,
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
            video,
            missing,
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
                .args(["-frames:v", "1", "-vf", "scale=440:-2", "-q:v", "5"])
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

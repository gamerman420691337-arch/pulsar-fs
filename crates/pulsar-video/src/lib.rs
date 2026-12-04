//! In-app video through libmpv's render API. The embedded mpv draws into an OpenGL
//! framebuffer that egui blits into the Player, with hardware decoding and audio.
//! It also listens on a private IPC socket so the Engine drives playback (open, seek,
//! pause, clock) exactly as it drives a standalone mpv. If embedding fails, the Engine
//! falls back to its own mpv window.
#![allow(unsafe_code)]

use eframe::egui::{self, Color32, Sense, Vec2};
use eframe::glow::{self, HasContext as _};
use libmpv2::render::{mpv_render_update, OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};
use libmpv2::Mpv;
use std::cell::RefCell;
use std::ffi::{c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

type ProcAddress = &'static dyn Fn(&CStr) -> *const c_void;

fn gl_proc(ctx: &ProcAddress, name: &str) -> *mut c_void {
    CString::new(name).map_or(std::ptr::null_mut(), |name| ctx(&name).cast_mut())
}

struct Framebuffer {
    fbo: glow::NativeFramebuffer,
    texture: glow::NativeTexture,
    width: i32,
    height: i32,
}

/// Field order matters: the render context must drop before mpv.
struct Embedded {
    render: RenderContext<'static>,
    mpv: Mpv,
    gl: Arc<glow::Context>,
    framebuffer: Option<Framebuffer>,
}

thread_local! {
    static EMBEDDED: RefCell<Option<Embedded>> = const { RefCell::new(None) };
}

/// The IPC socket the Engine attaches to (inside the private player directory).
pub fn socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join("player").join("embedded.sock")
}

/// Start the embedded player. Call once from the eframe creation context.
pub fn init(cc: &eframe::CreationContext<'_>, socket: &Path) -> Result<(), String> {
    let gl = cc.gl.clone().ok_or("no OpenGL renderer")?;
    let proc_address = cc.get_proc_address.ok_or("no OpenGL function lookup")?;
    // SAFETY: the lookup belongs to the window's GL display, which lives as long as the app.
    let proc_address: ProcAddress = unsafe { std::mem::transmute(proc_address) };
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    let _ = std::fs::remove_file(socket);
    let socket_text = socket.to_str().ok_or("socket path is not UTF-8")?.to_string();
    let mpv = Mpv::with_initializer(|init| {
        init.set_property("vo", "libmpv")?;
        init.set_property("hwdec", "auto-safe")?;
        init.set_property("config", "no")?;
        init.set_property("load-scripts", "no")?;
        init.set_property("ytdl", "no")?;
        init.set_property("osc", "no")?;
        init.set_property("access-references", "no")?;
        init.set_property("input-default-bindings", "no")?;
        init.set_property("input-vo-keyboard", "no")?;
        init.set_property("keep-open", "yes")?;
        init.set_property("idle", "yes")?;
        init.set_property("pause", "yes")?;
        init.set_property("audio-client-name", "Pulsar")?;
        init.set_property("input-ipc-server", socket_text.as_str())?;
        Ok(())
    })
    .map_err(|e| format!("libmpv: {e}"))?;
    let render = mpv
        .create_render_context([
            RenderParam::ApiType(RenderParamApiType::OpenGl),
            RenderParam::InitParams(OpenGLInitParams {
                get_proc_address: gl_proc,
                ctx: proc_address,
            }),
        ])
        .map_err(|e| format!("libmpv render: {e}"))?;
    // SAFETY: `render` is stored next to `mpv` in `Embedded`, declared first so it drops first.
    let mut render: RenderContext<'static> = unsafe { std::mem::transmute(render) };
    let egui_ctx = cc.egui_ctx.clone();
    render.set_update_callback(move || egui_ctx.request_repaint());
    EMBEDDED.with(|slot| {
        *slot.borrow_mut() = Some(Embedded {
            render,
            mpv,
            gl,
            framebuffer: None,
        })
    });
    Ok(())
}

fn embedded<T>(f: impl FnOnce(&mut Embedded) -> T) -> Option<T> {
    EMBEDDED.with(|slot| slot.borrow_mut().as_mut().map(f))
}

pub fn is_embedded() -> bool {
    EMBEDDED.with(|slot| slot.borrow().is_some())
}

impl Embedded {
    /// Render the current frame into our framebuffer (resized to `width`×`height` px).
    fn render_frame(&mut self, width: i32, height: i32) -> Option<(glow::NativeFramebuffer, i32, i32)> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let gl = self.gl.clone();
        let mut reallocated = false;
        if self.framebuffer.as_ref().is_none_or(|f| f.width != width || f.height != height) {
            unsafe {
                if let Some(old) = self.framebuffer.take() {
                    gl.delete_framebuffer(old.fbo);
                    gl.delete_texture(old.texture);
                }
                let texture = gl.create_texture().ok()?;
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    width,
                    height,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                gl.bind_texture(glow::TEXTURE_2D, None);
                let fbo = gl.create_framebuffer().ok()?;
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    0,
                );
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                self.framebuffer = Some(Framebuffer {
                    fbo,
                    texture,
                    width,
                    height,
                });
            }
            reallocated = true;
        }
        let fbo = self.framebuffer.as_ref()?.fbo;
        let flags = self.render.update().unwrap_or(0);
        if reallocated || flags & mpv_render_update::Frame != 0 {
            let _ = self.render.render::<ProcAddress>(fbo.0.get() as i32, width, height, true);
            unsafe { gl.bind_framebuffer(glow::FRAMEBUFFER, None) };
        }
        Some((fbo, width, height))
    }
}

pub struct VideoView {
    path: Option<PathBuf>,
    anchor_ms: u64,
    anchor_at: Instant,
    playing: bool,
    pending_seek: Option<(u64, Instant)>,
    pub fullscreen: bool,
}

impl VideoView {
    pub fn new() -> Self {
        Self {
            path: None,
            anchor_ms: 0,
            anchor_at: Instant::now(),
            playing: false,
            pending_seek: None,
            fullscreen: false,
        }
    }

    /// Current playback position: from the embedded player when there is one.
    pub fn position_ms(&self) -> u64 {
        if let Some((target, at)) = self.pending_seek {
            if at.elapsed().as_millis() < 1_500 {
                return target;
            }
        }
        embedded(|e| e.mpv.get_property::<f64>("time-pos").ok())
            .flatten()
            .map(|s| (s.max(0.0) * 1000.0) as u64)
            .unwrap_or_else(|| {
                if self.playing {
                    self.anchor_ms + self.anchor_at.elapsed().as_millis() as u64
                } else {
                    self.anchor_ms
                }
            })
    }

    /// Show `position_ms` on the seek bar while the Engine seeks.
    pub fn jump(&mut self, position_ms: u64) {
        self.pending_seek = Some((position_ms, Instant::now()));
    }

    /// Follow the Engine's reported state.
    pub fn sync(&mut self, video: Option<&Path>, position_ms: u64, playing: bool) {
        self.path = video.map(Path::to_path_buf);
        if let Some((target, _)) = self.pending_seek {
            if target.abs_diff(position_ms) < 1_500 {
                self.pending_seek = None;
            }
        }
        self.anchor_ms = position_ms;
        self.anchor_at = Instant::now();
        self.playing = playing;
    }

    /// Draw the video into `size`. Double-click toggles fullscreen.
    pub fn ui(&mut self, ui: &mut egui::Ui, size: Vec2) {
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        ui.painter().rect_filled(rect, 4.0, Color32::BLACK);
        let pixels_per_point = ui.ctx().pixels_per_point();
        let width = (rect.width() * pixels_per_point).round() as i32;
        let height = (rect.height() * pixels_per_point).round() as i32;
        let loaded = self.path.is_some()
            && embedded(|e| !e.mpv.get_property::<bool>("idle-active").unwrap_or(true)).unwrap_or(false);
        let frame = if loaded {
            embedded(|e| e.render_frame(width, height)).flatten()
        } else {
            None
        };
        match frame {
            Some((fbo, fb_width, fb_height)) => {
                let callback = eframe::egui_glow::CallbackFn::new(move |info, painter| {
                    let gl = painter.gl();
                    unsafe {
                        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                        let screen_height = info.screen_size_px[1] as f32;
                        let ppp = info.pixels_per_point;
                        gl.blit_framebuffer(
                            0,
                            0,
                            fb_width,
                            fb_height,
                            (rect.min.x * ppp) as i32,
                            (screen_height - rect.max.y * ppp) as i32,
                            (rect.max.x * ppp) as i32,
                            (screen_height - rect.min.y * ppp) as i32,
                            glow::COLOR_BUFFER_BIT,
                            glow::LINEAR,
                        );
                        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                    }
                });
                ui.painter().add(egui::PaintCallback {
                    rect,
                    callback: Arc::new(callback),
                });
            }
            None => {
                let text = if self.path.is_none() {
                    "Choose a video in Library → Videos"
                } else if is_embedded() {
                    "Loading video…"
                } else {
                    "The video plays in its own window"
                };
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    text,
                    egui::FontId::proportional(18.0),
                    Color32::GRAY,
                );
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

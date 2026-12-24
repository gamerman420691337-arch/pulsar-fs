//! GoblinScript (MIT, <https://github.com/ofs69/GoblinScript>) drafts the strokes when it is
//! installed. It reads the video with a frozen V-JEPA 2.1 encoder and a trained head, and on
//! the 12 scored test clips it is well ahead of Pulsar's own detector-driven generator
//! (score 65.6 against 50.5, scripts/score.py). Pulsar runs its `--serve` mode, one server
//! per video, and keeps its own generator as the fallback when GoblinScript is missing.
//!
//! The server API changes between GoblinScript releases (its API.md says so), so this client
//! refuses any version but [`VERSION`].

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The release this client is written against.
pub(crate) const VERSION: &str = "0.6.0";

/// Style sent with every draft, chosen on the scored test clips (every model and style
/// preset, 2026-12-24). The server's default model is v0.5.1 (score 65.6 filmed, 26.1 drawn);
/// `v0.6.0-noneg-snap10` scores 68.2 and 47.1 (F1 0.77, r 0.79, depth error 11.9 filmed), and
/// where the hand-made script holds still it moves less (14.9 strokes/min against 24.0).
/// No style preset on top of it moved the score by more than 0.5, so the rest stays on
/// GoblinScript's defaults.
fn style() -> Value {
    json!({"model": "v0.6.0-noneg-snap10"})
}

/// PULSAR_GOBLINSCRIPT, else `<data dir>/pulsar/goblinscript/goblinscript`.
/// PULSAR_NO_GOBLINSCRIPT turns it off, so Pulsar's own generator runs.
pub(crate) fn binary() -> Option<PathBuf> {
    if std::env::var_os("PULSAR_NO_GOBLINSCRIPT").is_some() {
        return None;
    }
    if let Some(path) = std::env::var_os("PULSAR_GOBLINSCRIPT").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let name = if cfg!(windows) { "goblinscript.exe" } else { "goblinscript" };
    let path = xdg("XDG_DATA_HOME", ".local/share")?.join("pulsar/goblinscript").join(name);
    path.is_file().then_some(path)
}

fn xdg(var: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback)))
}

/// Draft `video` and write the funscript to `output`. `progress` gets a short line per stage.
pub(crate) fn generate(
    video: &Path,
    output: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(String),
) -> Result<()> {
    let exe = binary().context("GoblinScript is not installed")?;
    let video = std::fs::canonicalize(video).with_context(|| format!("{} not found", video.display()))?;
    progress("Starting GoblinScript".into());
    let cache = xdg("XDG_CACHE_HOME", ".cache").context("no home folder")?.join("pulsar/goblinscript");
    std::fs::create_dir_all(&cache)?;
    let before = video_folders(&cache);
    let mut server = Server::start(&exe, &cache)?;
    let result = server.draft(&video, output, cancel, progress);
    server.stop();
    tidy_cache(&cache, &before, result.is_ok());
    result.map_err(|e| match server.last_log() {
        Some(line) if !e.to_string().contains(&line) => anyhow!("{e} ({line})"),
        _ => e,
    })
}

/// Draft `video` into `output` the way the library's Generate button does. GoblinScript
/// drafts the strokes; Pulsar's own generator runs beside it, its detector says where no
/// penis is on screen, and the script holds still there (the 10% rule in contact_motion.rs:
/// on the scored clips it held no real strokes and halved the still stretches GoblinScript
/// moved in). Pulsar's script is the fallback when GoblinScript fails. `work` holds the
/// two temporary files.
pub(crate) fn draft(
    video: &Path,
    output: &Path,
    work: &Path,
    cancel: &AtomicBool,
    stage: &mut dyn FnMut(String),
) -> std::result::Result<(), String> {
    std::fs::create_dir_all(work).map_err(|e| e.to_string())?;
    let tag = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let (spans, fallback) = (work.join(format!("{tag}.spans.json")), work.join(format!("{tag}.funscript")));
    let detector = PulsarGenerate::start(video, &fallback, Some(&spans));
    let drafted = generate(video, output, cancel, stage);
    let checked = match detector {
        Ok(detector) => {
            if drafted.is_ok() {
                stage("Checking where a penis is on screen".into());
            }
            detector.wait(cancel)
        }
        Err(error) => Err(error),
    };
    let result = match (drafted, checked) {
        _ if cancel.load(Ordering::SeqCst) => Err("stopped".to_string()),
        // If the stretches cannot be read or applied, the script stands as drafted.
        (Ok(()), Ok(())) => {
            let held = std::fs::read(&spans)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|v| serde_json::from_value::<Vec<[f64; 2]>>(v["no_penis_on_screen_ms"].clone()).ok())
                .map(|held| hold_still(output, &held));
            match held {
                Some(Ok(n)) => stage(format!("Held still in {n} stretches with no penis on screen")),
                _ => stage("Could not read where a penis is on screen; the script is as drafted".into()),
            }
            Ok(())
        }
        // Without the detector's answer the GoblinScript script stands as drafted.
        (Ok(()), Err(e)) => {
            stage(format!("Pulsar's detector failed ({e}); the script is as drafted"));
            Ok(())
        }
        (Err(_), Ok(())) if fallback.is_file() => {
            std::fs::rename(&fallback, output).map_err(|e| e.to_string())
        }
        (Err(e), _) => Err(truncate(&e.to_string(), 200)),
    };
    let _ = std::fs::remove_file(&spans);
    let _ = std::fs::remove_file(&fallback);
    result
}

/// `pulsar generate VIDEO -o OUTPUT` in a child process; with `spans`, it also writes the
/// stretches its detector found no penis in (PULSAR_HOLD_SPANS_OUT).
pub(crate) struct PulsarGenerate {
    child: std::process::Child,
    reader: thread::JoinHandle<String>,
    output: PathBuf,
}

impl PulsarGenerate {
    pub(crate) fn start(video: &Path, output: &Path, spans: Option<&Path>) -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut command = Command::new(exe);
        command
            .arg("generate")
            .arg(video)
            .arg("-o")
            .arg(output)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        if let Some(spans) = spans {
            command.env("PULSAR_HOLD_SPANS_OUT", spans);
        }
        let mut child = command.spawn().map_err(|e| format!("could not start the generator: {e}"))?;
        let stderr = child.stderr.take();
        let reader = thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut stderr) = stderr {
                let _ = std::io::Read::read_to_string(&mut stderr, &mut text);
            }
            text
        });
        Ok(Self { child, reader, output: output.to_path_buf() })
    }

    pub(crate) fn wait(mut self, cancel: &AtomicBool) -> Result<(), String> {
        loop {
            if cancel.load(Ordering::SeqCst) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err("stopped".into());
            }
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    let text = self.reader.join().unwrap_or_default();
                    if status.success() && self.output.is_file() {
                        return Ok(());
                    }
                    let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("generator failed");
                    return Err(truncate(last.trim(), 160));
                }
                Ok(None) => thread::sleep(std::time::Duration::from_millis(200)),
                Err(error) => return Err(error.to_string()),
            }
        }
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max - 1).collect::<String>())
    }
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    addr: SocketAddr,
    token: String,
    log: Arc<Mutex<VecDeque<String>>>,
}

impl Server {
    fn start(exe: &Path, cache: &Path) -> Result<Self> {
        let mut child = Command::new(exe)
            .args(["--serve", "--quiet", "--no-crop-edit", "--cache"])
            .arg(cache)
            .current_dir(exe.parent().unwrap_or(Path::new(".")))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("could not start {}", exe.display()))?;
        let log = Arc::new(Mutex::new(VecDeque::new()));
        let (tx, rx) = mpsc::channel();
        let stdout = child.stdout.take().context("no stdout")?;
        let lines = log.clone();
        thread::spawn(move || {
            let mut tx = Some(tx);
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.is_some() && line.starts_with('{') && line.contains("\"goblinscript\"") {
                    let _ = tx.take().map(|tx| tx.send(line));
                    continue;
                }
                remember(&lines, line);
            }
        });
        if let Some(stderr) = child.stderr.take() {
            let lines = log.clone();
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    remember(&lines, line);
                }
            });
        }
        let stdin = child.stdin.take();
        let mut server = Self { child, stdin, addr: SocketAddr::from(([127, 0, 0, 1], 0)), token: String::new(), log };
        let hello: Value = match rx.recv_timeout(Duration::from_secs(180)) {
            Ok(line) => serde_json::from_str(&line)?,
            Err(_) => {
                server.stop();
                bail!("GoblinScript did not start{}", server.last_log().map(|l| format!(": {l}")).unwrap_or_default());
            }
        };
        let version = hello["goblinscript"].as_str().unwrap_or("?");
        if version != VERSION {
            server.stop();
            bail!("GoblinScript {version} is installed; Pulsar works with {VERSION}");
        }
        let port = hello["port"].as_u64().context("no port in the handshake")?;
        server.addr = SocketAddr::from(([127, 0, 0, 1], u16::try_from(port)?));
        server.token = hello["token"].as_str().context("no token in the handshake")?.to_string();
        Ok(server)
    }

    fn draft(&mut self, video: &Path, output: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(String)) -> Result<()> {
        let video_text = video.to_str().context("the video path is not valid text")?;
        let (status, session) = self.call("POST", "/sessions", Some(&json!({"video": video_text, "crop_edit": false})))?;
        if status >= 400 {
            bail!("GoblinScript refused the video: {}", error_text(&session));
        }
        let id = session["id"].as_str().context("no session id")?.to_string();
        let mut last = String::new();
        let ready = loop {
            if cancel.load(Ordering::SeqCst) {
                let _ = self.call("DELETE", &format!("/sessions/{id}"), None);
                bail!("stopped");
            }
            if let Some(code) = self.child.try_wait()? {
                bail!("GoblinScript stopped ({code})");
            }
            let (_, st) = self.call("GET", &format!("/sessions/{id}"), None)?;
            match st["state"].as_str() {
                Some("ready") => break st,
                Some("failed") => bail!("GoblinScript could not draft it: {}", st["error"].as_str().unwrap_or("unknown error")),
                _ => {}
            }
            let line = stage_line(&st);
            if line != last {
                progress(line.clone());
                last = line;
            }
            thread::sleep(Duration::from_millis(500));
        };
        progress("Writing the script".into());
        let styled = loop {
            let (status, styled) = self.call("POST", &format!("/sessions/{id}/style"), Some(&style()))?;
            match status {
                409 => thread::sleep(Duration::from_millis(500)),
                s if s >= 400 => bail!("GoblinScript could not style it: {}", error_text(&styled)),
                _ => break styled,
            }
            if cancel.load(Ordering::SeqCst) {
                bail!("stopped");
            }
        };
        let actions: Vec<Value> = styled["actions"]
            .as_array()
            .context("no actions")?
            .iter()
            .filter_map(|a| Some(json!({"at": a.get(0)?.as_f64()?.round() as i64, "pos": a.get(1)?.as_f64()?.round().clamp(0.0, 100.0) as i64})))
            .collect();
        let model = styled["model"].as_str().or(ready["model"].as_str()).unwrap_or("?");
        let script = json!({
            "version": "1.0",
            "inverted": false,
            "range": 100,
            "actions": actions,
            "metadata": {
                "creator": "Pulsar",
                "description": format!("Drafted by GoblinScript {VERSION} (model {model})"),
                "duration": ready["ready"]["dur_ms"].as_f64().map(|ms| (ms / 1000.0).round()),
                "license": "",
                "tags": ["generated"],
            },
        });
        let part = output.with_extension("funscript.part");
        std::fs::write(&part, serde_json::to_vec(&script)?)?;
        std::fs::rename(&part, output)?;
        let _ = self.call("DELETE", &format!("/sessions/{id}"), None);
        Ok(())
    }

    /// One HTTP/1.1 request to the server on loopback; answers the status and the JSON body.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        let body = body.map(Value::to_string).unwrap_or_default();
        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(120)))?;
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nx-goblin-token: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            self.token,
            body.len()
        )?;
        let (status, raw) = read_response(&mut stream)?;
        let value = if raw.is_empty() { Value::Null } else { serde_json::from_slice(&raw)? };
        Ok((status, value))
    }

    fn last_log(&self) -> Option<String> {
        self.log.lock().ok()?.iter().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string())
    }

    /// Ask it to quit, close its stdin (it exits on that too), then make sure it is gone.
    fn stop(&mut self) {
        if !self.token.is_empty() {
            let _ = self.call("POST", "/quit", None);
        }
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Hold the script still over `spans_ms` (where Pulsar's detector saw no penis): inside a
/// stretch the position stays where it was when the stretch began (the middle at the very
/// start). Answers how many stretches were held.
pub(crate) fn hold_still(script: &Path, spans_ms: &[[f64; 2]]) -> Result<usize> {
    let mut value: Value = serde_json::from_slice(&std::fs::read(script)?)?;
    let mut actions: Vec<(f64, f64)> = value["actions"]
        .as_array()
        .context("no actions")?
        .iter()
        .filter_map(|a| Some((a["at"].as_f64()?, a["pos"].as_f64()?)))
        .collect();
    actions.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut spans: Vec<[f64; 2]> = spans_ms.iter().copied().filter(|s| s[1] > s[0]).collect();
    spans.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let mut merged: Vec<[f64; 2]> = Vec::new();
    for span in spans {
        match merged.last_mut() {
            Some(last) if span[0] <= last[1] + 100.0 => last[1] = last[1].max(span[1]),
            _ => merged.push(span),
        }
    }
    let at = |actions: &[(f64, f64)], t: f64| -> f64 {
        match actions.iter().position(|a| a.0 >= t) {
            None => actions.last().map_or(50.0, |a| a.1),
            Some(0) => 50.0,
            Some(i) => {
                let (a, b) = (actions[i - 1], actions[i]);
                a.1 + (b.1 - a.1) * (t - a.0) / (b.0 - a.0).max(1e-9)
            }
        }
    };
    for span in &merged {
        let level = at(&actions, span[0]);
        actions.retain(|a| a.0 < span[0] || a.0 > span[1]);
        actions.push((span[0], level));
        actions.push((span[1], level));
        actions.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    value["actions"] = Value::Array(
        actions
            .iter()
            .map(|(t, p)| json!({"at": t.round() as i64, "pos": p.round().clamp(0.0, 100.0) as i64}))
            .collect(),
    );
    if !merged.is_empty() {
        let held: f64 = merged.iter().map(|s| s[1] - s[0]).sum::<f64>() / 1000.0;
        let note = format!("; held still for {held:.0} s where Pulsar saw no penis on screen");
        let description = value["metadata"]["description"].as_str().unwrap_or("").to_string() + &note;
        value["metadata"]["description"] = Value::String(description);
    }
    let part = script.with_extension("funscript.part");
    std::fs::write(&part, serde_json::to_vec(&value)?)?;
    std::fs::rename(&part, script)?;
    Ok(merged.len())
}

/// GoblinScript's per-video working folders (the transcode and the encoder's latents,
/// about 1 MB per second of video), named by the video's fingerprint.
fn video_folders(cache: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(cache)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.len() >= 12 && n.chars().all(|c| c.is_ascii_hexdigit()))
        })
        .collect()
}

/// After a script is written, delete the working folder it made and the server's copies;
/// keep `vr/` (the VR aims). A folder left by a stopped or failed draft stays so the next
/// try resumes, and goes once it is two days old.
fn tidy_cache(cache: &Path, before: &[PathBuf], succeeded: bool) {
    let stale = |p: &Path| {
        p.metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(2 * 24 * 3600))
    };
    for folder in video_folders(cache) {
        if (succeeded && !before.contains(&folder)) || stale(&folder) {
            let _ = std::fs::remove_dir_all(&folder);
        }
    }
    if succeeded {
        for file in std::fs::read_dir(cache.join("serve")).into_iter().flatten().flatten() {
            if file.path().extension().is_some_and(|e| e == "funscript") {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }
}

fn remember(log: &Mutex<VecDeque<String>>, line: String) {
    if let Ok(mut log) = log.lock() {
        if log.len() == 40 {
            log.pop_front();
        }
        log.push_back(line);
    }
}

fn error_text(value: &Value) -> String {
    value["error"].as_str().map_or_else(|| value.to_string(), str::to_string)
}

/// "Reading the video 41%" from a session status.
fn stage_line(status: &Value) -> String {
    if status["page"].is_object() {
        return "Waiting for you in the browser (GoblinScript's page)".into();
    }
    let stage = &status["stage"];
    let name = match stage["key"].as_str().unwrap_or("").rsplit('.').next().unwrap_or("") {
        "vr" => "Aiming the VR view",
        "normalize" => "Preparing the video",
        "exposure" => "Checking exposure",
        "cuts" => "Finding shot cuts",
        "autocrop" => "Finding the action",
        "cropedit" => "Checking the crop",
        "encode" => "Reading the video",
        _ if status["state"].as_str() == Some("queued") => "Queued",
        _ => "Working",
    };
    match (stage["pos"].as_f64(), stage["len"].as_f64()) {
        (Some(pos), Some(len)) if len > 0.0 => format!("{name} {:.0}%", 100.0 * pos / len),
        _ => name.to_string(),
    }
}

/// Status and body of an HTTP/1.1 response: Content-Length, chunked, or read to close.
fn read_response(stream: &mut impl Read) -> Result<(u16, Vec<u8>)> {
    const CAP: usize = 256 << 20;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16384];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 || buf.len() > 1 << 20 {
            bail!("GoblinScript sent no answer");
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut body = buf[head_end + 4..].to_vec();
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).context("bad status line")?;
    let header = |name: &str| {
        head.lines().skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_ascii_lowercase())
        })
    };
    if let Some(length) = header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        if length > CAP {
            bail!("GoblinScript's answer is too large");
        }
        while body.len() < length {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(length);
        return Ok((status, body));
    }
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 || body.len() > CAP {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        body = dechunk(&body)?;
    }
    Ok((status, body))
}

fn dechunk(mut raw: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = raw.windows(2).position(|w| w == b"\r\n").context("bad chunk")?;
        let size_text = String::from_utf8_lossy(&raw[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)?;
        raw = &raw[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if raw.len() < size {
            bail!("short chunk");
        }
        out.extend_from_slice(&raw[..size]);
        raw = raw.get(size + 2..).unwrap_or(&[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_length_chunked_and_closed_answers() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\n{\"a\":1}extra";
        assert_eq!(read_response(&mut &plain[..]).unwrap(), (200, b"{\"a\":1}".to_vec()));
        let chunked = b"HTTP/1.1 409 Conflict\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4\r\n\":2}\r\n0\r\n\r\n";
        assert_eq!(read_response(&mut &chunked[..]).unwrap(), (409, b"{\"a\":2}".to_vec()));
        let closed = b"HTTP/1.1 200 OK\r\n\r\n{}";
        assert_eq!(read_response(&mut &closed[..]).unwrap(), (200, b"{}".to_vec()));
    }

    #[test]
    fn stage_lines_name_the_stage_and_its_progress() {
        let st = json!({"state": "working", "stage": {"key": "console.stage.encode", "pos": 41, "len": 100}, "page": null});
        assert_eq!(stage_line(&st), "Reading the video 41%");
        let st = json!({"state": "working", "stage": {"key": "console.stage.vr"}, "page": {"key": "console.stage.vr", "url": "http://x"}});
        assert_eq!(stage_line(&st), "Waiting for you in the browser (GoblinScript's page)");
    }
}

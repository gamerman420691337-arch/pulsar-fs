//! Chat through a long-lived local `llama-server`, for models too large to copy into a
//! sealed one-shot worker on every turn.
//!
//! The server runs in a bwrap sandbox with no network and its own view of the system:
//! the runtime and model are bind-mounted read-only (never copied), the GPU devices are
//! passed through, and the only way in or out is a Unix socket in a private folder. It
//! starts on the first chat turn, stays loaded between turns, and stops after ten idle
//! minutes (giving the GPU back to script generation) or with the Engine.
//!
//! A runtime whose file name starts with `llama-server` selects this path; any other
//! runtime keeps the sealed per-turn worker.

use crate::AssistantLaunchAssets;
use pulsar_protocol::*;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    fs::File,
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

const IDLE: Duration = Duration::from_secs(600);
/// Loading tens of gigabytes from disk onto the GPU can take a few minutes.
const START_LIMIT: Duration = Duration::from_secs(600);
const MAX_RESPONSE_BYTES: usize = 4 << 20;
const DEFAULT_CONTEXT_TOKENS: u32 = 16_384;
const DEFAULT_OUTPUT_TOKENS: u32 = 1_024;

pub(crate) fn is_server_runtime(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("llama-server"))
}

#[derive(Default)]
pub(crate) struct ModelServer {
    running: Mutex<Option<Running>>,
    /// Files already hashed and matched, by path, length and change times.
    verified: Mutex<HashSet<(PathBuf, u64, i64, i64)>>,
}

#[derive(Clone, PartialEq)]
struct Key {
    runtime: PathBuf,
    model: PathBuf,
    context_tokens: u32,
    gpu_layers: Option<u16>,
    threads: u16,
}

struct Running {
    key: Key,
    socket: PathBuf,
    shared: Arc<Shared>,
}

struct Shared {
    last_used: Mutex<Instant>,
    busy: AtomicBool,
    stop: AtomicBool,
    exited: AtomicBool,
    /// The server's last output lines, read through pipes (never from a file the
    /// sandbox could replace).
    log: Mutex<VecDeque<String>>,
}

impl Shared {
    fn tail(&self) -> String {
        self.log
            .lock()
            .map(|lines| lines.iter().rev().take(6).rev().cloned().collect::<Vec<_>>().join(" | "))
            .unwrap_or_default()
    }
}

fn unavailable(message: impl std::fmt::Display) -> ProtocolError {
    ProtocolError::new(ErrorCode::Unavailable, message.to_string())
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
    }
}

impl ModelServer {
    /// One roleplay turn. Turns are served one at a time.
    pub(crate) fn reply(
        &self,
        state_dir: &Path,
        request: &AssistantWorkerRequest,
        assets: &AssistantLaunchAssets,
        cancel: &AtomicBool,
    ) -> Result<RoleplayReply, ProtocolError> {
        validate_roleplay_worker_input(request)?;
        let execution = request.execution.as_ref();
        let key = Key {
            runtime: assets.runtime_path.clone(),
            model: assets.model_path.clone(),
            context_tokens: execution.map_or(DEFAULT_CONTEXT_TOKENS, |e| e.context_tokens),
            // Zero means "let the runtime fit the model to free GPU memory".
            gpu_layers: execution.map(|e| e.gpu_layers).filter(|&n| n > 0),
            threads: request.cpu_threads,
        };
        let mut running = self
            .running
            .lock()
            .map_err(|_| unavailable("model server state is unavailable"))?;
        if running
            .as_ref()
            .is_some_and(|r| r.key != key || r.shared.exited.load(Ordering::Acquire))
        {
            *running = None;
        }
        if running.is_none() {
            self.verify(&assets.runtime_path, &request.runtime)?;
            self.verify(&assets.model_path, &request.model)?;
            *running = Some(start(state_dir, key, cancel)?);
        }
        let server = running.as_ref().expect("server started above");
        server.shared.busy.store(true, Ordering::Release);
        let result = chat(&server.socket, request, cancel);
        if let Ok(mut at) = server.shared.last_used.lock() {
            *at = Instant::now();
        }
        server.shared.busy.store(false, Ordering::Release);
        match result {
            Err(error) if server.shared.exited.load(Ordering::Acquire) => {
                let tail = server.shared.tail();
                *running = None;
                Err(unavailable(format!("{}; the model server stopped: {tail}", error.message)))
            }
            other => other,
        }
    }

    /// Hash a file once per change, against the identity the owner approved.
    fn verify(&self, path: &Path, identity: &ArtifactIdentity) -> Result<(), ProtocolError> {
        let metadata = std::fs::metadata(path)
            .map_err(|e| unavailable(format!("{}: {e}", path.display())))?;
        if !metadata.is_file() || metadata.len() != identity.byte_len {
            return Err(ProtocolError::new(
                ErrorCode::DependencyMismatch,
                format!("{} is not the approved file (size differs)", path.display()),
            ));
        }
        let stamp = (
            path.to_path_buf(),
            metadata.len(),
            metadata.mtime_nsec() + metadata.mtime() * 1_000_000_000,
            metadata.ctime_nsec() + metadata.ctime() * 1_000_000_000,
        );
        if self.verified.lock().is_ok_and(|v| v.contains(&stamp)) {
            return Ok(());
        }
        let mut file = File::open(path).map_err(unavailable)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            let n = file.read(&mut buffer).map_err(unavailable)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        if format!("{:x}", hash.finalize()) != identity.sha256 {
            return Err(ProtocolError::new(
                ErrorCode::DependencyMismatch,
                format!("{} is not the approved file (contents differ)", path.display()),
            ));
        }
        if let Ok(mut verified) = self.verified.lock() {
            verified.insert(stamp);
        }
        Ok(())
    }
}

fn start(state_dir: &Path, key: Key, cancel: &AtomicBool) -> Result<Running, ProtocolError> {
    std::fs::create_dir_all(state_dir).map_err(unavailable)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("assistant-server-");
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir_in(state_dir).map_err(unavailable)?;
    // Only this inner folder is visible (and writable) inside the sandbox.
    let shared_folder = dir.path().join("sock");
    std::fs::create_dir(&shared_folder).map_err(unavailable)?;
    let socket = shared_folder.join("llama.sock");
    if socket.as_os_str().len() > 100 {
        return Err(unavailable("the Engine state folder path is too long for a socket"));
    }
    let mut command = sandboxed(&key, &shared_folder);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let shared = Arc::new(Shared {
        last_used: Mutex::new(Instant::now()),
        busy: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        exited: AtomicBool::new(false),
        log: Mutex::new(VecDeque::new()),
    });
    let owner = shared.clone();
    let (spawned, outcome) = mpsc::channel();
    // The sandbox dies with the thread that started it, so start it from a thread that
    // lives exactly as long as the server rather than from the request's thread.
    std::thread::Builder::new()
        .name("assistant-server".into())
        .spawn(move || {
            let dir = dir;
            let mut child = match command.spawn() {
                Ok(mut child) => {
                    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
                        child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
                        child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
                    ];
                    for pipe in pipes.into_iter().flatten() {
                        let log = owner.clone();
                        std::thread::spawn(move || keep_tail(pipe, &log));
                    }
                    let _ = spawned.send(Ok(()));
                    child
                }
                Err(error) => {
                    owner.exited.store(true, Ordering::Release);
                    let _ = spawned.send(Err(error));
                    return;
                }
            };
            loop {
                std::thread::sleep(Duration::from_millis(500));
                if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                    break;
                }
                let idle = owner
                    .last_used
                    .lock()
                    .map_or(true, |at| at.elapsed() > IDLE);
                if owner.stop.load(Ordering::Acquire) || (idle && !owner.busy.load(Ordering::Acquire)) {
                    let _ = child.kill();
                    break;
                }
            }
            let _ = child.wait();
            // Give the pipe readers a moment to take the last lines.
            std::thread::sleep(Duration::from_millis(200));
            owner.exited.store(true, Ordering::Release);
            drop(dir);
        })
        .map_err(unavailable)?;
    outcome
        .recv()
        .map_err(unavailable)?
        .map_err(|e| unavailable(format!("could not start the model sandbox: {e}")))?;
    let running = Running { key, socket, shared };
    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(ProtocolError::new(ErrorCode::Cancelled, "cancelled while the model loaded"));
        }
        if running.shared.exited.load(Ordering::Acquire) {
            let tail = running.shared.tail();
            return Err(unavailable(format!("the model server stopped while loading: {tail}")));
        }
        if started.elapsed() > START_LIMIT {
            return Err(unavailable("the model took more than ten minutes to load"));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        if let Ok((200, _)) = call(&running.socket, "GET", "/health", b"", deadline, cancel) {
            running.shared.busy.store(false, Ordering::Release);
            return Ok(running);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Drain one output pipe, keeping its last 40 lines of at most 400 bytes each. The
/// bound applies while reading, so output without line breaks cannot grow memory.
fn keep_tail(mut pipe: Box<dyn Read + Send>, shared: &Shared) {
    let mut line = Vec::with_capacity(400);
    let mut chunk = [0u8; 4096];
    let push = |line: &mut Vec<u8>| {
        let text = String::from_utf8_lossy(line).trim().to_owned();
        line.clear();
        if text.is_empty() {
            return;
        }
        if let Ok(mut lines) = shared.log.lock() {
            if lines.len() >= 40 {
                lines.pop_front();
            }
            lines.push_back(text);
        }
    };
    while let Ok(n) = pipe.read(&mut chunk) {
        if n == 0 {
            break;
        }
        for &byte in &chunk[..n] {
            if byte == b'\n' {
                push(&mut line);
            } else if line.len() < 400 {
                line.push(byte);
            }
        }
    }
    push(&mut line);
}

/// bwrap around llama-server: no network, read-only system and model, GPU devices, and
/// one private writable folder that holds the socket.
fn sandboxed(key: &Key, folder: &Path) -> Command {
    let mut command = Command::new("/usr/bin/bwrap");
    command.env_clear();
    command.args(["--unshare-all", "--die-with-parent", "--new-session", "--clearenv"]);
    for path in ["/usr", "/lib", "/lib64", "/bin", "/etc/ld.so.cache"] {
        if Path::new(path).exists() {
            command.args(["--ro-bind", path, path]);
        }
    }
    command.args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);
    for device in [
        "/dev/nvidiactl",
        "/dev/nvidia0",
        "/dev/nvidia-uvm",
        "/dev/nvidia-uvm-tools",
        "/dev/nvidia-modeset",
    ] {
        if Path::new(device).exists() {
            command.args(["--dev-bind", device, device]);
        }
    }
    for path in ["/opt/cuda", "/sys/module/nvidia", "/sys/module/nvidia_uvm"] {
        if Path::new(path).exists() {
            command.args(["--ro-bind", path, path]);
        }
    }
    if let Some(dir) = key.runtime.parent() {
        command.arg("--ro-bind").arg(dir).arg("/assistant/lib");
    }
    command.arg("--ro-bind").arg(&key.runtime).arg("/assistant/llama-server");
    command.arg("--ro-bind").arg(&key.model).arg("/assistant/model.gguf");
    command.arg("--bind").arg(folder).arg("/sock");
    command.args([
        "--setenv",
        "LD_LIBRARY_PATH",
        "/assistant/lib:/opt/cuda/lib64:/usr/lib",
        "--setenv",
        "HOME",
        "/tmp",
        "--chdir",
        "/tmp",
        "/assistant/llama-server",
        "-m",
        "/assistant/model.gguf",
        "--host",
        "/sock/llama.sock",
        "--parallel",
        "1",
        "--no-webui",
        "--jinja",
        // Replies are schema-constrained JSON; hidden thinking would only cost time.
        "--reasoning",
        "off",
        // Leave room on the GPU for script generation (GoblinScript and the detector).
        "--fit-target",
        "4096",
    ]);
    command
        .arg("-c")
        .arg(key.context_tokens.to_string())
        .arg("-t")
        .arg(key.threads.max(1).to_string());
    if let Some(layers) = key.gpu_layers {
        command.arg("-ngl").arg(layers.to_string());
    }
    command
}

fn chat(
    socket: &Path,
    request: &AssistantWorkerRequest,
    cancel: &AtomicBool,
) -> Result<RoleplayReply, ProtocolError> {
    let schema: serde_json::Value = crate::assistant_worker::roleplay_schema()
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| unavailable("roleplay schema is unavailable"))?;
    let execution = request.execution.as_ref();
    let sampling = execution.map(|e| e.sampling.clone()).unwrap_or_default();
    let body = serde_json::json!({
        "messages": [
            {"role": "system", "content": request.system_context},
            {"role": "user", "content": request.user_request},
        ],
        "max_tokens": execution.and_then(|e| e.max_output_tokens).unwrap_or(DEFAULT_OUTPUT_TOKENS),
        "temperature": sampling.temperature,
        "top_p": sampling.top_p,
        "min_p": sampling.min_p,
        "repeat_penalty": sampling.repeat_penalty,
        "seed": sampling.seed,
        "response_format": {"type": "json_schema", "json_schema": {"name": "roleplay_reply", "schema": schema}},
        "chat_template_kwargs": {"enable_thinking": false},
    });
    let bytes = serde_json::to_vec(&body).map_err(unavailable)?;
    let deadline = Instant::now() + Duration::from_millis(request.wall_time_ms);
    let (status, response) = call(socket, "POST", "/v1/chat/completions", &bytes, deadline, cancel)?;
    let value: serde_json::Value = serde_json::from_slice(&response)
        .map_err(|e| unavailable(format!("the model server answered {status} with unreadable data: {e}")))?;
    if status != 200 {
        let message = value["error"]["message"].as_str().unwrap_or("no reason given");
        return Err(unavailable(format!("the model server refused the turn ({status}): {message}")));
    }
    let content = value["choices"][0]["message"]["content"]
        .as_str()
        .ok_or_else(|| unavailable("the model server's answer had no reply text"))?;
    let reply: RoleplayReply = serde_json::from_str(content.trim())
        .map_err(|e| unavailable(format!("the model's reply did not match the reply format: {e}")))?;
    reply.validate()?;
    Ok(reply)
}

/// A minimal HTTP/1.1 exchange over the server's socket. Dropping the connection on
/// cancel or deadline makes llama-server abandon the turn.
fn call(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(u16, Vec<u8>), ProtocolError> {
    let mut stream = connect(socket)?;
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(unavailable)?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).map_err(unavailable)?;
    stream.write_all(body).map_err(unavailable)?;
    let mut answer = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(ProtocolError::new(ErrorCode::Cancelled, "assistant turn cancelled"));
        }
        if Instant::now() > deadline {
            return Err(unavailable("the model took longer than the turn's time limit"));
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                answer.extend_from_slice(&chunk[..n]);
                if answer.len() > MAX_RESPONSE_BYTES {
                    return Err(unavailable("the model server's answer is too large"));
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(unavailable(e)),
        }
    }
    let split = answer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| unavailable("the model server's answer had no headers"))?;
    let head = String::from_utf8_lossy(&answer[..split]).to_ascii_lowercase();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| unavailable("the model server's answer had no status"))?;
    let rest = &answer[split + 4..];
    let body = if head.contains("transfer-encoding: chunked") {
        dechunk(rest)?
    } else {
        rest.to_vec()
    };
    Ok((status, body))
}

/// Connect to the server's socket without following anything the sandbox might have
/// put in its place: open the name itself (no symlinks), check it is a socket, and
/// connect through that handle.
fn connect(socket: &Path) -> Result<UnixStream, ProtocolError> {
    let name = std::ffi::CString::new(socket.as_os_str().as_bytes())
        .map_err(|_| unavailable("bad socket path"))?;
    let fd = unsafe { libc::open(name.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(unavailable(std::io::Error::last_os_error()));
    }
    let handle = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    let file = File::from(handle);
    let kind = file.metadata().map_err(unavailable)?.file_type();
    if !kind.is_socket() {
        return Err(unavailable("the model server's socket was replaced"));
    }
    use std::os::fd::AsRawFd;
    UnixStream::connect(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(unavailable)
}

fn dechunk(mut data: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    let mut body = Vec::new();
    loop {
        let line = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| unavailable("bad chunked answer"))?;
        let size = std::str::from_utf8(&data[..line])
            .ok()
            .and_then(|s| usize::from_str_radix(s.split(';').next().unwrap_or("").trim(), 16).ok())
            .ok_or_else(|| unavailable("bad chunk size"))?;
        data = &data[line + 2..];
        if size == 0 {
            return Ok(body);
        }
        if data.len() < size {
            return Err(unavailable("truncated chunked answer"));
        }
        body.extend_from_slice(&data[..size]);
        data = data.get(size + 2..).unwrap_or_default();
    }
}

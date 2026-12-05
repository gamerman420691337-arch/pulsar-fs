//! Direct Bluetooth link to a Handy on firmware 4 (no cloud). Commands are hand-encoded
//! `hdy_rpc.RpcMessage` protobufs, one per GATT write (protocol as used by buttplug's
//! `thehandy_v3`). A background thread owns the connection; the Engine only enqueues.

use anyhow::{anyhow, Context, Result};
use btleplug::api::{Central, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::{Manager, Peripheral};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

const NAME_PREFIX: &str = "OHD_";
const TX: Uuid = Uuid::from_u128(0x77835032_40f7_11ee_be56_0242ac120002);
const RX: Uuid = Uuid::from_u128(0x77835410_40f7_11ee_be56_0242ac120002);

const MODE_HDSP: u64 = 2;
const REQ_MODE_SET: u32 = 701;
const REQ_HDSP_XPT: u32 = 744;
const REQ_HDSP_STOP: u32 = 746;
const REQ_STROKE_SET: u32 = 841;

/// Bluetooth write latency to compensate for (about half the measured 90–135 ms round trip).
const LEAD_MS: i64 = 60;

enum Command {
    /// Follow `points` (ms, 0–100) from script time `script_ms` at `at`.
    Play { points: Arc<Vec<(u32, u8)>>, script_ms: i64, at: Instant },
    /// Re-anchor the running clock to the video.
    Sync { script_ms: i64, at: Instant },
    Stroke { min: f32, max: f32 },
    Stop,
}

pub struct BleLink {
    tx: Sender<Command>,
    connected: Arc<AtomicBool>,
    pub name: String,
}

impl BleLink {
    /// Find and connect to a Handy over Bluetooth, waiting at most `scan` for it to appear.
    pub fn connect(scan: Duration) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let connected = Arc::new(AtomicBool::new(false));
        let flag = connected.clone();
        thread::Builder::new()
            .name("pulsar-handy-ble".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(anyhow!(error)));
                        return;
                    }
                };
                runtime.block_on(async move {
                    match open(scan).await {
                        Ok((peripheral, name)) => {
                            flag.store(true, Ordering::SeqCst);
                            let _ = ready_tx.send(Ok(name));
                            serve(peripheral, rx, &flag).await;
                        }
                        Err(error) => {
                            let _ = ready_tx.send(Err(error));
                        }
                    }
                    flag.store(false, Ordering::SeqCst);
                });
            })?;
        let name = ready_rx
            .recv_timeout(scan + Duration::from_secs(15))
            .map_err(|_| anyhow!("Bluetooth connection timed out"))??;
        let link = Self { tx, connected, name };
        Ok(link)
    }

    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Start following the script at `script_ms` (now).
    pub fn play(&self, points: Arc<Vec<(u32, u8)>>, script_ms: i64) {
        let _ = self.tx.send(Command::Play { points, script_ms, at: Instant::now() });
    }

    pub fn sync(&self, script_ms: i64) {
        let _ = self.tx.send(Command::Sync { script_ms, at: Instant::now() });
    }

    pub fn set_stroke(&self, min: f64, max: f64) {
        let _ = self.tx.send(Command::Stroke {
            min: min as f32,
            max: max as f32,
        });
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Command::Stop);
    }
}

async fn open(scan: Duration) -> Result<(Peripheral, String)> {
    let manager = Manager::new().await.context("Bluetooth is unavailable")?;
    let adapter = manager
        .adapters()
        .await?
        .into_iter()
        .next()
        .context("No Bluetooth adapter found")?;
    adapter.start_scan(ScanFilter::default()).await?;
    let deadline = Instant::now() + scan;
    let found = loop {
        let mut hit = None;
        for peripheral in adapter.peripherals().await? {
            if let Ok(Some(props)) = peripheral.properties().await {
                if let Some(name) = props.local_name.filter(|n| n.starts_with(NAME_PREFIX)) {
                    hit = Some((peripheral, name));
                    break;
                }
            }
        }
        if let Some(hit) = hit {
            break hit;
        }
        if Instant::now() >= deadline {
            let _ = adapter.stop_scan().await;
            anyhow::bail!("No Handy found over Bluetooth");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let _ = adapter.stop_scan().await;
    let (peripheral, name) = found;
    if !peripheral.is_connected().await.unwrap_or(false) {
        peripheral.connect().await.context("Could not connect to the Handy over Bluetooth")?;
    }
    peripheral.discover_services().await?;
    let rx = peripheral
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == RX)
        .context("This Handy does not offer the firmware 4 Bluetooth service")?;
    peripheral.subscribe(&rx).await?;
    write(&peripheral, &request(REQ_MODE_SET, 1, &varint_field(1, MODE_HDSP))).await?;
    Ok((peripheral, name))
}

async fn write(peripheral: &Peripheral, bytes: &[u8]) -> Result<()> {
    let tx = peripheral
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == TX)
        .context("Handy Bluetooth command channel missing")?;
    peripheral.write(&tx, bytes, WriteType::WithResponse).await?;
    Ok(())
}

/// Apply commands in order and stream the next script target as the clock reaches it.
async fn serve(peripheral: Peripheral, rx: Receiver<Command>, connected: &AtomicBool) {
    let mut id: u32 = 2;
    let mut last_check = Instant::now();
    let mut mode_hdsp = true;
    // (points, script time at anchor, anchor, last sent index)
    let mut playing: Option<(Arc<Vec<(u32, u8)>>, i64, Instant, Option<usize>)> = None;
    loop {
        let mut writes: Vec<Vec<u8>> = Vec::new();
        loop {
            let command = match rx.try_recv() {
                Ok(command) => command,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let _ = write(&peripheral, &request(REQ_HDSP_STOP, id, &[])).await;
                    let _ = peripheral.disconnect().await;
                    return;
                }
            };
            id = id.wrapping_add(1).max(2);
            match command {
                Command::Play { points, script_ms, at } => {
                    if !mode_hdsp {
                        writes.push(request(REQ_MODE_SET, id, &varint_field(1, MODE_HDSP)));
                        id = id.wrapping_add(1).max(2);
                        mode_hdsp = true;
                    }
                    playing = Some((points, script_ms, at, None));
                }
                Command::Sync { script_ms, at } => {
                    if let Some(state) = playing.as_mut() {
                        state.1 = script_ms;
                        state.2 = at;
                    }
                }
                Command::Stroke { min, max } => {
                    let mut body = float_field(1, min);
                    body.extend(float_field(2, max));
                    writes.push(request(REQ_STROKE_SET, id, &body));
                }
                Command::Stop => {
                    playing = None;
                    mode_hdsp = false;
                    writes.push(request(REQ_HDSP_STOP, id, &[]));
                }
            }
        }
        if let Some((points, script_ms, at, last)) = playing.as_mut() {
            let now = *script_ms + at.elapsed().as_millis() as i64 + LEAD_MS;
            let next = points.partition_point(|p| i64::from(p.0) <= now);
            if next < points.len() && *last != Some(next) {
                *last = Some(next);
                let (time, pos) = points[next];
                id = id.wrapping_add(1).max(2);
                let mut body = float_field(1, f32::from(pos.min(100)) / 100.0);
                body.extend(varint_field(2, (i64::from(time) - now).max(1) as u64));
                writes.push(request(REQ_HDSP_XPT, id, &body));
            }
        }
        for bytes in writes {
            if write(&peripheral, &bytes).await.is_err() && !peripheral.is_connected().await.unwrap_or(false) {
                connected.store(false, Ordering::SeqCst);
                return;
            }
        }
        if last_check.elapsed() > Duration::from_secs(2) {
            last_check = Instant::now();
            if !peripheral.is_connected().await.unwrap_or(false) {
                connected.store(false, Ordering::SeqCst);
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(4)).await;
    }
}

fn varint(mut n: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn varint_field(field: u32, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(u64::from(field) << 3, &mut out);
    varint(value, &mut out);
    out
}

fn float_field(field: u32, value: f32) -> Vec<u8> {
    let mut out = Vec::new();
    varint((u64::from(field) << 3) | 5, &mut out);
    out.extend(value.to_le_bytes());
    out
}

fn len_field(field: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint((u64::from(field) << 3) | 2, &mut out);
    varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

/// RpcMessage{ type=REQUEST, request{ <params field>=body, id } }.
fn request(params_field: u32, id: u32, body: &[u8]) -> Vec<u8> {
    let mut inner = len_field(params_field, body);
    inner.extend(varint_field(2, u64::from(id)));
    let mut out = varint_field(1, 1);
    out.extend(len_field(2, &inner));
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn battery_request_matches_hardware_probe() {
        // Verified against a Handy 2 Pro: battery get, id 1.
        assert_eq!(super::request(710, 1, &[]), [0x08, 0x01, 0x12, 0x05, 0xb2, 0x2c, 0x00, 0x10, 0x01]);
    }
}

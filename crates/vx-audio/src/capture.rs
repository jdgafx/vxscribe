//! Passive dual-source capture and disk-backed capture finalization.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;
use vx_core::{
    AudioCapturer, AudioFormat, AudioLevels, CaptureArtifact, CaptureConfig, ChannelLayout,
    VxError, VxResult,
};

use crate::encoder::{AudioEncoder, create_audio_encoder, right_channel_silence_metrics};
use crate::pulse_ffi::{PulseRecordStream, PulseRuntimeProbe};

const SAMPLE_RATE: u32 = 16_000;
const FRAMES_PER_CHUNK: usize = 160; // 10 ms at 16 kHz
const PCM_BYTES_PER_CHUNK: usize = FRAMES_PER_CHUNK * 2;
const TICK_MS: u64 = 10;
const OUTPUT_GRACE_TICKS: u64 = 3;
const SYNC_INTERVAL_TICKS: u64 = 100;
const RECONNECT_DELAY: Duration = Duration::from_millis(250);
const INITIAL_STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest a reader waits for PCM before it looks at the stop flag again.
const READ_TIMEOUT: Duration = Duration::from_millis(100);
/// How often a running capture re-reads the OS defaults so it follows a device switch.
const FOLLOW_DEFAULT_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(2)
};

/// Where capture PCM comes from: PulseAudio in production, a synthetic source in tests.
pub(crate) trait CaptureBackend: Send + Sync {
    /// The source for `channel` (0 = mic, 1 = monitor): `override_name`, else the current default.
    fn resolve(&self, channel: usize, override_name: Option<&str>) -> Result<String, String>;
    /// Open a passive record stream (s16le mono, 16 kHz) on `source`.
    fn open(&self, source: &str, stream_name: &str) -> Result<Box<dyn RecordStream>, String>;
}

pub(crate) trait RecordStream: Send {
    /// Fill `bytes` with PCM, waiting at most `timeout`: `Ok(false)` when too little arrived
    /// (a paused or silent source), `Err` when the stream is gone. Never blocks longer, so Stop
    /// always gets the reader thread back.
    fn read(&mut self, bytes: &mut [u8], timeout: Duration) -> Result<bool, String>;
}

struct PulseBackend;

impl CaptureBackend for PulseBackend {
    fn resolve(&self, channel: usize, override_name: Option<&str>) -> Result<String, String> {
        let snapshot = PulseRuntimeProbe::inspect()
            .map_err(|error| format!("PulseAudio/PipeWire server is unavailable: {error}"))?;
        resolve_source(&snapshot, channel, override_name)
    }

    fn open(&self, source: &str, stream_name: &str) -> Result<Box<dyn RecordStream>, String> {
        PulseRecordStream::open(source, stream_name, INITIAL_STREAM_TIMEOUT / 2)
            .map(|stream| Box::new(stream) as Box<dyn RecordStream>)
            .map_err(|error| error.to_string())
    }
}

impl RecordStream for PulseRecordStream {
    fn read(&mut self, bytes: &mut [u8], timeout: Duration) -> Result<bool, String> {
        PulseRecordStream::read(self, bytes, timeout)
    }
}

/// Passive dual-channel (`L=Mic`, `R=Speaker Monitor`) native in-process capturer.
/// It opens only independent PulseAudio `PA_STREAM_RECORD` simple API streams.
pub struct NativeAudioCapturer {
    active: Mutex<Option<ActiveCapture>>,
    levels_tx: broadcast::Sender<AudioLevels>,
    backend: Arc<dyn CaptureBackend>,
}

struct ActiveCapture {
    session_id: Uuid,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<VxResult<CaptureSummary>>>,
    started_at: DateTime<Utc>,
    audio_path: PathBuf,
    format: AudioFormat,
    sample_rate: u32,
}

struct CaptureSummary {
    frame_count: u64,
    layout: ChannelLayout,
    device_switches: u32,
    mic_source: String,
    monitor_source: String,
}

#[derive(Debug)]
enum CaptureMessage {
    Pcm {
        channel: usize,
        tick: u64,
        samples: Vec<i16>,
    },
    Reconnected {
        channel: usize,
        source: String,
    },
}

impl NativeAudioCapturer {
    pub fn new() -> Self {
        Self::with_backend(Arc::new(PulseBackend))
    }

    pub(crate) fn with_backend(backend: Arc<dyn CaptureBackend>) -> Self {
        let (levels_tx, _) = broadcast::channel(128);
        Self {
            active: Mutex::new(None),
            levels_tx,
            backend,
        }
    }
}

impl Default for NativeAudioCapturer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AudioCapturer for NativeAudioCapturer {
    async fn start(&self, config: CaptureConfig) -> VxResult<()> {
        let mut active = self.active.lock().await;
        if active.is_some() {
            return Err(VxError::Audio("a capture session is already active".into()));
        }
        if config.sample_rate != SAMPLE_RATE {
            return Err(VxError::Config(format!(
                "native PulseAudio capture uses {SAMPLE_RATE} Hz; got {} Hz",
                config.sample_rate
            )));
        }
        if config.session_id.is_nil() {
            return Err(VxError::Config("capture session id cannot be nil".into()));
        }

        let mic_source = self
            .backend
            .resolve(0, config.mic_source_override.as_deref())
            .map_err(VxError::Audio)?;
        let monitor_source = self
            .backend
            .resolve(1, config.monitor_source_override.as_deref())
            .map_err(VxError::Audio)?;

        fs::create_dir_all(&config.output_dir)?;
        let audio_path = config.output_dir.join(format!(
            "{}.{}",
            config.session_id,
            config.format.extension()
        ));
        if audio_path.exists() {
            return Err(VxError::Audio(format!(
                "refusing to overwrite existing recording {}",
                audio_path.display()
            )));
        }
        let raw_path = staged_raw_path(&config.output_dir, config.session_id);
        if raw_path.exists() {
            return Err(VxError::Audio(format!(
                "refusing to overwrite incomplete capture {}",
                raw_path.display()
            )));
        }

        let started_at = Utc::now();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let worker_config = config.clone();
        let worker_audio_path = audio_path.clone();
        let worker_raw_path = raw_path.clone();
        let levels_tx = self.levels_tx.clone();
        let backend = Arc::clone(&self.backend);
        let worker = thread::Builder::new()
            .name(format!("vx-audio-{}", config.session_id))
            .spawn(move || {
                capture_worker(
                    worker_config,
                    worker_audio_path,
                    worker_raw_path,
                    mic_source,
                    monitor_source,
                    worker_stop,
                    levels_tx,
                    ready_tx,
                    backend,
                )
            })
            .map_err(VxError::Io)?;

        let ready = tokio::time::timeout(INITIAL_STREAM_TIMEOUT, ready_rx).await;
        match ready {
            Ok(Ok(Ok(()))) => {
                *active = Some(ActiveCapture {
                    session_id: config.session_id,
                    stop,
                    worker: Some(worker),
                    started_at,
                    audio_path,
                    format: config.format,
                    sample_rate: SAMPLE_RATE,
                });
                Ok(())
            }
            Ok(Ok(Err(message))) => {
                stop.store(true, Ordering::Release);
                let _ = tokio::task::spawn_blocking(move || worker.join()).await;
                Err(VxError::Audio(format!(
                    "failed to open both passive record streams: {message}"
                )))
            }
            Ok(Err(_)) => {
                stop.store(true, Ordering::Release);
                let _ = tokio::task::spawn_blocking(move || worker.join()).await;
                Err(VxError::Audio(
                    "capture worker stopped before both record streams became ready".into(),
                ))
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = tokio::task::spawn_blocking(move || worker.join()).await;
                Err(VxError::Audio(
                    "timed out opening the passive microphone and monitor streams".into(),
                ))
            }
        }
    }

    async fn stop(&self, session_id: Uuid) -> VxResult<CaptureArtifact> {
        let mut active = self.active.lock().await;
        let capture = active
            .as_ref()
            .ok_or_else(|| VxError::NotFound(format!("no active capture session {session_id}")))?;
        if capture.session_id != session_id {
            return Err(VxError::NotFound(format!(
                "capture session {session_id} is not active"
            )));
        }
        let mut capture = active.take().expect("active capture was checked");
        capture.stop.store(true, Ordering::Release);
        let worker = capture
            .worker
            .take()
            .ok_or_else(|| VxError::Audio("capture worker handle is missing".into()))?;
        drop(active);
        let summary = tokio::task::spawn_blocking(move || worker.join())
            .await
            .map_err(|error| VxError::Audio(format!("capture worker join task failed: {error}")))?
            .map_err(|_| VxError::Audio("capture worker panicked".into()))??;
        let ended_at = Utc::now();
        let duration_ms = summary.frame_count.saturating_mul(TICK_MS);
        let byte_size = fs::metadata(&capture.audio_path)?.len();
        Ok(CaptureArtifact {
            session_id,
            audio_path: capture.audio_path,
            format: capture.format,
            sample_rate: capture.sample_rate,
            channels: if summary.layout == ChannelLayout::MonoSpeakerphone {
                1
            } else {
                2
            },
            layout: summary.layout,
            duration_ms,
            byte_size,
            started_at: capture.started_at,
            ended_at,
            device_switches: summary.device_switches,
        })
    }

    async fn active_session(&self) -> Option<Uuid> {
        self.active
            .lock()
            .await
            .as_ref()
            .map(|capture| capture.session_id)
    }

    fn subscribe_levels(&self) -> broadcast::Receiver<AudioLevels> {
        self.levels_tx.subscribe()
    }
}

fn resolve_source(
    snapshot: &crate::pulse_ffi::PulseSnapshot,
    channel: usize,
    override_name: Option<&str>,
) -> Result<String, String> {
    let name = if let Some(name) = override_name {
        name.trim().to_owned()
    } else if channel == 0 {
        snapshot
            .default_source_name
            .clone()
            .ok_or_else(|| "PulseAudio did not report a default source".to_owned())?
    } else {
        snapshot
            .default_monitor_name
            .clone()
            .ok_or_else(|| "PulseAudio did not report the default sink monitor".to_owned())?
    };
    if name.is_empty() {
        return Err("audio source name is empty".into());
    }
    if !snapshot.sources.iter().any(|source| source.name == name) {
        return Err(format!(
            "audio source '{name}' is not present in the live PulseAudio source list"
        ));
    }
    Ok(name)
}

#[allow(clippy::too_many_arguments)] // thread entry point; args are the moved capture state
fn capture_worker(
    config: CaptureConfig,
    audio_path: PathBuf,
    raw_path: PathBuf,
    mic_source: String,
    monitor_source: String,
    stop: Arc<AtomicBool>,
    levels_tx: broadcast::Sender<AudioLevels>,
    ready_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
    backend: Arc<dyn CaptureBackend>,
) -> VxResult<CaptureSummary> {
    let result = capture_worker_inner(
        &config,
        &audio_path,
        &raw_path,
        mic_source,
        monitor_source,
        Arc::clone(&stop),
        levels_tx,
        ready_tx,
        backend,
    );
    if result.is_err() {
        stop.store(true, Ordering::Release);
    }
    result
}

#[allow(clippy::too_many_arguments)] // thread entry point; args are the moved capture state
fn capture_worker_inner(
    config: &CaptureConfig,
    audio_path: &Path,
    raw_path: &Path,
    mic_source: String,
    monitor_source: String,
    stop: Arc<AtomicBool>,
    levels_tx: broadcast::Sender<AudioLevels>,
    ready_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
    backend: Arc<dyn CaptureBackend>,
) -> VxResult<CaptureSummary> {
    let mut raw_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(raw_path)?;
    // Keep reader back-pressure bounded to well under one second of PCM even if storage stalls.
    let (message_tx, message_rx) = mpsc::sync_channel(1024); // ~5 s of headroom per channel
    let (startup_tx, startup_rx) = mpsc::channel();
    let capture_start = Instant::now();
    let explicit = [
        config.mic_source_override.is_some(),
        config.monitor_source_override.is_some(),
    ];
    let defaults = Arc::new(StdMutex::new([None, None]));
    let watcher_handle = spawn_default_watcher(
        explicit,
        Arc::clone(&backend),
        Arc::clone(&defaults),
        Arc::clone(&stop),
    );
    let mic_handle = spawn_reader(
        0,
        mic_source.clone(),
        explicit[0],
        capture_start,
        Arc::clone(&stop),
        message_tx.clone(),
        startup_tx.clone(),
        Arc::clone(&backend),
        Arc::clone(&defaults),
    );
    let monitor_handle = spawn_reader(
        1,
        monitor_source.clone(),
        explicit[1],
        capture_start,
        Arc::clone(&stop),
        message_tx.clone(),
        startup_tx,
        backend,
        defaults,
    );
    drop(message_tx);

    let mut ready_results = Vec::with_capacity(2);
    for _ in 0..2 {
        match startup_rx.recv_timeout(INITIAL_STREAM_TIMEOUT) {
            Ok(result) => ready_results.push(result),
            Err(error) => {
                stop.store(true, Ordering::Release);
                let message = format!("reader startup failed: {error}");
                let _ = ready_tx.send(Err(message.clone()));
                let _ = mic_handle.join();
                let _ = monitor_handle.join();
                let _ = watcher_handle.join();
                drop(raw_file);
                let _ = fs::remove_file(raw_path);
                return Err(VxError::Audio(message));
            }
        }
    }
    if let Some(error) = ready_results.into_iter().find_map(Result::err) {
        stop.store(true, Ordering::Release);
        let _ = ready_tx.send(Err(error.clone()));
        let _ = mic_handle.join();
        let _ = monitor_handle.join();
        let _ = watcher_handle.join();
        drop(raw_file);
        let _ = fs::remove_file(raw_path);
        return Err(VxError::Audio(error));
    }
    if ready_tx.send(Ok(())).is_err() {
        stop.store(true, Ordering::Release);
        let _ = mic_handle.join();
        let _ = monitor_handle.join();
        let _ = watcher_handle.join();
        drop(raw_file);
        let _ = fs::remove_file(raw_path);
        return Err(VxError::Audio(
            "capture start caller disappeared before startup completed".into(),
        ));
    }

    let mut pending: BTreeMap<u64, [Option<Vec<i16>>; 2]> = BTreeMap::new();
    let mut next_tick = 0u64;
    let mut device_switches = 0u32;
    let mut source_names = [mic_source, monitor_source];
    let mut telemetry = LevelWindow::default();
    let loop_result = (|| -> VxResult<()> {
        while !stop.load(Ordering::Acquire) {
            // Drain everything queued before writing ticks: after any stall (fsync, scheduling)
            // queued chunks would otherwise be discarded as late and become silence.
            let mut next = message_rx.recv_timeout(Duration::from_millis(3)).ok();
            while let Some(message) = next {
                process_message(
                    message,
                    &mut pending,
                    &mut source_names,
                    &mut device_switches,
                );
                next = message_rx.try_recv().ok();
            }
            let now_tick = capture_start.elapsed().as_millis() as u64 / TICK_MS;
            let ready_until = now_tick.saturating_sub(OUTPUT_GRACE_TICKS);
            while next_tick <= ready_until {
                write_tick(
                    next_tick,
                    &mut pending,
                    &mut raw_file,
                    &mut telemetry,
                    &levels_tx,
                    &source_names,
                    &config.session_id,
                )?;
                next_tick += 1;
                if next_tick.is_multiple_of(SYNC_INTERVAL_TICKS) {
                    raw_file.flush()?;
                    raw_file.sync_data()?;
                }
            }
        }
        Ok(())
    })();
    if loop_result.is_err() {
        stop.store(true, Ordering::Release);
    }
    let _ = mic_handle.join();
    let _ = monitor_handle.join();
    let _ = watcher_handle.join();
    while let Ok(message) = message_rx.try_recv() {
        process_message(
            message,
            &mut pending,
            &mut source_names,
            &mut device_switches,
        );
    }
    loop_result?;
    let final_ticks = capture_start
        .elapsed()
        .as_millis()
        .div_ceil(u128::from(TICK_MS)) as u64;
    while next_tick < final_ticks {
        write_tick(
            next_tick,
            &mut pending,
            &mut raw_file,
            &mut telemetry,
            &levels_tx,
            &source_names,
            &config.session_id,
        )?;
        next_tick += 1;
    }
    raw_file.flush()?;
    raw_file.sync_all()?;
    drop(raw_file);
    let mut summary = CaptureSummary {
        frame_count: next_tick,
        layout: ChannelLayout::StereoMicLeftMonitorRight,
        device_switches,
        mic_source: source_names[0].clone(),
        monitor_source: source_names[1].clone(),
    };
    let scan = scan_raw_capture(raw_path)?;
    if config.mic_only || (config.auto_detect_speakerphone && scan.right_silent) {
        // Mono keeps the left (microphone) channel only.
        summary.layout = ChannelLayout::MonoSpeakerphone;
    }
    finalize_raw_capture(
        raw_path,
        audio_path,
        config.format,
        SAMPLE_RATE,
        summary.layout,
        scan.mic_gain,
    )?;
    let _ = fs::remove_file(raw_path);
    tracing::info!(
        session_id = %config.session_id,
        frames = summary.frame_count,
        device_switches = summary.device_switches,
        mic_source = %summary.mic_source,
        monitor_source = %summary.monitor_source,
        layout = ?summary.layout,
        mic_gain = scan.mic_gain,
        "passive capture finalized",
    );
    Ok(summary)
}

/// Re-reads the OS default mic and monitor off the reader threads (the probe blocks) and posts
/// them for the readers; channels pinned to an explicit device are never followed.
fn spawn_default_watcher(
    explicit: [bool; 2],
    backend: Arc<dyn CaptureBackend>,
    defaults: Arc<StdMutex<[Option<String>; 2]>>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("vx-audio-defaults".into())
        .spawn(move || {
            while !explicit.iter().all(|pinned| *pinned) {
                let deadline = Instant::now() + FOLLOW_DEFAULT_INTERVAL;
                while Instant::now() < deadline {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                for channel in (0..2).filter(|channel| !explicit[*channel]) {
                    if let Ok(name) = backend.resolve(channel, None)
                        && let Ok(mut posted) = defaults.lock()
                    {
                        posted[channel] = Some(name);
                    }
                }
            }
        })
        .expect("capture default-device watcher thread creation failed")
}

#[allow(clippy::too_many_arguments)] // thread entry point; args are the moved capture state
fn spawn_reader(
    channel: usize,
    initial_source: String,
    explicit_device: bool,
    capture_start: Instant,
    stop: Arc<AtomicBool>,
    message_tx: mpsc::SyncSender<CaptureMessage>,
    startup_tx: mpsc::Sender<Result<(), String>>,
    backend: Arc<dyn CaptureBackend>,
    defaults: Arc<StdMutex<[Option<String>; 2]>>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(if channel == 0 {
            "vx-audio-mic".into()
        } else {
            "vx-audio-monitor".into()
        })
        .spawn(move || {
            reader_loop(
                channel,
                initial_source,
                explicit_device,
                capture_start,
                stop,
                message_tx,
                startup_tx,
                backend,
                defaults,
            )
        })
        .expect("capture reader thread creation failed")
}

#[allow(clippy::too_many_arguments)] // thread entry point; args are the moved capture state
fn reader_loop(
    channel: usize,
    mut source: String,
    explicit_device: bool,
    capture_start: Instant,
    stop: Arc<AtomicBool>,
    message_tx: mpsc::SyncSender<CaptureMessage>,
    startup_tx: mpsc::Sender<Result<(), String>>,
    backend: Arc<dyn CaptureBackend>,
    defaults: Arc<StdMutex<[Option<String>; 2]>>,
) {
    let stream_name = if channel == 0 {
        "VXScribe local microphone"
    } else {
        "VXScribe system speaker monitor"
    };
    let mut stream = match backend.open(&source, stream_name) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = startup_tx.send(Err(error));
            return;
        }
    };
    if startup_tx.send(Ok(())).is_err() {
        return;
    }
    let mut bytes = vec![0u8; PCM_BYTES_PER_CHUNK];
    let mut last_tick = None;
    let mut dropped = 0u64;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        // The OS default moved while this device still works: follow it (passively, a new record
        // stream). The new stream opens first so a failed open keeps the old one recording.
        let posted = defaults
            .lock()
            .ok()
            .and_then(|mut posted| posted[channel].take());
        if !explicit_device && let Some(target) = posted.filter(|target| *target != source) {
            match backend.open(&target, stream_name) {
                Ok(next_stream) => {
                    tracing::info!(channel, from = %source, to = %target, "default audio device changed; following it");
                    stream = next_stream;
                    source = target.clone();
                    let _ = message_tx.try_send(CaptureMessage::Reconnected {
                        channel,
                        source: target,
                    });
                }
                Err(error) => {
                    tracing::warn!(channel, to = %target, %error, "could not follow the new default device; keeping the current one")
                }
            }
        }
        match stream.read(&mut bytes, READ_TIMEOUT) {
            Ok(false) => {} // nothing yet: look at the stop flag again
            Ok(true) => {
                let mut samples = Vec::with_capacity(FRAMES_PER_CHUNK);
                for pair in bytes.as_chunks::<2>().0 {
                    samples.push(i16::from_le_bytes([pair[0], pair[1]]));
                }
                let completion_ms = capture_start.elapsed().as_millis() as u64;
                let estimated = completion_ms.saturating_sub(TICK_MS) / TICK_MS;
                let tick = last_tick.map_or(estimated, |previous: u64| estimated.max(previous + 1));
                last_tick = Some(tick);
                match message_tx.try_send(CaptureMessage::Pcm {
                    channel,
                    tick,
                    samples,
                }) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(_)) => dropped += 1,
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
            Err(error) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                tracing::warn!(channel, source = %source, %error, "passive PulseAudio record stream disconnected; reconnecting to the current default");
                drop(stream);
                let mut connected = None;
                while !stop.load(Ordering::Acquire) && connected.is_none() {
                    thread::sleep(RECONNECT_DELAY);
                    let target = if explicit_device {
                        Ok(source.clone())
                    } else {
                        backend.resolve(channel, None)
                    };
                    if let Ok(next_source) = target
                        && let Ok(next_stream) = backend.open(&next_source, stream_name)
                    {
                        source = next_source.clone();
                        let _ = message_tx.try_send(CaptureMessage::Reconnected {
                            channel,
                            source: next_source,
                        });
                        connected = Some(next_stream);
                    }
                }
                let Some(next_stream) = connected else {
                    break;
                };
                stream = next_stream;
            }
        }
    }
    if dropped > 0 {
        tracing::warn!(
            channel,
            dropped,
            "capture queue was full; 10 ms chunks were dropped"
        );
    }
}

fn process_message(
    message: CaptureMessage,
    pending: &mut BTreeMap<u64, [Option<Vec<i16>>; 2]>,
    source_names: &mut [String; 2],
    device_switches: &mut u32,
) {
    match message {
        CaptureMessage::Pcm {
            channel,
            tick,
            samples,
        } => {
            if channel < 2 {
                pending.entry(tick).or_insert_with(|| [None, None])[channel] = Some(samples);
            }
        }
        CaptureMessage::Reconnected { channel, source } => {
            if channel < 2 {
                *device_switches = device_switches.saturating_add(1);
                source_names[channel] = source;
            }
        }
    }
}

/// Window RMS above which mic speech is loud enough to transcribe reliably (about -38 dBFS).
/// The live test's unusable mic speech was about 250/32768 = 0.008 over a 140/32768 floor.
const MIC_QUIET_RMS: f32 = 0.012;
/// Below this window RMS (about -54 dBFS) nothing on the mic counts as speech.
const MIC_SPEECH_MIN_RMS: f32 = 0.002;
/// A window this far above the tracked noise floor is treated as speech.
const SPEECH_OVER_FLOOR: f32 = 1.5;
/// 5 s of 100 ms level windows per quiet-mic verdict.
const MIC_VERDICT_WINDOWS: u32 = 50;

/// Flags a mic that carries speech (activity above its noise floor) but too quietly to transcribe.
#[derive(Default)]
struct MicQuietMonitor {
    floor: Option<f32>,
    windows: u32,
    speech: u32,
    loud: u32,
    too_quiet: bool,
}

impl MicQuietMonitor {
    /// Feed one 100 ms window RMS; returns the current verdict.
    fn update(&mut self, rms: f32) -> bool {
        let floor = self
            .floor
            .map_or(rms, |floor| if rms < floor { rms } else { floor * 1.005 });
        self.floor = Some(floor.max(1e-4));
        if rms > MIC_SPEECH_MIN_RMS && rms > floor * SPEECH_OVER_FLOOR {
            self.speech += 1;
            if rms >= MIC_QUIET_RMS {
                self.loud += 1;
            }
        }
        self.windows += 1;
        if self.windows == MIC_VERDICT_WINDOWS {
            self.too_quiet = self.speech >= 5 && self.loud * 2 < self.speech;
            self.windows = 0;
            self.speech = 0;
            self.loud = 0;
        }
        self.too_quiet
    }
}

#[derive(Default)]
struct LevelWindow {
    mic: MicQuietMonitor,
    frames: u16,
    left_sum_sq: f64,
    right_sum_sq: f64,
    left_peak: i16,
    right_peak: i16,
    left_clipped: bool,
    right_clipped: bool,
}

fn write_tick(
    tick: u64,
    pending: &mut BTreeMap<u64, [Option<Vec<i16>>; 2]>,
    raw_file: &mut File,
    levels: &mut LevelWindow,
    levels_tx: &broadcast::Sender<AudioLevels>,
    sources: &[String; 2],
    session_id: &Uuid,
) -> VxResult<()> {
    pending.retain(|frame, _| *frame >= tick);
    let channels = pending.remove(&tick).unwrap_or([None, None]);
    let left = channels[0].as_deref().unwrap_or(&[]);
    let right = channels[1].as_deref().unwrap_or(&[]);
    let mut interleaved_bytes = Vec::with_capacity(FRAMES_PER_CHUNK * 4);
    for index in 0..FRAMES_PER_CHUNK {
        let l = left.get(index).copied().unwrap_or_default();
        let r = right.get(index).copied().unwrap_or_default();
        interleaved_bytes.extend_from_slice(&l.to_le_bytes());
        interleaved_bytes.extend_from_slice(&r.to_le_bytes());
        let ln = f64::from(l) / 32768.0;
        let rn = f64::from(r) / 32768.0;
        levels.left_sum_sq += ln * ln;
        levels.right_sum_sq += rn * rn;
        levels.left_peak = levels.left_peak.max(l.saturating_abs());
        levels.right_peak = levels.right_peak.max(r.saturating_abs());
        levels.left_clipped |= l.saturating_abs() >= 32760;
        levels.right_clipped |= r.saturating_abs() >= 32760;
    }
    raw_file.write_all(&interleaved_bytes)?;
    levels.frames += 1;
    if levels.frames == 10 {
        let elapsed_ms = tick.saturating_add(1).saturating_mul(TICK_MS);
        let sample_count = f64::from(levels.frames) * FRAMES_PER_CHUNK as f64;
        let left_rms = (levels.left_sum_sq / sample_count).sqrt() as f32;
        let right_rms = (levels.right_sum_sq / sample_count).sqrt() as f32;
        let is_speech = left_rms.max(right_rms) > 0.015;
        let was_quiet = levels.mic.too_quiet;
        let mic_too_quiet = levels.mic.update(left_rms);
        if mic_too_quiet && !was_quiet {
            tracing::warn!(session_id = %session_id, left_rms, mic = %sources[0], "mic carries speech but too quietly to transcribe well; raise the mic input level");
        }
        let _ = levels_tx.send(AudioLevels {
            left_mic_rms: left_rms,
            left_mic_peak: f32::from(levels.left_peak) / 32768.0,
            right_monitor_rms: right_rms,
            right_monitor_peak: f32::from(levels.right_peak) / 32768.0,
            layout: ChannelLayout::StereoMicLeftMonitorRight,
            mic_source: sources[0].clone(),
            monitor_source: Some(sources[1].clone()),
            elapsed_ms,
            timestamp: Utc::now(),
            mic_too_quiet,
        });
        tracing::trace!(
            session_id = %session_id,
            elapsed_ms,
            left_rms,
            right_rms,
            clipped = levels.left_clipped || levels.right_clipped,
            speech = is_speech,
            "capture level window",
        );
        *levels = LevelWindow {
            mic: std::mem::take(&mut levels.mic),
            ..LevelWindow::default()
        };
    }
    Ok(())
}

/// Encode-time mic gain aims the loud end of mic speech (95th-percentile window) at this RMS.
const MIC_TARGET_RMS: f32 = 0.06;
/// Never boost the mic more than +20 dB (the boost that made the live test's quiet mic usable).
const MIC_MAX_GAIN: f32 = 10.0;

struct RawScan {
    right_silent: bool,
    /// Digital gain (>= 1) for the mic channel at encode time.
    mic_gain: f32,
}

/// One pass over staged PCM: is the monitor silent, and how much should the mic be raised.
fn scan_raw_capture(path: &Path) -> VxResult<RawScan> {
    let mut file = File::open(path)?;
    let mut bytes = vec![0u8; 64 * 1024];
    let mut carry = Vec::with_capacity(4);
    let mut count = 0u64;
    let mut peak = 0i16;
    let mut mic_windows = Vec::new();
    let mut mic_sum_sq = 0f64;
    let mut mic_abs_histogram = vec![0u64; 32_768];
    loop {
        let read = file.read(&mut bytes)?;
        if read == 0 {
            break;
        }
        let mut combined = Vec::with_capacity(carry.len() + read);
        combined.extend_from_slice(&carry);
        combined.extend_from_slice(&bytes[..read]);
        let complete = combined.len() / 4 * 4;
        for frame in combined[..complete].as_chunks::<4>().0 {
            let mic = i16::from_le_bytes([frame[0], frame[1]]);
            let value = i16::from_le_bytes([frame[2], frame[3]]);
            count += 1;
            peak = peak.max(value.saturating_abs());
            mic_abs_histogram[mic.saturating_abs() as usize] += 1;
            let mic = f64::from(mic) / 32768.0;
            mic_sum_sq += mic * mic;
            if count.is_multiple_of(FRAMES_PER_CHUNK as u64 * 10) {
                mic_windows.push((mic_sum_sq / (FRAMES_PER_CHUNK * 10) as f64).sqrt() as f32);
                mic_sum_sq = 0.0;
            }
        }
        carry.clear();
        carry.extend_from_slice(&combined[complete..]);
    }
    if !carry.is_empty() {
        return Err(VxError::Audio(
            "raw PCM staging file ended on a partial stereo frame".into(),
        ));
    }
    Ok(RawScan {
        right_silent: right_channel_silence_metrics(count, peak),
        mic_gain: mic_gain(mic_windows, &mic_abs_histogram),
    })
}

/// Gain that lifts quiet mic speech toward `MIC_TARGET_RMS`. Stays 1 when the mic is already loud
/// enough or holds no speech (boosting bare noise invites hallucinated lines), and leaves 10 %
/// headroom under the 99.9th-percentile sample so speech never clips; rarer clicks may.
fn mic_gain(mut windows: Vec<f32>, abs_histogram: &[u64]) -> f32 {
    if windows.len() < 10 {
        return 1.0;
    }
    windows.sort_by(f32::total_cmp);
    let percentile = |p: f64| windows[((windows.len() - 1) as f64 * p) as usize];
    let floor = percentile(0.10);
    let level = percentile(0.95);
    if level < MIC_SPEECH_MIN_RMS || level < floor * SPEECH_OVER_FLOOR || level >= MIC_TARGET_RMS {
        return 1.0;
    }
    let total: u64 = abs_histogram.iter().sum();
    let mut seen = 0u64;
    let mut p999 = 0usize;
    for (amplitude, n) in abs_histogram.iter().enumerate() {
        seen += n;
        if seen * 1000 >= total * 999 {
            p999 = amplitude;
            break;
        }
    }
    let headroom = if p999 == 0 {
        MIC_MAX_GAIN
    } else {
        0.9 * 32767.0 / p999 as f32
    };
    (MIC_TARGET_RMS / level)
        .min(MIC_MAX_GAIN)
        .min(headroom)
        .max(1.0)
}

fn apply_gain(sample: i16, gain: f32) -> i16 {
    if gain == 1.0 {
        sample
    } else {
        (f32::from(sample) * gain).round().clamp(-32768.0, 32767.0) as i16
    }
}

fn staged_raw_path(output_dir: &Path, session_id: Uuid) -> PathBuf {
    output_dir.join(format!(".{session_id}.pcm.partial"))
}

fn encoded_partial_path(audio_path: &Path) -> PathBuf {
    audio_path.with_file_name(format!(
        ".{}.partial",
        audio_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("capture")
    ))
}

/// Sessions with PCM still staged in `output_dir`: a capture the daemon never finalized.
pub fn staged_capture_sessions(output_dir: &Path) -> Vec<Uuid> {
    let Ok(entries) = fs::read_dir(output_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let name = entry.ok()?.file_name();
            let id = name
                .to_str()?
                .strip_prefix('.')?
                .strip_suffix(".pcm.partial")?;
            Uuid::parse_str(id).ok()
        })
        .collect()
}

/// Finalize PCM a capture left staged because the daemon died (kill -9, crash, power loss) or
/// `stop` failed, into a playable file. `Ok(None)` when nothing usable is staged for the session.
/// The staged PCM is deleted only after the encoded file is safely in place.
pub fn recover_partial_capture(
    output_dir: &Path,
    session_id: Uuid,
    format: AudioFormat,
    auto_detect_speakerphone: bool,
    mic_only: bool,
) -> VxResult<Option<CaptureArtifact>> {
    let raw_path = staged_raw_path(output_dir, session_id);
    let Ok(meta) = fs::metadata(&raw_path) else {
        return Ok(None);
    };
    let frames = meta.len() / 4;
    if frames == 0 {
        fs::remove_file(&raw_path)?;
        return Ok(None);
    }
    // A kill can land mid-write; drop the torn tail frame so the rest encodes.
    OpenOptions::new()
        .write(true)
        .open(&raw_path)?
        .set_len(frames * 4)?;
    let audio_path = output_dir.join(format!("{session_id}.{}", format.extension()));
    let scan = scan_raw_capture(&raw_path)?;
    let layout = if mic_only || (auto_detect_speakerphone && scan.right_silent) {
        ChannelLayout::MonoSpeakerphone
    } else {
        ChannelLayout::StereoMicLeftMonitorRight
    };
    let channels = if layout == ChannelLayout::MonoSpeakerphone {
        1
    } else {
        2
    };
    // A final file here means the crash came after encoding; it is kept only if it decodes to
    // the full staged length, otherwise it is rebuilt from the PCM (which outlives both).
    let encoded = audio_path.exists()
        && crate::encoder::verify_encoded_file(&audio_path, format, Some(channels), Some(frames))
            .inspect_err(|err| tracing::warn!(%session_id, error = %err, "rebuilding a damaged capture from its staged PCM"))
            .is_ok();
    if !encoded {
        let _ = fs::remove_file(encoded_partial_path(&audio_path));
        finalize_raw_capture(
            &raw_path,
            &audio_path,
            format,
            SAMPLE_RATE,
            layout,
            scan.mic_gain,
        )?;
    }
    fs::remove_file(&raw_path)?;
    let ended_at = meta
        .modified()
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| Utc::now());
    let duration_ms = frames * 1000 / u64::from(SAMPLE_RATE);
    tracing::info!(%session_id, duration_ms, mic_gain = scan.mic_gain, ?layout, "recovered interrupted capture");
    Ok(Some(CaptureArtifact {
        session_id,
        byte_size: fs::metadata(&audio_path)?.len(),
        audio_path,
        format,
        sample_rate: SAMPLE_RATE,
        channels,
        layout,
        duration_ms,
        started_at: ended_at - chrono::Duration::milliseconds(duration_ms as i64),
        ended_at,
        device_switches: 0,
    }))
}

fn finalize_raw_capture(
    raw_path: &Path,
    audio_path: &Path,
    format: AudioFormat,
    sample_rate: u32,
    layout: ChannelLayout,
    mic_gain: f32,
) -> VxResult<()> {
    let channels = if layout == ChannelLayout::MonoSpeakerphone {
        1
    } else {
        2
    };
    let partial_path = encoded_partial_path(audio_path);
    if partial_path.exists() {
        return Err(VxError::Audio(format!(
            "refusing to overwrite partial encoded file {}",
            partial_path.display()
        )));
    }
    let mut encoder: Box<dyn AudioEncoder> =
        create_audio_encoder(&partial_path, format, sample_rate, channels)?;
    let mut raw_file = File::open(raw_path)?;
    let mut bytes = vec![0u8; 64 * 1024];
    let mut carry = Vec::new();
    loop {
        let read = raw_file.read(&mut bytes)?;
        if read == 0 {
            break;
        }
        let mut block = Vec::with_capacity(carry.len() + read);
        block.extend_from_slice(&carry);
        block.extend_from_slice(&bytes[..read]);
        let frame_bytes = block.len() / 4 * 4;
        carry.clear();
        carry.extend_from_slice(&block[frame_bytes..]);
        let mut samples = Vec::with_capacity(frame_bytes / 2);
        for frame in block[..frame_bytes].as_chunks::<4>().0 {
            samples.push(apply_gain(
                i16::from_le_bytes([frame[0], frame[1]]),
                mic_gain,
            ));
            samples.push(i16::from_le_bytes([frame[2], frame[3]]));
        }
        let output = if channels == 1 {
            samples
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| pair[0])
                .collect::<Vec<_>>()
        } else {
            samples
        };
        encoder.write_interleaved_i16(&output)?;
    }
    if !carry.is_empty() {
        return Err(VxError::Encode(
            "raw PCM staging file ended on a partial stereo frame".into(),
        ));
    }
    encoder.finish()?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(&partial_path)?
        .sync_all()?;
    // Callers delete the staged PCM after this returns, so the encode must prove complete first.
    let frames = fs::metadata(raw_path)?.len() / 4;
    crate::encoder::verify_encoded_file(&partial_path, format, Some(channels), Some(frames))?;
    // rename, not hard_link: recovery may be replacing a damaged final file.
    fs::rename(&partial_path, audio_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(session_id: Uuid, output_dir: PathBuf) -> CaptureConfig {
        CaptureConfig {
            session_id,
            output_dir,
            sample_rate: SAMPLE_RATE,
            format: AudioFormat::Wav,
            mic_source_override: None,
            monitor_source_override: None,
            auto_detect_speakerphone: true,
            mic_only: false,
        }
    }

    #[tokio::test]
    #[ignore = "records the real room microphone; run explicitly with --ignored"]
    async fn live_passive_capture_creates_artifact_without_changing_defaults() {
        let before = PulseRuntimeProbe::probe();
        if !before.server_available || !before.libpulse_simple_loaded {
            eprintln!(
                "skipping live capture: no active PulseAudio/PipeWire-Pulse runtime ({:?})",
                before.error
            );
            return;
        }
        let Some(_mic) = before.default_source_name.clone() else {
            eprintln!("skipping live capture: no default source");
            return;
        };
        let Some(monitor) = before.default_monitor_name.clone() else {
            eprintln!("skipping live capture: no default monitor");
            return;
        };
        if !before.available_sources.contains(&monitor) {
            eprintln!("skipping live capture: default sink monitor is not available as a source");
            return;
        }

        let output_dir = std::env::temp_dir().join(format!("vx-audio-live-{}", Uuid::new_v4()));
        let capturer = NativeAudioCapturer::new();
        let session = Uuid::new_v4();
        let config = test_config(session, output_dir.clone());
        capturer.start(config).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let artifact = capturer.stop(session).await.unwrap();
        assert!(artifact.duration_ms >= 900);
        assert!(artifact.byte_size > 44);
        assert!(artifact.audio_path.exists());
        let after = PulseRuntimeProbe::probe();
        assert_eq!(before.default_source_name, after.default_source_name);
        assert_eq!(before.default_sink_name, after.default_sink_name);
        let _ = fs::remove_dir_all(output_dir);
    }

    #[tokio::test]
    async fn capture_rejects_unknown_session_and_duplicate_start() {
        let capturer = NativeAudioCapturer::new();
        let error = capturer.stop(Uuid::new_v4()).await.unwrap_err();
        assert!(matches!(error, VxError::NotFound(_)));
    }

    #[test]
    fn wall_clock_tick_alignment_keeps_missing_channel_silent_and_stereo_ordered() {
        let mut pending = BTreeMap::new();
        pending.insert(0, [Some(vec![10; FRAMES_PER_CHUNK]), None]);
        let dir = std::env::temp_dir().join(format!("vx-audio-tick-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pcm.raw");
        let mut file = File::create(&path).unwrap();
        let mut levels = LevelWindow::default();
        let (tx, _) = broadcast::channel(4);
        write_tick(
            0,
            &mut pending,
            &mut file,
            &mut levels,
            &tx,
            &["mic".into(), "monitor".into()],
            &Uuid::new_v4(),
        )
        .unwrap();
        drop(file);
        let mut read = File::open(&path).unwrap();
        let mut bytes = [0u8; 4];
        read.read_exact(&mut bytes).unwrap();
        assert_eq!(i16::from_le_bytes([bytes[0], bytes[1]]), 10);
        assert_eq!(i16::from_le_bytes([bytes[2], bytes[3]]), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn silent_monitor_raw_capture_is_scanned_and_finalized_as_mono() {
        let dir = std::env::temp_dir().join(format!("vx-audio-mono-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("capture.pcm.partial");
        let output = dir.join("capture.wav");
        let mut raw_file = File::create(&raw).unwrap();
        for frame in 0..2_000i16 {
            raw_file
                .write_all(&(frame.wrapping_mul(10)).to_le_bytes())
                .unwrap();
            raw_file.write_all(&0i16.to_le_bytes()).unwrap();
        }
        drop(raw_file);
        assert!(scan_raw_capture(&raw).unwrap().right_silent);
        finalize_raw_capture(
            &raw,
            &output,
            AudioFormat::Wav,
            SAMPLE_RATE,
            ChannelLayout::MonoSpeakerphone,
            1.0,
        )
        .unwrap();
        let mut reader = hound::WavReader::open(&output).unwrap();
        assert_eq!(reader.spec().channels, 1);
        assert_eq!(reader.samples::<i16>().count(), 2_000);
        let _ = fs::remove_dir_all(dir);
    }

    /// Synthetic passive source: every stream yields a constant set by its source name, in real time.
    struct FakeBackend {
        defaults: StdMutex<[String; 2]>,
        /// Streams currently open; a real backend's would be visible as PulseAudio source-outputs.
        open_streams: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FakeBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                defaults: StdMutex::new(["mic-a".into(), "mon-a".into()]),
                open_streams: Arc::default(),
            })
        }

        fn open_streams(&self) -> usize {
            self.open_streams.load(Ordering::SeqCst)
        }
    }

    fn fake_level(source: &str) -> i16 {
        match source {
            "mic-a" => 3000,
            "mic-b" => 6000,
            "mon-a" => -4000,
            _ => 0,
        }
    }

    impl CaptureBackend for FakeBackend {
        fn resolve(&self, channel: usize, override_name: Option<&str>) -> Result<String, String> {
            Ok(override_name.map_or_else(
                || self.defaults.lock().unwrap()[channel].clone(),
                str::to_owned,
            ))
        }

        fn open(&self, source: &str, _: &str) -> Result<Box<dyn RecordStream>, String> {
            if source == "broken" {
                return Err("device busy".into());
            }
            self.open_streams.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeStream {
                value: fake_level(source),
                next: Instant::now(),
                paused: source == "paused",
                open_streams: Arc::clone(&self.open_streams),
            }))
        }
    }

    struct FakeStream {
        value: i16,
        next: Instant,
        /// A corked or suspended source: it stays connected but never delivers a sample.
        paused: bool,
        open_streams: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.open_streams.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl RecordStream for FakeStream {
        fn read(&mut self, bytes: &mut [u8], timeout: Duration) -> Result<bool, String> {
            if self.paused {
                thread::sleep(timeout);
                return Ok(false);
            }
            self.next += Duration::from_millis(TICK_MS);
            thread::sleep(self.next.saturating_duration_since(Instant::now()));
            for pair in bytes.as_chunks_mut::<2>().0 {
                pair.copy_from_slice(&self.value.to_le_bytes());
            }
            Ok(true)
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vx-audio-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wav_channels(path: &Path) -> (Vec<i16>, Vec<i16>) {
        let mut reader = hound::WavReader::open(path).unwrap();
        assert_eq!(reader.spec().channels, 2);
        let samples: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
        let left = samples.iter().step_by(2).copied().collect();
        let right = samples.iter().skip(1).step_by(2).copied().collect();
        (left, right)
    }

    #[tokio::test]
    async fn capture_follows_a_default_device_switch_while_the_old_device_still_works() {
        let dir = temp_dir("follow");
        let backend = FakeBackend::new();
        let capturer = NativeAudioCapturer::with_backend(backend.clone());
        let session = Uuid::new_v4();
        capturer
            .start(test_config(session, dir.clone()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Fake device-change event: the OS default mic moves to mic-b; mic-a keeps working.
        backend.defaults.lock().unwrap()[0] = "mic-b".into();
        tokio::time::sleep(Duration::from_millis(700)).await;
        let artifact = capturer.stop(session).await.unwrap();

        assert_eq!(artifact.device_switches, 1);
        let (left, right) = wav_channels(&artifact.audio_path);
        let first = left
            .iter()
            .position(|s| *s == 3000)
            .expect("old mic recorded");
        let switched = left
            .iter()
            .position(|s| *s == 6000)
            .expect("new default mic recorded");
        assert!(first < switched);
        assert!(left[switched..].iter().all(|s| *s == 6000 || *s == 0));
        assert!(right.iter().filter(|s| **s != 0).all(|s| *s == -4000));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn every_stream_closes_on_stop_on_a_device_switch_and_on_a_failed_start() {
        let dir = temp_dir("streams");
        let backend = FakeBackend::new();
        let capturer = NativeAudioCapturer::with_backend(backend.clone());
        assert_eq!(
            backend.open_streams(),
            0,
            "nothing is held while not recording"
        );
        let session = Uuid::new_v4();
        capturer
            .start(test_config(session, dir.clone()))
            .await
            .unwrap();
        assert_eq!(backend.open_streams(), 2);
        backend.defaults.lock().unwrap()[0] = "mic-b".into();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            backend.open_streams(),
            2,
            "the old mic stream closes on a switch"
        );
        capturer.stop(session).await.unwrap();
        assert_eq!(backend.open_streams(), 0, "stop closes every stream");

        // The monitor cannot open: start fails and the mic stream it did open is closed again.
        backend.defaults.lock().unwrap()[1] = "broken".into();
        let failed = Uuid::new_v4();
        assert!(
            capturer
                .start(test_config(failed, dir.clone()))
                .await
                .is_err()
        );
        assert_eq!(
            backend.open_streams(),
            0,
            "a failed start leaves nothing open"
        );
        assert!(capturer.active_session().await.is_none());
        assert!(staged_capture_sessions(&dir).is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stop_returns_and_closes_every_stream_when_a_source_delivers_nothing() {
        let dir = temp_dir("paused");
        let backend = FakeBackend::new();
        backend.defaults.lock().unwrap()[0] = "paused".into();
        let capturer = NativeAudioCapturer::with_backend(backend.clone());
        let session = Uuid::new_v4();
        capturer
            .start(test_config(session, dir.clone()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let stopped = tokio::time::timeout(Duration::from_secs(5), capturer.stop(session)).await;
        let artifact = stopped
            .expect("Stop must return while the mic source delivers nothing")
            .unwrap();
        assert_eq!(backend.open_streams(), 0, "Stop releases both streams");
        assert!(artifact.audio_path.exists());
        assert!(capturer.active_session().await.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn pinned_devices_do_not_follow_the_default() {
        let dir = temp_dir("pinned");
        let backend = FakeBackend::new();
        let capturer = NativeAudioCapturer::with_backend(backend.clone());
        let session = Uuid::new_v4();
        let mut config = test_config(session, dir.clone());
        config.mic_source_override = Some("mic-a".into());
        capturer.start(config).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        backend.defaults.lock().unwrap()[0] = "mic-b".into();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let artifact = capturer.stop(session).await.unwrap();
        assert_eq!(artifact.device_switches, 0);
        let (left, _) = wav_channels(&artifact.audio_path);
        assert!(!left.contains(&6000));
        let _ = fs::remove_dir_all(dir);
    }

    /// Child half of the kill -9 test: no-op unless that test re-runs this binary for it.
    #[tokio::test]
    async fn kill_child_capture() {
        let (Ok(dir), Ok(session)) = (
            std::env::var("VX_KILL_CHILD_DIR"),
            std::env::var("VX_KILL_CHILD_SESSION"),
        ) else {
            return;
        };
        let capturer = NativeAudioCapturer::with_backend(FakeBackend::new());
        let config = test_config(session.parse().unwrap(), PathBuf::from(dir));
        capturer.start(config).await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        panic!("the parent test should have killed this capture");
    }

    #[test]
    fn kill_9_mid_capture_is_recovered_into_a_playable_file() {
        let dir = temp_dir("kill9");
        let session = Uuid::new_v4();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "capture::tests::kill_child_capture",
                "--nocapture",
            ])
            .env("VX_KILL_CHILD_DIR", &dir)
            .env("VX_KILL_CHILD_SESSION", session.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let raw = staged_raw_path(&dir, session);
        let deadline = Instant::now() + Duration::from_secs(15);
        // Wait for 1.5 s of staged stereo PCM, then SIGKILL mid-capture.
        while fs::metadata(&raw).map_or(0, |m| m.len()) < 96_000 {
            assert!(Instant::now() < deadline, "child never staged audio");
            thread::sleep(Duration::from_millis(50));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        // A kill can also tear the last frame.
        OpenOptions::new()
            .append(true)
            .open(&raw)
            .unwrap()
            .write_all(&[1, 2])
            .unwrap();
        let staged_frames = fs::metadata(&raw).unwrap().len() / 4;

        assert_eq!(staged_capture_sessions(&dir), vec![session]);
        let artifact = recover_partial_capture(&dir, session, AudioFormat::Wav, true, false)
            .unwrap()
            .expect("staged capture recovered");
        assert_eq!(artifact.layout, ChannelLayout::StereoMicLeftMonitorRight);
        assert!(artifact.duration_ms >= 1_500);
        let (left, right) = wav_channels(&artifact.audio_path);
        assert_eq!(left.len() as u64, staged_frames);
        assert!(left.iter().filter(|s| **s != 0).all(|s| *s == 3000));
        assert!(left.iter().filter(|s| **s == 3000).count() > 16_000);
        assert!(right.iter().filter(|s| **s != 0).all(|s| *s == -4000));
        assert!(!raw.exists());
        assert!(staged_capture_sessions(&dir).is_empty());
        assert!(
            recover_partial_capture(&dir, session, AudioFormat::Wav, true, false)
                .unwrap()
                .is_none()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn recovery_rebuilds_a_flac_damaged_in_the_middle_before_deleting_the_pcm() {
        let dir = temp_dir("flac-mid");
        let session = Uuid::new_v4();
        let raw = staged_raw_path(&dir, session);
        let frames: Vec<[i16; 2]> = (0..10 * 16_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                [
                    ((t * 300.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16,
                    ((t * 440.0 * std::f32::consts::TAU).sin() * 6_000.0) as i16,
                ]
            })
            .collect();
        write_raw(&raw, &frames);
        // The crash came after the final encode, which was then damaged mid-file.
        let flac = dir.join(format!("{session}.flac"));
        let pcm: Vec<i16> = frames.iter().flatten().copied().collect();
        crate::encoder::encode_interleaved_i16(&flac, AudioFormat::Flac, SAMPLE_RATE, 2, &pcm)
            .unwrap();
        let mut damaged = fs::read(&flac).unwrap();
        let mid = damaged.len() / 2;
        damaged[mid] ^= 0x10;
        fs::write(&flac, &damaged).unwrap();

        let artifact = recover_partial_capture(&dir, session, AudioFormat::Flac, true, false)
            .unwrap()
            .expect("staged capture recovered");
        assert!(
            fs::read(&artifact.audio_path).unwrap() != damaged,
            "the damaged FLAC was kept and the good PCM deleted"
        );
        assert!(!raw.exists());
        let _ = fs::remove_dir_all(dir);
    }

    /// `seconds` of stereo PCM: mic = noise (RMS ~140, like the live test's floor) plus 1 s on /
    /// 1 s off 300 Hz speech bursts of `speech_amp`, with an optional full-scale click;
    /// monitor = a steady 440 Hz tone.
    fn mic_fixture(seconds: usize, speech_amp: f32, click: bool) -> Vec<[i16; 2]> {
        let mut seed = 0x2545_f491_u32;
        (0..seconds * SAMPLE_RATE as usize)
            .map(|n| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((seed >> 16) as f32 / 65_535.0 - 0.5) * 485.0;
                let t = n as f32 / SAMPLE_RATE as f32;
                let speech = if (n / SAMPLE_RATE as usize) % 2 == 1 {
                    (t * 300.0 * std::f32::consts::TAU).sin() * speech_amp
                } else {
                    0.0
                };
                let clicked = click && (48_000..48_040).contains(&n);
                let mic = if clicked { 32_000.0 } else { noise + speech };
                let monitor = (t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0;
                [mic as i16, monitor as i16]
            })
            .collect()
    }

    fn write_raw(path: &Path, frames: &[[i16; 2]]) {
        let mut bytes = Vec::with_capacity(frames.len() * 4);
        for [l, r] in frames {
            bytes.extend_from_slice(&l.to_le_bytes());
            bytes.extend_from_slice(&r.to_le_bytes());
        }
        fs::write(path, bytes).unwrap();
    }

    fn rms(samples: &[i16]) -> f32 {
        let sum: f64 = samples.iter().map(|s| f64::from(*s).powi(2)).sum();
        (sum / samples.len() as f64).sqrt() as f32
    }

    /// Per-100 ms mic RMS, as the live meter sees it.
    fn meter_verdicts(frames: &[[i16; 2]]) -> Vec<bool> {
        let mut monitor = MicQuietMonitor::default();
        frames
            .chunks(FRAMES_PER_CHUNK * 10)
            .map(|window| {
                let left: Vec<i16> = window.iter().map(|f| f[0]).collect();
                monitor.update(rms(&left) / 32768.0)
            })
            .collect()
    }

    #[test]
    fn quiet_mic_speech_is_raised_at_encode_and_the_monitor_is_untouched() {
        let dir = temp_dir("gain");
        let raw = dir.join("quiet.pcm.partial");
        let output = dir.join("quiet.wav");
        // Speech RMS ~250 over a ~140 floor: the live test's untranscribable mic at 38 % gain.
        let frames = mic_fixture(20, 330.0, true);
        write_raw(&raw, &frames);
        let scan = scan_raw_capture(&raw).unwrap();
        assert!(!scan.right_silent);
        assert!(
            (5.0..=MIC_MAX_GAIN).contains(&scan.mic_gain),
            "gain {} (a single click must not cancel the boost)",
            scan.mic_gain
        );
        finalize_raw_capture(
            &raw,
            &output,
            AudioFormat::Wav,
            SAMPLE_RATE,
            ChannelLayout::StereoMicLeftMonitorRight,
            scan.mic_gain,
        )
        .unwrap();
        let (left, right) = wav_channels(&output);
        let speech = SAMPLE_RATE as usize..2 * SAMPLE_RATE as usize;
        let before: Vec<i16> = frames[speech.clone()].iter().map(|f| f[0]).collect();
        assert!(rms(&left[speech]) > 5.0 * rms(&before));
        assert_eq!(
            left[48_000], 32_767,
            "the click saturates instead of wrapping"
        );
        assert_eq!(right, frames.iter().map(|f| f[1]).collect::<Vec<_>>());

        // The live meter flags it while speech is on the mic.
        assert!(meter_verdicts(&frames).iter().any(|quiet| *quiet));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn healthy_or_speechless_mic_is_neither_boosted_nor_flagged() {
        let dir = temp_dir("nogain");
        let raw = dir.join("mic.pcm.partial");
        for (label, frames) in [
            ("healthy speech", mic_fixture(20, 6_000.0, false)),
            ("noise only", mic_fixture(20, 0.0, false)),
        ] {
            write_raw(&raw, &frames);
            assert_eq!(scan_raw_capture(&raw).unwrap().mic_gain, 1.0, "{label}");
            assert!(
                meter_verdicts(&frames).iter().all(|quiet| !quiet),
                "{label}"
            );
        }
        let _ = fs::remove_dir_all(dir);
    }
}

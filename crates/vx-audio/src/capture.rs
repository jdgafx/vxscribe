//! Passive dual-source capture and disk-backed capture finalization.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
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
use crate::pulse_ffi::{PulseRuntimeProbe, PulseSimpleLib};

const SAMPLE_RATE: u32 = 16_000;
const FRAMES_PER_CHUNK: usize = 160; // 10 ms at 16 kHz
const PCM_BYTES_PER_CHUNK: usize = FRAMES_PER_CHUNK * 2;
const TICK_MS: u64 = 10;
const OUTPUT_GRACE_TICKS: u64 = 3;
const SYNC_INTERVAL_TICKS: u64 = 100;
const RECONNECT_DELAY: Duration = Duration::from_millis(250);
const INITIAL_STREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// Passive dual-channel (`L=Mic`, `R=Speaker Monitor`) native in-process capturer.
/// It opens only independent PulseAudio `PA_STREAM_RECORD` simple API streams.
pub struct NativeAudioCapturer {
    active: Mutex<Option<ActiveCapture>>,
    levels_tx: broadcast::Sender<AudioLevels>,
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
    Disconnected {
        channel: usize,
    },
    Reconnected {
        channel: usize,
        source: String,
    },
}

impl NativeAudioCapturer {
    pub fn new() -> Self {
        let (levels_tx, _) = broadcast::channel(128);
        Self {
            active: Mutex::new(None),
            levels_tx,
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

        let snapshot = PulseRuntimeProbe::inspect().map_err(|error| {
            VxError::Audio(format!(
                "PulseAudio/PipeWire server is unavailable: {error}"
            ))
        })?;
        let mic_source = resolve_source(&snapshot, 0, config.mic_source_override.as_deref())
            .map_err(VxError::Audio)?;
        let monitor_source =
            resolve_source(&snapshot, 1, config.monitor_source_override.as_deref())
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
        let raw_path = config
            .output_dir
            .join(format!(".{}.pcm.partial", config.session_id));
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
    );
    if result.is_err() {
        stop.store(true, Ordering::Release);
    }
    result
}

#[allow(clippy::too_many_arguments)] // thread entry point; args are the moved capture state
fn capture_worker_inner(
    config: &CaptureConfig,
    audio_path: &PathBuf,
    raw_path: &PathBuf,
    mic_source: String,
    monitor_source: String,
    stop: Arc<AtomicBool>,
    levels_tx: broadcast::Sender<AudioLevels>,
    ready_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
) -> VxResult<CaptureSummary> {
    let mut raw_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(raw_path)?;
    // Keep reader back-pressure bounded to well under one second of PCM even if storage stalls.
    let (message_tx, message_rx) = mpsc::sync_channel(1024); // ~5 s of headroom per channel
    let (startup_tx, startup_rx) = mpsc::channel();
    let capture_start = Instant::now();
    let mic_handle = spawn_reader(
        0,
        mic_source.clone(),
        config.mic_source_override.is_some(),
        capture_start,
        Arc::clone(&stop),
        message_tx.clone(),
        startup_tx.clone(),
    );
    let monitor_handle = spawn_reader(
        1,
        monitor_source.clone(),
        config.monitor_source_override.is_some(),
        capture_start,
        Arc::clone(&stop),
        message_tx.clone(),
        startup_tx,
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
        drop(raw_file);
        let _ = fs::remove_file(raw_path);
        return Err(VxError::Audio(error));
    }
    if ready_tx.send(Ok(())).is_err() {
        stop.store(true, Ordering::Release);
        let _ = mic_handle.join();
        let _ = monitor_handle.join();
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
    let should_downmix = config.auto_detect_speakerphone && scan_right_channel_silence(raw_path)?;
    if should_downmix {
        summary.layout = ChannelLayout::MonoSpeakerphone;
    }
    finalize_raw_capture(
        raw_path,
        audio_path,
        config.format,
        SAMPLE_RATE,
        summary.layout,
    )?;
    let _ = fs::remove_file(raw_path);
    tracing::info!(
        session_id = %config.session_id,
        frames = summary.frame_count,
        device_switches = summary.device_switches,
        mic_source = %summary.mic_source,
        monitor_source = %summary.monitor_source,
        layout = ?summary.layout,
        "passive capture finalized",
    );
    Ok(summary)
}

fn spawn_reader(
    channel: usize,
    initial_source: String,
    explicit_device: bool,
    capture_start: Instant,
    stop: Arc<AtomicBool>,
    message_tx: mpsc::SyncSender<CaptureMessage>,
    startup_tx: mpsc::Sender<Result<(), String>>,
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
            )
        })
        .expect("capture reader thread creation failed")
}

fn reader_loop(
    channel: usize,
    mut source: String,
    explicit_device: bool,
    capture_start: Instant,
    stop: Arc<AtomicBool>,
    message_tx: mpsc::SyncSender<CaptureMessage>,
    startup_tx: mpsc::Sender<Result<(), String>>,
) {
    let lib = match PulseSimpleLib::load() {
        Ok(lib) => lib,
        Err(error) => {
            let _ = startup_tx.send(Err(error.to_string()));
            return;
        }
    };
    let stream_name = if channel == 0 {
        "VXScribe local microphone"
    } else {
        "VXScribe system speaker monitor"
    };
    let mut stream = match lib.open_record_stream(&source, stream_name) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = startup_tx.send(Err(error.to_string()));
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
        match stream.read(&mut bytes) {
            Ok(()) => {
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
                let _ = message_tx.try_send(CaptureMessage::Disconnected { channel });
                tracing::warn!(channel, source = %source, %error, "passive PulseAudio record stream disconnected; reconnecting to the current default");
                drop(stream);
                let mut connected = None;
                while !stop.load(Ordering::Acquire) && connected.is_none() {
                    thread::sleep(RECONNECT_DELAY);
                    let target = if explicit_device {
                        Ok(source.clone())
                    } else {
                        PulseRuntimeProbe::inspect()
                            .map_err(|error| error.to_string())
                            .and_then(|snapshot| resolve_source(&snapshot, channel, None))
                    };
                    if let Ok(next_source) = target
                        && let Ok(next_stream) = lib.open_record_stream(&next_source, stream_name)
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
        CaptureMessage::Disconnected { channel } => {
            if channel < 2 {
                *device_switches = device_switches.saturating_add(1);
            }
        }
        CaptureMessage::Reconnected { channel, source } => {
            if channel < 2 {
                source_names[channel] = source;
            }
        }
    }
}

#[derive(Default)]
struct LevelWindow {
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
        *levels = LevelWindow::default();
    }
    Ok(())
}

fn scan_right_channel_silence(path: &PathBuf) -> VxResult<bool> {
    let mut file = File::open(path)?;
    let mut bytes = vec![0u8; 64 * 1024];
    let mut carry = Vec::with_capacity(4);
    let mut sum_sq = 0.0f64;
    let mut count = 0u64;
    let mut peak = 0i16;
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
            let value = i16::from_le_bytes([frame[2], frame[3]]);
            sum_sq += (f64::from(value) / 32768.0).powi(2);
            count += 1;
            peak = peak.max(value.saturating_abs());
        }
        carry.clear();
        carry.extend_from_slice(&combined[complete..]);
    }
    if !carry.is_empty() {
        return Err(VxError::Audio(
            "raw PCM staging file ended on a partial stereo frame".into(),
        ));
    }
    Ok(right_channel_silence_metrics(sum_sq, count, peak))
}

fn finalize_raw_capture(
    raw_path: &PathBuf,
    audio_path: &PathBuf,
    format: AudioFormat,
    sample_rate: u32,
    layout: ChannelLayout,
) -> VxResult<()> {
    let channels = if layout == ChannelLayout::MonoSpeakerphone {
        1
    } else {
        2
    };
    let partial_path = audio_path.with_file_name(format!(
        ".{}.partial",
        audio_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("capture")
    ));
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
            samples.push(i16::from_le_bytes([frame[0], frame[1]]));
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
    fs::hard_link(&partial_path, audio_path)?;
    fs::remove_file(&partial_path)?;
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
        }
    }

    #[tokio::test]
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
        assert!(scan_right_channel_silence(&raw).unwrap());
        finalize_raw_capture(
            &raw,
            &output,
            AudioFormat::Wav,
            SAMPLE_RATE,
            ChannelLayout::MonoSpeakerphone,
        )
        .unwrap();
        let mut reader = hound::WavReader::open(&output).unwrap();
        assert_eq!(reader.spec().channels, 1);
        assert_eq!(reader.samples::<i16>().count(), 2_000);
        let _ = fs::remove_dir_all(dir);
    }
}

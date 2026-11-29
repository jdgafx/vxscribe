//! Live transcription for the VX Scribe Chrome extension.
//!
//! The extension sends numbered 100 ms frames of 16 kHz 16-bit PCM over `/ws/live` (two
//! interleaved channels in a meeting: 0 = microphone, 1 = the meeting tab; one in dictation).
//! Each frame is appended to `<data>/live/<id>/audio.pcm` and acknowledged only once it is synced
//! to disk, so the extension can delete its own copy. A per-session worker streams that file to
//! Deepgram's live API (the key stays here) and survives drops: it reconnects with backoff and
//! replays from the earliest point not yet final, and [`Stitcher`] keeps one timeline.
//! Finished sessions become ordinary meetings (FLAC + transcript), so notes and Drive run as for
//! any other recording; if live transcription could not finish, the meeting is queued for the
//! normal batch transcription instead, so a recording is never lost.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Path as AxPath, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{broadcast, watch};
use tokio_tungstenite::tungstenite;
use uuid::Uuid;
use vx_core::{AudioFormat, ChannelLayout, JobKind, MeetingStatus, ProviderVendor, SecretStore};
use vx_core::{VxError, VxResult};
use vx_providers::live::{
    CommittedResult, LIVE_MODEL, LIVE_SAMPLE_RATE, LiveEvent, LiveMode, LivePiece, LiveQuery,
    Stitched, Stitcher, deepgram_live_url, parse_live_message,
};

use crate::auth::Caller;
use crate::pipeline::TranscriptFormat;
use crate::server::{ApiError, ApiResult, AppState, require_local_owner};

pub const FRAME_MS: u32 = 100;
pub const SAMPLES_PER_FRAME: usize = (LIVE_SAMPLE_RATE as usize) * (FRAME_MS as usize) / 1000;
/// Subprotocol the server selects on `/ws/live` (the client also offers `vx-bearer.<token>`).
pub const LIVE_PROTOCOL: &str = "vx-live";
const FRAME_HEADER: usize = 4;
/// Faster than real time when catching up on a backlog (after a drop or daemon restart).
const BACKLOG_FRAME_GAP: Duration = Duration::from_millis(25);
const IDLE_CLOSE_AFTER: Duration = Duration::from_secs(10);
/// After Stop, with every frame on disk, how long an unreachable Deepgram may hold up saving the meeting.
/// Past this the meeting is saved and queued for batch transcription (which retries by itself).
const STOP_OFFLINE_GIVE_UP: Duration = Duration::from_secs(30);
/// An open meeting session that gets no audio from any client for this long is finished with what is on
/// disk: the browser crashed or was closed and nobody came back, and the meeting still gets its
/// recording and transcript. A full disk does not count (the extension keeps sending), nor does
/// a daemon restart (the clock starts again when the session is reopened).
const ABANDONED_AFTER: Duration = Duration::from_secs(300);

/// [`ABANDONED_AFTER`], or `VXSCRIBE_LIVE_ABANDON_SECS` (tests use a few seconds).
fn abandoned_after() -> Duration {
    std::env::var("VXSCRIBE_LIVE_ABANDON_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(ABANDONED_AFTER)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveStatus {
    Open,
    Finalizing,
    Finalized,
}

/// `meta.json` of a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveMeta {
    pub id: Uuid,
    pub mode: LiveMode,
    pub title: String,
    pub source_url: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub status: LiveStatus,
    pub meeting_id: Option<Uuid>,
    /// Frames sent to a Deepgram connection that then closed cleanly (all of it is final).
    #[serde(default)]
    pub flushed_frames: u64,
    /// Why live transcription is not running (missing or refused key), when it is not.
    #[serde(default)]
    pub transcription_problem: Option<String>,
}

pub fn frame_bytes(mode: LiveMode) -> usize {
    SAMPLES_PER_FRAME * usize::from(mode.channels()) * 2
}

fn frame_to_sec(frame: u64) -> f64 {
    frame as f64 * f64::from(FRAME_MS) / 1000.0
}

fn sec_to_frame(sec: f64) -> u64 {
    (sec.max(0.0) * 1000.0 / f64::from(FRAME_MS)).floor() as u64
}

struct AudioFile {
    file: tokio::fs::File,
    frames: u64,
    synced: u64,
}

/// What happened to one frame the extension sent.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameOutcome {
    Written,
    /// Already on disk (a replay after a reconnect).
    Duplicate,
    /// A frame is missing before this one: the client must resend from `expected`.
    Gap {
        expected: u64,
    },
}

pub struct LiveSession {
    pub id: Uuid,
    pub dir: PathBuf,
    pub mode: LiveMode,
    meta: Mutex<LiveMeta>,
    audio: tokio::sync::Mutex<AudioFile>,
    /// Frames written (readable by the worker).
    frames_tx: watch::Sender<u64>,
    /// Total frames the client promised when it pressed Stop.
    stop_tx: watch::Sender<Option<u64>>,
    stitcher: Mutex<Stitcher>,
    events: broadcast::Sender<String>,
    worker_started: AtomicBool,
    attached: AtomicUsize,
    attach_gen: watch::Sender<u64>,
    /// When a client last sent audio (or the session was opened or reopened).
    last_audio: Mutex<tokio::time::Instant>,
}

impl LiveSession {
    fn touch(&self) {
        if let Ok(mut t) = self.last_audio.lock() {
            *t = tokio::time::Instant::now();
        }
    }

    fn silent_for(&self) -> Duration {
        self.last_audio
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or_default()
    }

    fn meta(&self) -> LiveMeta {
        self.meta
            .lock()
            .map(|m| m.clone())
            .unwrap_or_else(|p| p.into_inner().clone())
    }

    fn update_meta(&self, f: impl FnOnce(&mut LiveMeta)) -> VxResult<()> {
        let snapshot = {
            let mut meta = self
                .meta
                .lock()
                .map_err(|_| VxError::Config("live meta lock".into()))?;
            f(&mut meta);
            meta.clone()
        };
        write_meta(&self.dir, &snapshot)
    }

    pub fn frames(&self) -> u64 {
        *self.frames_tx.borrow()
    }

    fn emit(&self, value: serde_json::Value) {
        let _ = self.events.send(value.to_string());
    }

    fn pieces(&self) -> Vec<LivePiece> {
        self.stitcher
            .lock()
            .map(|s| s.pieces().to_vec())
            .unwrap_or_default()
    }

    /// Append frame `seq` if it is the next one. Not synced yet: see [`Self::sync`].
    pub async fn write_frame(&self, seq: u64, pcm: &[u8]) -> VxResult<FrameOutcome> {
        if pcm.len() != frame_bytes(self.mode) {
            return Err(VxError::InvalidInput(format!(
                "frame {seq} has {} bytes; expected {}",
                pcm.len(),
                frame_bytes(self.mode)
            )));
        }
        let mut audio = self.audio.lock().await;
        if seq < audio.frames {
            return Ok(FrameOutcome::Duplicate);
        }
        if seq > audio.frames {
            return Ok(FrameOutcome::Gap {
                expected: audio.frames,
            });
        }
        // tokio hands writes to a background task; flush so the worker can read the frame now.
        let written = match audio.file.write_all(pcm).await {
            Ok(()) => audio.file.flush().await,
            Err(err) => Err(err),
        };
        if let Err(err) = written {
            // A full disk can leave part of the frame in the file. Cut it back to the last whole frame, or
            // every later frame would land off its boundary and the saved audio would be garbled from here on.
            let keep = audio.frames * pcm.len() as u64;
            let cut = async {
                audio.file.set_len(keep).await?;
                audio.file.seek(SeekFrom::Start(keep)).await
            };
            if let Err(cut_err) = cut.await {
                tracing::error!(session = %self.id, error = %cut_err, "could not cut a torn frame off the live audio file");
            }
            return Err(err.into());
        }
        audio.frames += 1;
        self.frames_tx.send_replace(audio.frames);
        Ok(FrameOutcome::Written)
    }

    /// Flush written frames to disk; returns how many frames are durable.
    pub async fn sync(&self) -> VxResult<u64> {
        let mut audio = self.audio.lock().await;
        if audio.synced < audio.frames {
            audio.file.flush().await?;
            audio.file.sync_data().await?;
            audio.synced = audio.frames;
        }
        Ok(audio.synced)
    }

    pub fn request_stop(&self, total_frames: u64) {
        self.stop_tx.send_replace(Some(total_frames));
    }
}

fn write_meta(dir: &Path, meta: &LiveMeta) -> VxResult<()> {
    let tmp = dir.join("meta.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
    std::fs::rename(&tmp, dir.join("meta.json"))?;
    Ok(())
}

fn read_finals(dir: &Path) -> Vec<CommittedResult> {
    std::fs::read_to_string(dir.join("finals.jsonl"))
        .unwrap_or_default()
        .lines()
        // A crash can tear the last line; everything before it is intact.
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[derive(Debug, Deserialize)]
pub struct Hello {
    pub session_id: Uuid,
    pub mode: LiveMode,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    pub sample_rate: u32,
    pub frame_ms: u32,
}

/// All live sessions, by id; their files live under `<data>/live/`.
pub struct LiveHub {
    root: PathBuf,
    sessions: Mutex<HashMap<Uuid, Arc<LiveSession>>>,
}

impl LiveHub {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("live"),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn cached(&self, id: Uuid) -> Option<Arc<LiveSession>> {
        self.sessions.lock().ok()?.get(&id).cloned()
    }

    /// The session `id`, from memory or from its folder.
    pub async fn get(&self, id: Uuid) -> VxResult<Option<Arc<LiveSession>>> {
        if let Some(s) = self.cached(id) {
            return Ok(Some(s));
        }
        let dir = self.root.join(id.to_string());
        let Ok(raw) = std::fs::read(dir.join("meta.json")) else {
            return Ok(None);
        };
        let meta: LiveMeta = serde_json::from_slice(&raw)?;
        Ok(Some(self.insert(load_session(dir, meta).await?)))
    }

    fn insert(&self, session: LiveSession) -> Arc<LiveSession> {
        let mut map = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        map.entry(session.id)
            .or_insert_with(|| Arc::new(session))
            .clone()
    }

    /// Start a session or pick an existing one up again (same id).
    pub async fn open(&self, hello: &Hello) -> VxResult<Arc<LiveSession>> {
        if hello.sample_rate != LIVE_SAMPLE_RATE || hello.frame_ms != FRAME_MS {
            return Err(VxError::InvalidInput(format!(
                "live audio must be {LIVE_SAMPLE_RATE} Hz in {FRAME_MS} ms frames"
            )));
        }
        if let Some(existing) = self.get(hello.session_id).await? {
            if existing.mode != hello.mode {
                return Err(VxError::InvalidInput(
                    "this session was started in another mode".into(),
                ));
            }
            return Ok(existing);
        }
        let dir = self.root.join(hello.session_id.to_string());
        std::fs::create_dir_all(&dir)?;
        let title = hello
            .title
            .as_deref()
            .map(|t| {
                t.chars()
                    .filter(|c| !c.is_control())
                    .take(120)
                    .collect::<String>()
            })
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| match hello.mode {
                LiveMode::Meeting => "Browser meeting".to_owned(),
                LiveMode::Dictation => "Dictation".to_owned(),
                LiveMode::Think => "Think out loud".to_owned(),
            });
        let meta = LiveMeta {
            id: hello.session_id,
            mode: hello.mode,
            title,
            source_url: hello.url.as_deref().map(|u| u.chars().take(500).collect()),
            started_at: hello.started_at.unwrap_or_else(Utc::now),
            ended_at: None,
            status: LiveStatus::Open,
            meeting_id: None,
            flushed_frames: 0,
            transcription_problem: None,
        };
        write_meta(&dir, &meta)?;
        Ok(self.insert(load_session(dir, meta).await?))
    }

    /// Every session folder's metadata, newest first.
    pub fn list(&self) -> Vec<LiveMeta> {
        let mut metas: Vec<LiveMeta> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| std::fs::read(e.path().join("meta.json")).ok())
            .filter_map(|raw| serde_json::from_slice(&raw).ok())
            .collect();
        metas.sort_by_key(|m| std::cmp::Reverse(m.started_at));
        metas
    }
}

async fn load_session(dir: PathBuf, meta: LiveMeta) -> VxResult<LiveSession> {
    let bytes = frame_bytes(meta.mode) as u64;
    let path = dir.join("audio.pcm");
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .await?;
    let len = file.metadata().await?.len();
    let frames = len / bytes;
    if len % bytes != 0 {
        // A torn last frame (crash mid-write): the client still has it and resends it.
        file.set_len(frames * bytes).await?;
    }
    let mut file = file;
    file.seek(SeekFrom::End(0)).await?;
    let stitcher = Stitcher::restore(meta.mode.channels(), read_finals(&dir));
    Ok(LiveSession {
        id: meta.id,
        mode: meta.mode,
        dir,
        meta: Mutex::new(meta),
        audio: tokio::sync::Mutex::new(AudioFile {
            file,
            frames,
            synced: frames,
        }),
        frames_tx: watch::channel(frames).0,
        stop_tx: watch::channel(None).0,
        stitcher: Mutex::new(stitcher),
        events: broadcast::channel(512).0,
        worker_started: AtomicBool::new(false),
        attached: AtomicUsize::new(0),
        attach_gen: watch::channel(0).0,
        last_audio: Mutex::new(tokio::time::Instant::now()),
    })
}

/// Daemon start: sessions left open keep transcribing what is on disk and wait for the extension
/// to send the rest; one that was finalizing finishes now.
pub async fn recover(state: &Arc<AppState>) -> usize {
    let mut resumed = 0;
    for meta in state.live.list() {
        if meta.status == LiveStatus::Finalized {
            continue;
        }
        match state.live.get(meta.id).await {
            Ok(Some(session)) => {
                if meta.status == LiveStatus::Finalizing {
                    session.request_stop(session.frames());
                }
                ensure_worker(state, &session);
                resumed += 1;
            }
            Ok(None) => {}
            Err(err) => {
                tracing::error!(error = %err, session = %meta.id, "cannot reopen live session")
            }
        }
    }
    resumed
}

fn ensure_worker(state: &Arc<AppState>, session: &Arc<LiveSession>) {
    if session.worker_started.swap(true, Ordering::SeqCst) {
        return;
    }
    // Meetings and think-out-loud sessions: dictation belongs to the dictation path and keeps
    // its own lifetime.
    if session.mode != LiveMode::Dictation {
        tokio::spawn(finish_if_abandoned(session.clone(), abandoned_after()));
    }
    let (state, session) = (state.clone(), session.clone());
    tokio::spawn(async move {
        let transcribed = run_worker(&state, &session).await;
        if let Err(err) = finalize(&state, &session, transcribed).await {
            tracing::error!(error = %err, session = %session.id, "finalizing live session failed; its audio is kept");
            session.emit(json!({"type": "error", "message": format!("Saving the recording failed: {err}. The audio is kept in {}.", session.dir.display())}));
            session.worker_started.store(false, Ordering::SeqCst);
        }
    });
}

/// Stop a session no client has sent audio to for `limit`; the worker then saves it as a meeting.
async fn finish_if_abandoned(s: Arc<LiveSession>, limit: Duration) {
    let every = (limit / 4).clamp(Duration::from_millis(250), Duration::from_secs(15));
    loop {
        tokio::time::sleep(every).await;
        if s.meta().status != LiveStatus::Open || s.stop_tx.borrow().is_some() {
            return;
        }
        if s.silent_for() < limit {
            continue;
        }
        let frames = s.frames();
        tracing::warn!(session = %s.id, frames, silent_sec = s.silent_for().as_secs(), "no audio from the extension; saving the session with what is on disk");
        let _ = s.update_meta(|m| {
            // It ended when the audio did, not when this noticed.
            let recorded = chrono::Duration::milliseconds((frames * u64::from(FRAME_MS)) as i64);
            m.ended_at.get_or_insert(m.started_at + recorded);
        });
        s.emit(json!({"type": "status", "abandoned": true, "message": "No audio arrived from the browser for a while; the recording so far is being saved."}));
        s.request_stop(frames);
        return;
    }
}

fn deepgram_key(state: &AppState) -> Option<String> {
    SecretStore::load(&state.paths)
        .ok()
        .or_else(|| state.secrets.read().ok().map(|s| s.clone()))
        .unwrap_or_default()
        .resolve_provider_key(ProviderVendor::Deepgram)
        .map(|(key, _)| key)
}

/// Exponential backoff with full jitter, capped.
struct Backoff {
    attempt: u32,
}

impl Backoff {
    fn next(&mut self) -> Duration {
        let cap_ms = (500u64 << self.attempt.min(6)).min(30_000);
        self.attempt += 1;
        let jitter = rand::random::<f64>() * 0.5 + 0.5;
        Duration::from_millis((cap_ms as f64 * jitter) as u64)
    }
}

enum ConnectionEnd {
    /// CloseStream answered: every frame sent so far is final.
    Flushed {
        through: u64,
    },
    Dropped(String),
}

/// Streams the session's audio to Deepgram until the client's Stop has been fully transcribed.
/// Returns false when live transcription could not finish (no key, key refused).
async fn run_worker(state: &Arc<AppState>, s: &Arc<LiveSession>) -> bool {
    let mut frames_rx = s.frames_tx.subscribe();
    let mut stop_rx = s.stop_tx.subscribe();
    let mut backoff = Backoff { attempt: 0 };
    // Set at the first failed connection after Stop with all audio in; cleared by any finished stream.
    let mut offline_after_stop: Option<tokio::time::Instant> = None;
    loop {
        let frames = *frames_rx.borrow_and_update();
        let stop = *stop_rx.borrow_and_update();
        let flushed = s.meta().flushed_frames;
        let resume = s
            .stitcher
            .lock()
            .map(|st| sec_to_frame(st.resume_point()))
            .unwrap_or(0);
        let start = resume.max(flushed).min(frames);
        if let Some(total) = stop
            && frames >= total
            && flushed >= total
        {
            return true;
        }
        let pending = start < frames || stop.is_some_and(|total| frames >= total);
        if !pending {
            tokio::select! {
                _ = frames_rx.changed() => {}
                _ = stop_rx.changed() => {}
            }
            continue;
        }
        let Some(key) = deepgram_key(state) else {
            let why = "No Deepgram API key is set (Settings › Providers, or DEEPGRAM_API_KEY). Audio is being saved and will be transcribed once a key is added.";
            s.emit(json!({"type": "status", "deepgram": "error", "message": why}));
            let _ = s.update_meta(|m| m.transcription_problem = Some(why.to_owned()));
            if stop.is_some_and(|total| frames >= total) {
                return false;
            }
            tokio::select! {
                _ = stop_rx.changed() => {}
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
            continue;
        };
        match stream_once(s, &key, start, &mut frames_rx, &mut stop_rx).await {
            Ok(ConnectionEnd::Flushed { through }) => {
                backoff = Backoff { attempt: 0 };
                offline_after_stop = None;
                let _ = s.update_meta(|m| {
                    m.flushed_frames = m.flushed_frames.max(through);
                    m.transcription_problem = None;
                });
                s.emit(json!({"type": "status", "deepgram": "idle"}));
            }
            Ok(ConnectionEnd::Dropped(why)) | Err(StreamError::Retry(why)) => {
                if stop.is_some_and(|total| frames >= total) {
                    let since = *offline_after_stop.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= STOP_OFFLINE_GIVE_UP {
                        // Without this a Stop while offline never saved the meeting: no FLAC, no library
                        // entry, the extension waiting on "saving" until the network came back.
                        let why = format!(
                            "Deepgram could not be reached for {} s after Stop ({why}). The recording is saved and queued for transcription, which retries by itself.",
                            STOP_OFFLINE_GIVE_UP.as_secs()
                        );
                        tracing::warn!(session = %s.id, %why, "saving the live session without its live transcript");
                        s.emit(json!({"type": "status", "deepgram": "error", "message": why}));
                        let _ = s.update_meta(|m| m.transcription_problem = Some(why.clone()));
                        return false;
                    }
                }
                let mut wait = backoff.next();
                if offline_after_stop.is_some() {
                    wait = wait.min(Duration::from_secs(5)); // someone is waiting on the save
                }
                tracing::warn!(session = %s.id, %why, wait_ms = wait.as_millis() as u64, "Deepgram stream dropped; reconnecting");
                s.emit(json!({"type": "status", "deepgram": "reconnecting", "message": why, "retry_ms": wait.as_millis() as u64}));
                tokio::time::sleep(wait).await;
            }
            Err(StreamError::Refused(why)) => {
                tracing::error!(session = %s.id, %why, "Deepgram refused the live stream");
                s.emit(json!({"type": "status", "deepgram": "error", "message": why}));
                let _ = s.update_meta(|m| m.transcription_problem = Some(why.clone()));
                if stop.is_some_and(|total| frames >= total) {
                    return false;
                }
                tokio::select! {
                    _ = stop_rx.changed() => {}
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                }
            }
        }
    }
}

enum StreamError {
    Retry(String),
    Refused(String),
}

fn read_frame(file: &mut std::fs::File, frame: u64, bytes: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; bytes];
    file.seek(SeekFrom::Start(frame * bytes as u64))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// One Deepgram connection starting at frame `start`.
async fn stream_once(
    s: &Arc<LiveSession>,
    key: &str,
    start: u64,
    frames_rx: &mut watch::Receiver<u64>,
    stop_rx: &mut watch::Receiver<Option<u64>>,
) -> Result<ConnectionEnd, StreamError> {
    use tungstenite::client::IntoClientRequest;
    let url = deepgram_live_url(&LiveQuery {
        model: LIVE_MODEL,
        language: "en",
        channels: s.mode.channels(),
        sample_rate: LIVE_SAMPLE_RATE,
        keyterms: &[],
        no_delay: s.mode == LiveMode::Dictation,
    });
    let mut request = url
        .into_client_request()
        .map_err(|_| StreamError::Refused("invalid Deepgram URL".into()))?;
    let auth = tungstenite::http::HeaderValue::from_str(&format!("Token {key}")).map_err(|_| {
        StreamError::Refused("the Deepgram key has characters a header cannot carry".into())
    })?;
    request.headers_mut().insert(header::AUTHORIZATION, auth);
    let connect = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(request),
    );
    let (ws, _) = match connect.await {
        Err(_) => {
            return Err(StreamError::Retry(
                "connecting to Deepgram timed out".into(),
            ));
        }
        Ok(Err(tungstenite::Error::Http(resp))) => {
            let status = resp.status();
            return Err(if status.as_u16() == 401 || status.as_u16() == 403 {
                StreamError::Refused(format!("Deepgram refused the API key (HTTP {status})"))
            } else if status.as_u16() == 400 {
                StreamError::Refused(format!(
                    "Deepgram rejected the stream settings (HTTP {status})"
                ))
            } else {
                StreamError::Retry(format!("Deepgram answered HTTP {status}"))
            });
        }
        Ok(Err(err)) => return Err(StreamError::Retry(format!("cannot reach Deepgram: {err}"))),
        Ok(Ok(pair)) => pair,
    };
    let (mut sink, mut stream) = ws.split();
    s.stitcher
        .lock()
        .map_err(|_| StreamError::Retry("stitcher lock".into()))?
        .begin_connection(frame_to_sec(start));
    s.emit(json!({"type": "status", "deepgram": "connected", "from_sec": frame_to_sec(start)}));
    tracing::info!(session = %s.id, start_frame = start, "Deepgram live stream connected");

    let bytes = frame_bytes(s.mode);
    let mut reader = std::fs::File::open(s.dir.join("audio.pcm"))
        .map_err(|e| StreamError::Retry(format!("cannot read the session audio: {e}")))?;
    let mut finals = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(s.dir.join("finals.jsonl"))
        .map_err(|e| StreamError::Retry(format!("cannot write transcript: {e}")))?;
    let mut pos = start;
    let mut closing: Option<u64> = None;
    let mut last_sent = tokio::time::Instant::now();
    let mut idle_since: Option<tokio::time::Instant> = None;
    let mut keepalive = tokio::time::interval(Duration::from_secs(3));
    let close_deadline = tokio::time::sleep(Duration::from_secs(3600));
    tokio::pin!(close_deadline);

    loop {
        let frames = *frames_rx.borrow_and_update();
        let stop = *stop_rx.borrow_and_update();
        if closing.is_none() {
            let finished = stop.is_some_and(|total| pos >= total && frames >= total);
            let caught_up = pos >= frames;
            if caught_up && s.attached.load(Ordering::SeqCst) == 0 {
                idle_since.get_or_insert_with(tokio::time::Instant::now);
            } else {
                idle_since = None;
            }
            let idle = idle_since.is_some_and(|t| t.elapsed() >= IDLE_CLOSE_AFTER);
            if finished || idle {
                sink.send(tungstenite::Message::Text(
                    r#"{"type":"CloseStream"}"#.into(),
                ))
                .await
                .map_err(|e| StreamError::Retry(format!("send failed: {e}")))?;
                closing = Some(pos);
                close_deadline
                    .as_mut()
                    .reset(tokio::time::Instant::now() + Duration::from_secs(20));
            }
        }
        let can_send = closing.is_none() && pos < frames;
        let gap = if frames.saturating_sub(pos) > 5 {
            BACKLOG_FRAME_GAP
        } else {
            Duration::ZERO
        };
        tokio::select! {
            biased;
            msg = stream.next() => match msg {
                Some(Ok(tungstenite::Message::Text(text))) => handle_deepgram_text(s, &mut finals, text.as_str()),
                Some(Ok(tungstenite::Message::Close(frame))) => {
                    return Ok(match closing {
                        Some(through) => ConnectionEnd::Flushed { through },
                        None => ConnectionEnd::Dropped(format!("Deepgram closed the stream: {}", frame.map(|f| f.reason.as_str().to_owned()).unwrap_or_default())),
                    });
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => return Ok(ConnectionEnd::Dropped(format!("stream error: {err}"))),
                None => {
                    return Ok(match closing {
                        Some(through) => ConnectionEnd::Flushed { through },
                        None => ConnectionEnd::Dropped("Deepgram stream ended".into()),
                    });
                }
            },
            _ = tokio::time::sleep(gap), if can_send => {
                let frame = read_frame(&mut reader, pos, bytes)
                    .map_err(|e| StreamError::Retry(format!("cannot read frame {pos}: {e}")))?;
                if let Err(err) = sink.send(tungstenite::Message::Binary(frame.into())).await {
                    return Ok(ConnectionEnd::Dropped(format!("send failed: {err}")));
                }
                pos += 1;
                last_sent = tokio::time::Instant::now();
            }
            _ = frames_rx.changed(), if closing.is_none() && !can_send => {}
            _ = stop_rx.changed(), if closing.is_none() => {}
            _ = keepalive.tick(), if closing.is_none() => {
                if last_sent.elapsed() >= Duration::from_secs(3)
                    && sink.send(tungstenite::Message::Text(r#"{"type":"KeepAlive"}"#.into())).await.is_err()
                {
                    return Ok(ConnectionEnd::Dropped("keepalive failed".into()));
                }
            }
            _ = &mut close_deadline, if closing.is_some() => {
                return Ok(ConnectionEnd::Dropped("Deepgram did not finish after CloseStream".into()));
            }
        }
    }
}

fn piece_json(mode: LiveMode, p: &LivePiece) -> serde_json::Value {
    let label = match (mode, p.channel, p.speaker) {
        (LiveMode::Meeting, 0, _) => "Me".to_owned(),
        (LiveMode::Meeting, _, Some(n)) => format!("Remote {}", n + 1),
        (LiveMode::Meeting, _, None) => "Remote".to_owned(),
        (LiveMode::Dictation, _, n) => format!("Speaker {}", n.unwrap_or(0) + 1),
        // One person thinking aloud: diarization splitting the voice is not a second speaker.
        (LiveMode::Think, _, _) => "Me".to_owned(),
    };
    json!({"channel": p.channel, "speaker": p.speaker, "label": label, "start": p.start, "end": p.end, "text": p.text})
}

fn handle_deepgram_text(s: &LiveSession, finals: &mut std::fs::File, text: &str) {
    use std::io::Write;
    let event = match parse_live_message(text) {
        Ok(e) => e,
        Err(err) => {
            tracing::warn!(error = %err, "unreadable Deepgram message");
            return;
        }
    };
    match event {
        LiveEvent::Results(result) => {
            let stitched = s.stitcher.lock().ok().and_then(|mut st| st.apply(&result));
            match stitched {
                Some(Stitched::Final(committed)) => {
                    if let Ok(line) = serde_json::to_string(&committed) {
                        let _ = writeln!(finals, "{line}");
                    }
                    let pieces: Vec<_> = committed
                        .pieces
                        .iter()
                        .map(|p| piece_json(s.mode, p))
                        .collect();
                    s.emit(json!({"type": "transcript", "final": true, "channel": committed.channel, "committed_until": committed.committed_until, "pieces": pieces}));
                }
                Some(Stitched::Interim { channel, pieces }) => {
                    let pieces: Vec<_> = pieces.iter().map(|p| piece_json(s.mode, p)).collect();
                    s.emit(json!({"type": "transcript", "final": false, "channel": channel, "pieces": pieces}));
                }
                None => {}
            }
        }
        LiveEvent::SpeechStarted { channel, timestamp } => {
            s.emit(json!({"type": "vad", "event": "speech_started", "channel": channel, "t": timestamp}));
        }
        LiveEvent::UtteranceEnd {
            channel,
            last_word_end,
        } => {
            s.emit(json!({"type": "vad", "event": "utterance_end", "channel": channel, "t": last_word_end}));
        }
        LiveEvent::Error { description } => {
            tracing::warn!(session = %s.id, %description, "Deepgram reported an error");
            s.emit(json!({"type": "status", "deepgram": "error", "message": description}));
        }
        LiveEvent::Metadata { .. } | LiveEvent::Other(_) => {}
    }
}

/// The session's transcript so far, with mic bleed removed in a meeting.
fn transcript_of(state: &AppState, s: &LiveSession) -> vx_core::Transcript {
    let duration = frame_to_sec(s.frames());
    let mut transcript = s
        .stitcher
        .lock()
        .map(|st| st.to_transcript(s.mode, duration))
        .unwrap_or_else(|p| p.into_inner().to_transcript(s.mode, duration));
    if s.mode == LiveMode::Meeting {
        let (window, jaccard) = state
            .config
            .read()
            .map(|c| (c.bleed_window_sec, c.bleed_jaccard))
            .unwrap_or((1.5, 0.6));
        vx_core::dedupe_mic_bleed(&mut transcript, window, jaccard);
        transcript.full_text = transcript
            .segments
            .iter()
            .map(|seg| seg.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
    }
    transcript
}

/// Encode the PCM to FLAC in the recordings folder and verify it decodes to the last frame.
fn encode_flac(pcm: &Path, out: &Path, mode: LiveMode) -> VxResult<u64> {
    let channels = u16::from(mode.channels());
    let mut encoder =
        vx_audio::create_audio_encoder(out, AudioFormat::Flac, LIVE_SAMPLE_RATE, channels)?;
    let mut file = std::fs::File::open(pcm)?;
    let mut buf = vec![0u8; frame_bytes(mode) * 50];
    let mut samples_per_channel = 0u64;
    loop {
        let mut filled = 0;
        while filled < buf.len() {
            let n = file.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        let usable = filled - filled % (usize::from(channels) * 2);
        if usable == 0 {
            break;
        }
        let samples: Vec<i16> = buf[..usable]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        samples_per_channel += (samples.len() / usize::from(channels)) as u64;
        encoder.write_interleaved_i16(&samples)?;
        if filled < buf.len() {
            break;
        }
    }
    encoder.finish()?;
    vx_audio::verify_encoded_file(
        out,
        AudioFormat::Flac,
        Some(channels),
        Some(samples_per_channel),
    )?;
    Ok(samples_per_channel)
}

/// The meeting `source` a session of this mode is saved with (its type in the library).
fn source_of(mode: LiveMode) -> &'static str {
    match mode {
        LiveMode::Meeting => "chrome-extension:meeting",
        LiveMode::Dictation => "chrome-extension:dictation",
        LiveMode::Think => vx_providers::transcript_doc::SOURCE_EXTENSION_THINK,
    }
}

fn layout_of(mode: LiveMode) -> ChannelLayout {
    match mode {
        LiveMode::Meeting => ChannelLayout::StereoMicLeftMonitorRight,
        LiveMode::Dictation | LiveMode::Think => ChannelLayout::MonoExternal,
    }
}

/// Turn the finished session into a meeting: FLAC in the recordings folder, transcript saved,
/// notes (and Drive) queued; or, if live transcription did not finish, batch transcription queued.
async fn finalize(state: &Arc<AppState>, s: &Arc<LiveSession>, transcribed: bool) -> VxResult<()> {
    s.sync().await?;
    s.update_meta(|m| {
        m.status = LiveStatus::Finalizing;
        m.ended_at.get_or_insert_with(Utc::now);
    })?;
    let meta = s.meta();
    let meeting_id = meta.id;
    let frames = s.frames();
    let audio_path = state
        .paths
        .recordings_dir
        .join(format!("{meeting_id}.flac"));
    if frames > 0 {
        std::fs::create_dir_all(&state.paths.recordings_dir)?;
        let (pcm, out, mode) = (s.dir.join("audio.pcm"), audio_path.clone(), s.mode);
        tokio::task::spawn_blocking(move || encode_flac(&pcm, &out, mode))
            .await
            .map_err(|e| VxError::Encode(format!("encoder task failed: {e}")))??;
    }

    let transcript = transcript_of(state, s);

    let profile = state
        .config
        .read()
        .map(|c| c.default_profile)
        .map_err(|_| VxError::Config("config lock poisoned".into()))?;
    let source = source_of(s.mode);
    let mut meeting = crate::recording::new_meeting(
        meeting_id,
        meta.title.clone(),
        source.into(),
        profile,
        meta.started_at,
    );
    meeting.ended_at = meta.ended_at;
    meeting.duration_ms = Some(frames * u64::from(FRAME_MS));
    meeting.updated_at = Utc::now();
    if frames > 0 {
        meeting.audio_path = Some(audio_path);
        meeting.audio_format = Some(AudioFormat::Flac);
    }
    for format in [TranscriptFormat::Text, TranscriptFormat::Markdown] {
        std::fs::write(
            s.dir.join(format!("transcript.{}", format.extension())),
            crate::transcript_export::document(state, &meeting, &transcript, format),
        )?;
    }
    std::fs::write(
        s.dir.join("transcript.json"),
        serde_json::to_vec_pretty(&transcript)?,
    )?;
    if state.db.get_meeting(meeting_id)?.is_none() {
        if frames == 0 {
            meeting.status = MeetingStatus::NoSpeech;
            meeting.error_message = Some("Nothing was recorded.".into());
            state.db.upsert_meeting(&meeting)?;
        } else if transcribed && s.mode != LiveMode::Dictation {
            // The live transcript is kept and shown right away, then replaced by Deepgram's
            // prerecorded transcription of the whole FLAC (one diarization over the whole
            // session, so speaker labels stay the same across reconnects; smart_format and
            // paragraphs over a long think-out-loud session). If that fails, the session goes on
            // with the live transcript.
            meeting.transcript_json = Some(serde_json::to_string_pretty(&transcript)?);
            meeting.status = MeetingStatus::Captured;
            state.db.upsert_meeting(&meeting)?;
            let payload = json!({
                "layout": layout_of(s.mode),
                "refine_existing": true,
            });
            crate::pipeline::enqueue(
                &state.db,
                meeting_id,
                JobKind::Transcribe,
                payload.to_string(),
            )?;
        } else if transcribed {
            meeting.transcript_json = Some(serde_json::to_string_pretty(&transcript)?);
            meeting.status = MeetingStatus::Summarizing;
            state.db.upsert_meeting(&meeting)?;
            crate::pipeline::enqueue(
                &state.db,
                meeting_id,
                JobKind::Summarize,
                r#"{"calendar_event":null}"#.into(),
            )?;
        } else {
            meeting.status = MeetingStatus::Captured;
            state.db.upsert_meeting(&meeting)?;
            crate::recording::enqueue_transcribe(&state.db, meeting_id, layout_of(s.mode))?;
        }
    }
    s.update_meta(|m| {
        m.status = LiveStatus::Finalized;
        m.meeting_id = Some(meeting_id);
    })?;
    // The FLAC is verified and the meeting saved: the staged PCM is no longer the only copy.
    if frames > 0 {
        let _ = std::fs::remove_file(s.dir.join("audio.pcm"));
    }
    tracing::info!(session = %s.id, frames, transcribed, "live session saved as a meeting");
    s.emit(json!({"type": "finalized", "session_id": s.id, "meeting_id": meeting_id, "transcribed": transcribed}));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// HTTP / WebSocket

pub async fn live_ws_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(err) = require_local_owner(&caller) {
        return err.into_response();
    }
    ws.protocols([LIVE_PROTOCOL])
        .max_message_size(1 << 20)
        .on_upgrade(move |socket| serve_extension(state, socket))
}

async fn send_json(socket: &mut WebSocket, value: serde_json::Value) -> bool {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .is_ok()
}

async fn serve_extension(state: Arc<AppState>, mut socket: WebSocket) {
    let hello = match tokio::time::timeout(Duration::from_secs(10), socket.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str::<Hello>(text.as_str()),
        _ => {
            let _ = send_json(
                &mut socket,
                json!({"type": "error", "fatal": true, "message": "expected a hello message"}),
            )
            .await;
            return;
        }
    };
    let hello = match hello {
        Ok(h) => h,
        Err(err) => {
            let _ = send_json(
                &mut socket,
                json!({"type": "error", "fatal": true, "message": format!("bad hello: {err}")}),
            )
            .await;
            return;
        }
    };
    let session = match state.live.open(&hello).await {
        Ok(s) => s,
        Err(err) => {
            // A disk error (full disk) passes: the extension keeps the audio and tries again. A refusal does not.
            let fatal = !matches!(err, VxError::Io(_));
            let _ = send_json(
                &mut socket,
                json!({"type": "error", "fatal": fatal, "message": err.to_string()}),
            )
            .await;
            return;
        }
    };
    let meta = session.meta();
    let mut events = session.events.subscribe();
    let pieces: Vec<_> = session
        .pieces()
        .iter()
        .map(|p| piece_json(session.mode, p))
        .collect();
    // Only frames that are on disk count as held: the extension deletes its own copy of everything below.
    let held = match session.sync().await {
        Ok(held) => held,
        Err(err) => {
            let _ = send_json(&mut socket, json!({"type": "error", "fatal": false, "message": format!("cannot save audio: {err}; the extension keeps it and retries")})).await;
            return;
        }
    };
    let ready = json!({
        "type": "ready", "session_id": session.id, "next_seq": held,
        "status": meta.status, "meeting_id": meta.meeting_id, "finals": pieces,
        "transcription_problem": meta.transcription_problem,
        "key_configured": deepgram_key(&state).is_some(),
    });
    if !send_json(&mut socket, ready).await || meta.status == LiveStatus::Finalized {
        return;
    }
    // A newer connection for the same session (the extension reloaded) replaces this one.
    session.attach_gen.send_modify(|g| *g += 1);
    let generation = *session.attach_gen.borrow();
    let mut gen_rx = session.attach_gen.subscribe();
    session.attached.fetch_add(1, Ordering::SeqCst);
    ensure_worker(&state, &session);

    let mut acked = held;
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Binary(data))) => {
                    if data.len() < FRAME_HEADER {
                        continue;
                    }
                    session.touch();
                    let seq = u64::from(u32::from_le_bytes([data[0], data[1], data[2], data[3]]));
                    match session.write_frame(seq, &data[FRAME_HEADER..]).await {
                        Ok(FrameOutcome::Written | FrameOutcome::Duplicate) => {}
                        Ok(FrameOutcome::Gap { expected }) => {
                            if !send_json(&mut socket, json!({"type": "resend", "from": expected})).await { break; }
                        }
                        Err(err) => {
                            // Not fatal on a disk error: closing makes the extension reconnect with backoff and
                            // resend from what is on disk, so a full disk that is cleared loses nothing.
                            let fatal = !matches!(err, VxError::Io(_));
                            let message = if fatal { err.to_string() } else { format!("cannot save audio: {err}; the extension keeps it and retries") };
                            tracing::warn!(session = %session.id, %message, "live frame not saved");
                            let _ = send_json(&mut socket, json!({"type": "error", "fatal": fatal, "message": message})).await;
                            break;
                        }
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    let msg: serde_json::Value = serde_json::from_str(text.as_str()).unwrap_or_default();
                    match msg.get("type").and_then(|t| t.as_str()) {
                        Some("stop") => {
                            let total = msg.get("frames").and_then(|f| f.as_u64()).unwrap_or_else(|| session.frames());
                            session.request_stop(total);
                            let _ = session.update_meta(|m| { m.ended_at.get_or_insert_with(Utc::now); });
                        }
                        Some("ping") if !send_json(&mut socket, json!({"type": "pong"})).await => break,
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            event = events.recv() => match event {
                Ok(text) => {
                    let finalized = text.contains(r#""type":"finalized""#);
                    if socket.send(Message::Text(text.into())).await.is_err() || finalized { break; }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = tick.tick() => {
                match session.sync().await {
                    Ok(durable) if durable > acked => {
                        acked = durable;
                        if !send_json(&mut socket, json!({"type": "ack", "next_seq": durable})).await { break; }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        let fatal = !matches!(err, VxError::Io(_));
                        tracing::warn!(session = %session.id, error = %err, "live audio not synced to disk");
                        let _ = send_json(&mut socket, json!({"type": "error", "fatal": fatal, "message": format!("cannot save audio: {err}; the extension keeps it and retries")})).await;
                        break;
                    }
                }
            }
            _ = gen_rx.changed() => {
                if *gen_rx.borrow() != generation {
                    let _ = send_json(&mut socket, json!({"type": "error", "fatal": true, "message": "this session was picked up by another connection"})).await;
                    break;
                }
            }
        }
    }
    let _ = session.sync().await;
    session.attached.fetch_sub(1, Ordering::SeqCst);
}

pub async fn list_sessions_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<Json<serde_json::Value>> {
    require_local_owner(&caller)?;
    Ok(Json(
        json!({ "sessions": state.live.list().into_iter().take(100).collect::<Vec<_>>() }),
    ))
}

async fn session_or_404(state: &AppState, id: Uuid) -> ApiResult<Arc<LiveSession>> {
    state
        .live
        .get(id)
        .await?
        .ok_or_else(|| ApiError::Vx(VxError::NotFound(format!("live session {id}"))))
}

pub async fn get_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    AxPath(id): AxPath<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require_local_owner(&caller)?;
    let s = session_or_404(&state, id).await?;
    let pieces: Vec<_> = s.pieces().iter().map(|p| piece_json(s.mode, p)).collect();
    Ok(Json(
        json!({"meta": s.meta(), "frames": s.frames(), "finals": pieces}),
    ))
}

/// `?format=txt` (default) or `md`: the transcript as a download. Once the session is a saved
/// meeting, the meeting's transcript (the prerecorded one when it is done); before that, the
/// live transcript so far.
pub async fn transcript_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    AxPath(id): AxPath<Uuid>,
    Query(q): Query<crate::transcript_export::FormatQuery>,
) -> ApiResult<Response> {
    require_local_owner(&caller)?;
    let format = TranscriptFormat::parse(q.format.as_deref())?;
    let s = session_or_404(&state, id).await?;
    let meta = s.meta();
    let saved = match meta.meeting_id {
        Some(mid) => state.db.get_meeting(mid)?,
        None => None,
    };
    let body = match &saved {
        Some(meeting) => crate::transcript_export::meeting_document(&state, meeting, format)?,
        None => None,
    };
    let body = match body {
        Some(body) => body,
        None => {
            let mut draft = crate::recording::new_meeting(
                meta.id,
                meta.title.clone(),
                source_of(s.mode).into(),
                vx_core::AccountProfile::Personal,
                meta.started_at,
            );
            draft.duration_ms = Some(s.frames() * u64::from(FRAME_MS));
            crate::transcript_export::document(&state, &draft, &transcript_of(&state, &s), format)
        }
    };
    Ok(crate::transcript_export::download(
        &crate::transcript_export::file_name(&meta.title, meta.started_at, format),
        format,
        body,
    ))
}

/// Finish a session with what is on disk (the extension lost the rest, or gave up on it).
pub async fn finish_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    AxPath(id): AxPath<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require_local_owner(&caller)?;
    let s = session_or_404(&state, id).await?;
    if s.meta().status == LiveStatus::Finalized {
        return Ok(Json(
            json!({"status": "finalized", "meeting_id": s.meta().meeting_id}),
        ));
    }
    s.request_stop(s.frames());
    let _ = s.update_meta(|m| {
        m.ended_at.get_or_insert_with(Utc::now);
    });
    ensure_worker(&state, &s);
    Ok(Json(json!({"status": "finalizing", "frames": s.frames()})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(id: Uuid, mode: LiveMode) -> Hello {
        Hello {
            session_id: id,
            mode,
            title: Some("Standup\u{7}".into()),
            url: Some("https://meet.google.com/abc".into()),
            started_at: None,
            sample_rate: LIVE_SAMPLE_RATE,
            frame_ms: FRAME_MS,
        }
    }

    fn frame(mode: LiveMode, fill: u8) -> Vec<u8> {
        vec![fill; frame_bytes(mode)]
    }

    #[tokio::test]
    async fn frames_are_written_in_order_replays_are_ignored_and_gaps_are_asked_for() {
        let root = std::env::temp_dir().join(format!("vx-live-{}", Uuid::new_v4()));
        let hub = LiveHub::new(&root);
        let id = Uuid::new_v4();
        let s = hub.open(&hello(id, LiveMode::Meeting)).await.unwrap();
        assert_eq!(s.meta().title, "Standup", "control characters are dropped");
        assert_eq!(frame_bytes(LiveMode::Meeting), 6400);

        assert_eq!(
            s.write_frame(0, &frame(LiveMode::Meeting, 1))
                .await
                .unwrap(),
            FrameOutcome::Written
        );
        assert_eq!(
            s.write_frame(2, &frame(LiveMode::Meeting, 3))
                .await
                .unwrap(),
            FrameOutcome::Gap { expected: 1 }
        );
        assert_eq!(
            s.write_frame(1, &frame(LiveMode::Meeting, 2))
                .await
                .unwrap(),
            FrameOutcome::Written
        );
        assert_eq!(
            s.write_frame(0, &frame(LiveMode::Meeting, 9))
                .await
                .unwrap(),
            FrameOutcome::Duplicate
        );
        assert!(
            s.write_frame(2, &[0u8; 10]).await.is_err(),
            "wrong-size frames are refused"
        );
        assert_eq!(s.sync().await.unwrap(), 2);

        let bytes =
            std::fs::read(root.join("live").join(id.to_string()).join("audio.pcm")).unwrap();
        assert_eq!(bytes.len(), 2 * 6400);
        assert!(bytes[..6400].iter().all(|b| *b == 1) && bytes[6400..].iter().all(|b| *b == 2));

        // Opening the same id again (extension reconnect) continues where the disk is.
        let again = hub.open(&hello(id, LiveMode::Meeting)).await.unwrap();
        assert_eq!(again.frames(), 2);
        assert!(hub.open(&hello(id, LiveMode::Dictation)).await.is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_restarted_daemon_picks_up_audio_and_transcript_and_trims_a_torn_frame() {
        let root = std::env::temp_dir().join(format!("vx-live-{}", Uuid::new_v4()));
        let id = Uuid::new_v4();
        {
            let hub = LiveHub::new(&root);
            let s = hub.open(&hello(id, LiveMode::Dictation)).await.unwrap();
            for seq in 0..3 {
                s.write_frame(seq, &frame(LiveMode::Dictation, seq as u8))
                    .await
                    .unwrap();
            }
            s.sync().await.unwrap();
        }
        let dir = root.join("live").join(id.to_string());
        // Crash mid-frame, and a final saved plus a torn line.
        let mut pcm = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("audio.pcm"))
            .unwrap();
        std::io::Write::write_all(&mut pcm, &[7u8; 100]).unwrap();
        let committed = CommittedResult {
            channel: 0,
            committed_until: 0.3,
            pieces: vec![LivePiece {
                channel: 0,
                speaker: Some(0),
                start: 0.0,
                end: 0.2,
                text: "Hello.".into(),
                confidence: None,
            }],
        };
        std::fs::write(
            dir.join("finals.jsonl"),
            format!(
                "{}\n{{\"channel\":0,\"comm",
                serde_json::to_string(&committed).unwrap()
            ),
        )
        .unwrap();

        let hub = LiveHub::new(&root);
        let s = hub.get(id).await.unwrap().unwrap();
        assert_eq!(
            s.frames(),
            3,
            "the torn frame is dropped; the client resends it"
        );
        assert_eq!(
            std::fs::metadata(dir.join("audio.pcm")).unwrap().len(),
            3 * 3200
        );
        assert_eq!(s.pieces().len(), 1);
        assert_eq!(
            s.write_frame(3, &frame(LiveMode::Dictation, 3))
                .await
                .unwrap(),
            FrameOutcome::Written
        );
        assert_eq!(hub.list().len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn flac_from_staged_pcm_keeps_every_sample_of_both_channels() {
        let root = std::env::temp_dir().join(format!("vx-live-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let pcm = root.join("audio.pcm");
        // 7.3 s of stereo: more than one encoder chunk and not a whole number of chunks.
        let samples: Vec<i16> = (0..(73 * SAMPLES_PER_FRAME))
            .flat_map(|i| [(i % 3000) as i16, -((i % 2000) as i16)])
            .collect();
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        std::fs::write(&pcm, bytes).unwrap();
        let out = root.join("out.flac");
        assert_eq!(
            encode_flac(&pcm, &out, LiveMode::Meeting).unwrap(),
            (73 * SAMPLES_PER_FRAME) as u64
        );
        let (channels, frames) =
            vx_audio::verify_encoded_channels(&out, AudioFormat::Flac, None, None).unwrap();
        assert_eq!((channels, frames), (2, (73 * SAMPLES_PER_FRAME) as u64));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_session_no_client_sends_audio_to_is_stopped_with_what_is_on_disk() {
        let root = std::env::temp_dir().join(format!("vx-live-{}", Uuid::new_v4()));
        let hub = LiveHub::new(&root);
        let s = hub
            .open(&hello(Uuid::new_v4(), LiveMode::Meeting))
            .await
            .unwrap();
        for seq in 0..30 {
            s.write_frame(seq, &frame(LiveMode::Meeting, 1))
                .await
                .unwrap();
        }
        s.sync().await.unwrap();
        let watch = tokio::spawn(finish_if_abandoned(s.clone(), Duration::from_millis(1500)));
        // Audio keeps arriving: nothing happens.
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            s.touch();
        }
        assert!(
            s.stop_tx.borrow().is_none(),
            "a session that gets audio is left alone"
        );
        // The browser is gone: no audio at all.
        tokio::time::timeout(Duration::from_secs(5), watch)
            .await
            .expect("the watchdog acts")
            .unwrap();
        assert_eq!(
            *s.stop_tx.borrow(),
            Some(30),
            "stopped at the last frame on disk"
        );
        let meta = s.meta();
        assert_eq!(
            meta.ended_at.unwrap() - meta.started_at,
            chrono::Duration::seconds(3),
            "it ended when its audio did"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_think_session_is_saved_mono_and_queued_for_the_prerecorded_pass() {
        let (state, root) = crate::test_support::test_state();
        let id = Uuid::new_v4();
        let s = state.live.open(&hello(id, LiveMode::Think)).await.unwrap();
        assert_eq!(frame_bytes(LiveMode::Think), 3200, "one channel");
        for seq in 0..10 {
            s.write_frame(seq, &frame(LiveMode::Think, 0))
                .await
                .unwrap();
        }
        finalize(&state, &s, true).await.unwrap();
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.source, "chrome-extension:think");
        assert_eq!(m.status, MeetingStatus::Captured);
        assert!(
            m.transcript_json.is_some(),
            "the live transcript is kept meanwhile"
        );
        let job = state.db.claim_next_job().unwrap().unwrap();
        assert_eq!(job.kind, JobKind::Transcribe);
        let payload: serde_json::Value = serde_json::from_str(&job.payload_json).unwrap();
        assert_eq!(payload["refine_existing"], true);
        assert_eq!(payload["layout"], json!(ChannelLayout::MonoExternal));
        let (channels, frames) = vx_audio::verify_encoded_channels(
            m.audio_path.as_ref().unwrap(),
            AudioFormat::Flac,
            None,
            None,
        )
        .unwrap();
        assert_eq!((channels, frames), (1, 16_000), "ten 100 ms frames");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn backoff_grows_with_jitter_and_is_capped() {
        let mut b = Backoff { attempt: 0 };
        let waits: Vec<u128> = (0..12).map(|_| b.next().as_millis()).collect();
        assert!((250..=500).contains(&waits[0]), "{waits:?}");
        assert!((500..=1000).contains(&waits[1]), "{waits:?}");
        assert!(waits.iter().all(|w| *w <= 30_000), "{waits:?}");
        assert!(waits[11] >= 15_000, "{waits:?}");
    }
}

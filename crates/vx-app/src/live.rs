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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Path as AxPath, Query, State};
use axum::http::header;
use axum::response::Response;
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
/// Subprotocol of `/ws/live/watch`, the read-only feed of every live session (dashboard, phone).
pub const WATCH_PROTOCOL: &str = "vx-live-watch";
const FRAME_HEADER: usize = 4;
/// Faster than real time when catching up on a backlog (after a drop or daemon restart).
const BACKLOG_FRAME_GAP: Duration = Duration::from_millis(25);
const IDLE_CLOSE_AFTER: Duration = Duration::from_secs(10);

/// Latency tracing of the live path, off unless `VX_LIVE_TRACE=1`: one `live_trace` log line per
/// stage (frame received, written, sent to Deepgram; Deepgram result in; words out to a client)
/// with the wall clock in epoch milliseconds, so a run can be lined up with the browser's clock.
fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VX_LIVE_TRACE").is_ok_and(|v| v == "1"))
}

fn trace(mut fields: serde_json::Value) {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or_default();
    fields["t"] = json!(t);
    tracing::info!(target: "live_trace", "{fields}");
}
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
    /// Transcript only: the live words of a recording saved by another path (the desktop's own
    /// recorder, or the phone web app, which uploads its recording). Never becomes a meeting and
    /// keeps no audio once it ends.
    #[serde(default)]
    pub mirror: bool,
    /// Who may write to the session: `None` the desktop owner (the extension), `device:<id>` a
    /// paired phone, `desktop` the daemon's own recorder.
    #[serde(default)]
    pub origin: Option<String>,
    /// Where it is recorded, as the live view names it ("Chrome extension", "This computer", the phone's name).
    #[serde(default)]
    pub client: Option<String>,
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
    /// A second handle to the same file for the fsync, which then runs without the lock.
    sync_fd: Arc<std::fs::File>,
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
    /// Every event also goes to the hub's feed, tagged with the session id (`/ws/live/watch`).
    hub_tx: broadcast::Sender<String>,
    /// The latest interim words per channel (labelled), so a viewer that opens mid-sentence sees them.
    interim: Mutex<HashMap<u8, Vec<serde_json::Value>>>,
    /// How many finals the session has (the number of the last one); a viewer that has a snapshot
    /// drops finals at or below its number, so a line is never shown twice.
    final_seq: AtomicU64,
    /// Set once the first words came back (logged once, for latency diagnosis).
    heard: AtomicBool,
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
        let mut tagged = value;
        if let Some(obj) = tagged.as_object_mut() {
            obj.insert("session_id".into(), json!(self.id));
        }
        let _ = self.hub_tx.send(tagged.to_string());
    }

    /// What a viewer needs to show the session from now on: its facts, every final so far and the
    /// current interim words, with the final number to deduplicate against.
    fn summary(&self, host: &str) -> serde_json::Value {
        let meta = self.meta();
        let (finals, final_seq) = {
            let st = self.stitcher.lock().unwrap_or_else(|p| p.into_inner());
            let finals: Vec<_> = st
                .pieces()
                .iter()
                .map(|p| piece_json(self.mode, p, host))
                .collect();
            (finals, self.final_seq.load(Ordering::SeqCst))
        };
        let interim: serde_json::Map<String, serde_json::Value> = self
            .interim
            .lock()
            .map(|m| {
                m.iter()
                    .map(|(ch, pieces)| (ch.to_string(), json!(pieces)))
                    .collect()
            })
            .unwrap_or_default();
        json!({
            "type": "session", "session_id": self.id, "mode": self.mode, "title": meta.title,
            "client": meta.client, "mirror": meta.mirror, "started_at": meta.started_at,
            "status": meta.status, "seconds": frame_to_sec(self.frames()), "meeting_id": meta.meeting_id,
            "final_seq": final_seq, "finals": finals, "interim": interim,
            "transcription_problem": meta.transcription_problem,
        })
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

    /// Flush written frames to disk; returns how many frames are durable. The fsync holds no lock
    /// (it goes through a second handle), so frames keep being written while the disk catches up:
    /// under I/O pressure an fsync can take a second or more, and the live words must not wait on it.
    pub async fn sync(&self) -> VxResult<u64> {
        let (target, fd) = {
            let mut audio = self.audio.lock().await;
            if audio.synced >= audio.frames {
                return Ok(audio.synced);
            }
            audio.file.flush().await?;
            (audio.frames, audio.sync_fd.clone())
        };
        tokio::task::spawn_blocking(move || fd.sync_data())
            .await
            .map_err(|e| VxError::Io(std::io::Error::other(e)))??;
        let mut audio = self.audio.lock().await;
        audio.synced = audio.synced.max(target);
        Ok(audio.synced)
    }

    /// Empty the staged audio through the handle the session keeps open, so its disk space comes back
    /// when the file is deleted (an open handle would hold it until the daemon exits).
    async fn release_audio(&self) {
        let mut audio = self.audio.lock().await;
        if let Err(err) = audio.file.set_len(0).await {
            tracing::warn!(session = %self.id, error = %err, "could not empty the staged live audio");
        }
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
    /// Transcript only (see [`LiveMeta::mirror`]): the phone web app's live words.
    #[serde(default)]
    pub mirror: bool,
}

/// Who opens a session and what the live view calls it.
pub struct Opener {
    pub origin: Option<String>,
    pub client: Option<String>,
}

/// All live sessions, by id; their files live under `<data>/live/`.
pub struct LiveHub {
    root: PathBuf,
    sessions: Mutex<HashMap<Uuid, Arc<LiveSession>>>,
    /// Every session's events, tagged with `session_id` (see [`watch_ws_handler`]).
    feed: broadcast::Sender<String>,
}

impl LiveHub {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("live"),
            sessions: Mutex::new(HashMap::new()),
            feed: broadcast::channel(2048).0,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.feed.subscribe()
    }

    /// Sessions in memory that are still recording or being saved, oldest first.
    fn running(&self) -> Vec<Arc<LiveSession>> {
        let mut out: Vec<_> = self
            .sessions
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        out.retain(|s| s.meta().status != LiveStatus::Finalized);
        out.sort_by_key(|s| s.meta().started_at);
        out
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
        Ok(Some(
            self.insert(load_session(dir, meta, self.feed.clone()).await?),
        ))
    }

    fn insert(&self, session: LiveSession) -> Arc<LiveSession> {
        let mut map = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        map.entry(session.id)
            .or_insert_with(|| Arc::new(session))
            .clone()
    }

    /// Start a session or pick an existing one up again (same id). Only its opener may pick it up
    /// again: a paired phone cannot write to the extension's meeting or another phone's session.
    pub async fn open(&self, hello: &Hello, opener: Opener) -> VxResult<Arc<LiveSession>> {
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
            let meta = existing.meta();
            if meta.origin != opener.origin || meta.mirror != hello.mirror {
                return Err(VxError::InvalidInput(
                    "this session belongs to another recorder".into(),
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
            mirror: hello.mirror,
            origin: opener.origin,
            client: opener.client,
        };
        write_meta(&dir, &meta)?;
        Ok(self.insert(load_session(dir, meta, self.feed.clone()).await?))
    }

    /// Recordings streaming into the daemon right now from a client (the Chrome extension or a
    /// phone), for the tray: open, with a client attached. The daemon's own recorder is left out
    /// (its live-words mirror has origin `desktop`; the tray reads the capturer for that).
    pub fn recording_elsewhere(&self) -> Vec<LiveMeta> {
        self.running()
            .into_iter()
            .filter(|s| s.attached.load(Ordering::SeqCst) > 0)
            .map(|s| s.meta())
            .filter(|m| m.status == LiveStatus::Open && m.origin.as_deref() != Some("desktop"))
            .collect()
    }

    /// Sessions saving after Stop (draining to Deepgram, turning into a meeting).
    pub fn finishing(&self) -> usize {
        self.running()
            .iter()
            .filter(|s| s.meta().status == LiveStatus::Finalizing)
            .count()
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

async fn load_session(
    dir: PathBuf,
    meta: LiveMeta,
    hub_tx: broadcast::Sender<String>,
) -> VxResult<LiveSession> {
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
    let sync_fd = Arc::new(file.try_clone().await?.into_std().await);
    let finals = read_finals(&dir);
    let final_seq = finals.len() as u64;
    let stitcher = Stitcher::restore(meta.mode.channels(), finals);
    Ok(LiveSession {
        id: meta.id,
        mode: meta.mode,
        dir,
        meta: Mutex::new(meta),
        audio: tokio::sync::Mutex::new(AudioFile {
            file,
            sync_fd,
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
        hub_tx,
        interim: Mutex::new(HashMap::new()),
        final_seq: AtomicU64::new(final_seq),
        heard: AtomicBool::new(false),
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
            Ok(Some(session)) if meta.mirror => {
                // Live words of a recording another path saves: the recorder that fed it is gone with
                // the old daemon (the desktop recorder recovers its own capture), so it is closed.
                if let Err(err) = finalize_mirror(&session, false).await {
                    tracing::warn!(error = %err, session = %meta.id, "could not close a live-words session");
                }
            }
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
    // Meetings, think-out-loud and live-words sessions: dictation belongs to the dictation path
    // and keeps its own lifetime.
    if session.mode != LiveMode::Dictation || session.meta().mirror {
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

/// The name the microphone channel goes by: Settings › Your name, else "Me" (as in the saved transcript).
pub fn host_label(state: &AppState) -> String {
    crate::transcript_export::host_name(state)
        .map(|n| n.trim().to_owned())
        .unwrap_or_else(|| vx_providers::transcript_doc::DEFAULT_HOST_NAME.to_owned())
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
        let host = host_label(state);
        match stream_once(s, &key, &host, start, &mut frames_rx, &mut stop_rx).await {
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
    host: &str,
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
                Some(Ok(tungstenite::Message::Text(text))) => handle_deepgram_text(s, &mut finals, host, text.as_str()),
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
                if trace_on() { trace(json!({"s": "dg_tx", "seq": pos, "from": start})); }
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

/// One live piece as viewers get it. The label is the one the saved transcript gives the same
/// voice: the microphone is `host` (Settings › Your name), the meeting tab's voices "Remote n",
/// a one-channel recording's voices "Speaker n".
fn piece_json(mode: LiveMode, p: &LivePiece, host: &str) -> serde_json::Value {
    let label = match (mode, p.channel, p.speaker) {
        (LiveMode::Meeting, 0, _) => host.to_owned(),
        (LiveMode::Meeting, _, Some(n)) => format!("Remote {}", n + 1),
        (LiveMode::Meeting, _, None) => "Remote".to_owned(),
        (LiveMode::Dictation, _, n) => format!("Speaker {}", n.unwrap_or(0) + 1),
        // One person thinking aloud: diarization splitting the voice is not a second speaker.
        (LiveMode::Think, _, _) => host.to_owned(),
    };
    json!({"channel": p.channel, "speaker": p.speaker, "label": label, "start": p.start, "end": p.end, "text": p.text})
}

fn handle_deepgram_text(s: &LiveSession, finals: &mut std::fs::File, host: &str, text: &str) {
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
            if trace_on() {
                trace(
                    json!({"s": "dg_rx", "start": result.start, "dur": result.duration, "final": result.is_final,
                    "sf": result.speech_final, "w": result.words.iter().map(|w| json!([w.start, w.end, w.text])).collect::<Vec<_>>()}),
                );
            }
            if !result.words.is_empty() && !s.heard.swap(true, Ordering::SeqCst) {
                // Audio on disk minus the end of the words heard: how far Deepgram's answer trails the audio.
                let on_disk = frame_to_sec(s.frames());
                let heard_to = result.words.last().map(|w| w.end).unwrap_or_default();
                tracing::info!(session = %s.id, on_disk_sec = on_disk, words_to_sec = heard_to, final_ = result.is_final, "first live words");
            }
            // Applied, numbered and cached under the stitcher lock, so a viewer's snapshot (taken
            // under the same lock) and the events after it never overlap or leave a gap.
            let Ok(mut st) = s.stitcher.lock() else {
                return;
            };
            match st.apply(&result) {
                Some(Stitched::Final(committed)) => {
                    if let Ok(line) = serde_json::to_string(&committed) {
                        let _ = writeln!(finals, "{line}");
                    }
                    let pieces: Vec<_> = committed
                        .pieces
                        .iter()
                        .map(|p| piece_json(s.mode, p, host))
                        .collect();
                    let seq = s.final_seq.fetch_add(1, Ordering::SeqCst) + 1;
                    if let Ok(mut interim) = s.interim.lock() {
                        interim.remove(&committed.channel);
                    }
                    s.emit(json!({"type": "transcript", "final": true, "seq": seq, "channel": committed.channel, "committed_until": committed.committed_until, "pieces": pieces}));
                }
                Some(Stitched::Interim { channel, pieces }) => {
                    let pieces: Vec<_> =
                        pieces.iter().map(|p| piece_json(s.mode, p, host)).collect();
                    if let Ok(mut interim) = s.interim.lock() {
                        interim.insert(channel, pieces.clone());
                    }
                    let seq = s.final_seq.load(Ordering::SeqCst);
                    s.emit(json!({"type": "transcript", "final": false, "seq": seq, "channel": channel, "pieces": pieces}));
                }
                None => {}
            }
            drop(st);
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
    if s.meta().mirror {
        return finalize_mirror(s, transcribed).await;
    }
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
        s.release_audio().await;
        let _ = std::fs::remove_file(s.dir.join("audio.pcm"));
    }
    tracing::info!(session = %s.id, frames, transcribed, "live session saved as a meeting");
    s.emit(json!({"type": "finalized", "session_id": s.id, "meeting_id": meeting_id, "transcribed": transcribed}));
    Ok(())
}

/// End a live-words session: its words were shown, the recording itself is saved by the path
/// that made it (the desktop recorder's FLAC, the phone's upload). No meeting, no FLAC; the folder
/// is deleted (it is in memory until the daemon restarts, so a late reconnect hears it ended).
async fn finalize_mirror(s: &LiveSession, transcribed: bool) -> VxResult<()> {
    if let Ok(mut interim) = s.interim.lock() {
        interim.clear();
    }
    s.update_meta(|m| {
        m.status = LiveStatus::Finalized;
        m.ended_at.get_or_insert_with(Utc::now);
    })?;
    s.release_audio().await;
    if let Err(err) = std::fs::remove_dir_all(&s.dir) {
        tracing::warn!(session = %s.id, error = %err, "could not delete a finished live-words folder");
    }
    let meta = s.meta();
    tracing::info!(session = %s.id, frames = s.frames(), "live-words session ended");
    s.emit(json!({"type": "finalized", "session_id": s.id, "meeting_id": meta.meeting_id, "transcribed": transcribed, "mirror": true}));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// HTTP / WebSocket

/// The extension (desktop owner) streams meetings, dictation and think-out-loud here; a paired
/// phone streams only live-words sessions ([`Hello::mirror`]), each its own.
pub async fn live_ws_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.protocols([LIVE_PROTOCOL])
        .max_message_size(1 << 20)
        .on_upgrade(move |socket| serve_extension(state, socket, caller))
}

async fn send_json(socket: &mut WebSocket, value: serde_json::Value) -> bool {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .is_ok()
}

async fn serve_extension(state: Arc<AppState>, mut socket: WebSocket, caller: Caller) {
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
    let opener = match &caller {
        Caller::LocalOwner => Opener {
            origin: None,
            client: Some(
                if hello.mirror {
                    "Live words"
                } else {
                    "Chrome extension"
                }
                .into(),
            ),
        },
        Caller::Device(device) if hello.mirror => Opener {
            origin: Some(format!("device:{}", device.id)),
            client: Some(device.device_name.chars().take(60).collect()),
        },
        Caller::Device(_) => {
            let _ = send_json(
                &mut socket,
                json!({"type": "error", "fatal": true, "message": "a paired device streams live words only (mirror); its recording is uploaded"}),
            )
            .await;
            return;
        }
    };
    let session = match state.live.open(&hello, opener).await {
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
    let host = host_label(&state);
    let pieces: Vec<_> = session
        .pieces()
        .iter()
        .map(|p| piece_json(session.mode, p, &host))
        .collect();
    // Only frames that are on disk count as held: the extension deletes its own copy of everything below.
    let held = match session.sync().await {
        Ok(held) => held,
        Err(err) => {
            let _ = send_json(&mut socket, json!({"type": "error", "fatal": false, "message": format!("cannot save audio: {err}; the extension keeps it and retries")})).await;
            return;
        }
    };
    if held == 0 && !meta.mirror && meta.origin.is_none() {
        let meetings_dir = state.paths.data_dir.join("meetings");
        crate::notify::notify_recording_started(&crate::notify::RecordingToast {
            title: &meta.title,
            trigger: "Chrome Extension",
            engine_label: "Live • Auto-Transcribe",
            target_path: &session.dir,
            transcripts_dir: &meetings_dir,
            think_out_loud: meta.mode == LiveMode::Think,
        });
    }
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
    tracing::info!(session = %session.id, held, mirror = meta.mirror, "live client attached");
    ensure_worker(&state, &session);
    session.emit(session.summary(&host));

    let mut acked = held;
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    // The fsync behind each ack runs beside this loop, so frames and words keep flowing during it.
    let mut syncing: Option<tokio::task::JoinHandle<VxResult<u64>>> = None;
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Binary(data))) => {
                    if data.len() < FRAME_HEADER {
                        continue;
                    }
                    session.touch();
                    let seq = u64::from(u32::from_le_bytes([data[0], data[1], data[2], data[3]]));
                    if trace_on() { trace(json!({"s": "rx", "seq": seq})); }
                    match session.write_frame(seq, &data[FRAME_HEADER..]).await {
                        Ok(FrameOutcome::Written | FrameOutcome::Duplicate) => {
                            if trace_on() { trace(json!({"s": "wr", "seq": seq})); }
                        }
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
                    let words = trace_on() && text.contains(r#""type":"transcript""#);
                    if socket.send(Message::Text(text.into())).await.is_err() || finalized { break; }
                    if words { trace(json!({"s": "fwd"})); }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = tick.tick(), if syncing.is_none() => {
                let s = session.clone();
                syncing = Some(tokio::spawn(async move { s.sync().await }));
            }
            joined = async { syncing.as_mut().expect("guarded").await }, if syncing.is_some() => {
                syncing = None;
                if trace_on() { trace(json!({"s": "sync"})); }
                let synced = joined.unwrap_or_else(|e| Err(VxError::Io(std::io::Error::other(e))));
                match synced {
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
    // The extension's recordings list: live-words sessions are not recordings of their own.
    let sessions: Vec<_> = state
        .live
        .list()
        .into_iter()
        .filter(|m| !m.mirror)
        .take(100)
        .collect();
    Ok(Json(json!({ "sessions": sessions })))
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
    let host = host_label(&state);
    let pieces: Vec<_> = s
        .pieces()
        .iter()
        .map(|p| piece_json(s.mode, p, &host))
        .collect();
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

/// `/ws/live/watch`: every live session as it happens, for the dashboard and the phone (owner or
/// paired device; read-only). First a `snapshot` of the sessions running now (each with its finals
/// so far, the current interim words and `final_seq`), then each session's events tagged with
/// `session_id`. A viewer that falls behind gets a fresh snapshot instead of a hole in the text.
pub async fn watch_ws_handler(
    State(state): State<Arc<AppState>>,
    Extension(_caller): Extension<Caller>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.protocols([WATCH_PROTOCOL])
        .on_upgrade(move |socket| serve_watcher(state, socket))
}

fn snapshot(state: &AppState) -> serde_json::Value {
    let host = host_label(state);
    let sessions: Vec<_> = state
        .live
        .running()
        .iter()
        .map(|s| s.summary(&host))
        .collect();
    json!({"type": "snapshot", "sessions": sessions})
}

async fn serve_watcher(state: Arc<AppState>, mut socket: WebSocket) {
    // Subscribed before the snapshot is taken: nothing that happens in between is missed, and
    // `final_seq` lets the viewer drop what the snapshot already has.
    let mut feed = state.live.subscribe();
    if !send_json(&mut socket, snapshot(&state)).await {
        return;
    }
    let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
    heartbeat.tick().await;
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) if text.as_str().contains("\"ping\"") => {
                    if !send_json(&mut socket, json!({"type": "pong"})).await { break; }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            event = feed.recv() => match event {
                Ok(text) => {
                    let words = trace_on() && text.contains(r#""type":"transcript""#);
                    if socket.send(Message::Text(text.into())).await.is_err() { break; }
                    if words { trace(json!({"s": "watch_fwd"})); }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    feed = feed.resubscribe();
                    if !send_json(&mut socket, snapshot(&state)).await { break; }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = heartbeat.tick() => {
                if !send_json(&mut socket, json!({"type": "heartbeat"})).await { break; }
            }
        }
    }
}

/// Live words for a recording made by the daemon's own recorder (Record, Think out loud, the
/// tray, auto-detection). The capturer stages 16 kHz 16-bit stereo PCM (left = microphone,
/// right = speaker monitor) in `recordings/.<id>.pcm.partial` as it records; this follows that
/// file into a live-words session (both channels for Record, the microphone only for Think out
/// loud) until the capture ends. The recording itself is untouched: it is saved and transcribed
/// as before.
pub fn mirror_native_capture(state: &Arc<AppState>, capture_id: Uuid, think: bool, title: String) {
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(err) = follow_native_capture(&state, capture_id, think, title).await {
            tracing::warn!(error = %err, %capture_id, "live words for the desktop recording stopped; the recording itself goes on");
        }
    });
}

async fn follow_native_capture(
    state: &Arc<AppState>,
    capture_id: Uuid,
    think: bool,
    title: String,
) -> VxResult<()> {
    let mode = if think {
        LiveMode::Think
    } else {
        LiveMode::Meeting
    };
    let hello = Hello {
        session_id: Uuid::new_v4(),
        mode,
        title: Some(title),
        url: None,
        started_at: Some(Utc::now()),
        sample_rate: LIVE_SAMPLE_RATE,
        frame_ms: FRAME_MS,
        mirror: true,
    };
    let session = state
        .live
        .open(
            &hello,
            Opener {
                origin: Some("desktop".into()),
                client: Some("This computer".into()),
            },
        )
        .await?;
    session.update_meta(|m| m.meeting_id = Some(capture_id))?;
    session.attached.fetch_add(1, Ordering::SeqCst);
    ensure_worker(state, &session);
    session.emit(session.summary(&host_label(state)));
    let fed = feed_native(state, &session, capture_id, think).await;
    let frames = session.frames();
    let _ = session.sync().await;
    session.request_stop(frames);
    session.attached.fetch_sub(1, Ordering::SeqCst);
    fed
}

async fn feed_native(
    state: &AppState,
    session: &LiveSession,
    capture_id: Uuid,
    think: bool,
) -> VxResult<()> {
    use tokio::io::AsyncReadExt;
    const STEREO_FRAME: usize = SAMPLES_PER_FRAME * 4;
    let path = state
        .paths
        .recordings_dir
        .join(format!(".{capture_id}.pcm.partial"));
    let active = || async { state.capturer.active_session().await == Some(capture_id) };
    let mut file = loop {
        match tokio::fs::File::open(&path).await {
            Ok(f) => break f,
            Err(_) if active().await => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(_) => return Ok(()), // ended (or failed) before any audio was staged
        }
    };
    let mut pending: Vec<u8> = Vec::with_capacity(STEREO_FRAME * 4);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut seq = 0u64;
    loop {
        // Read the state first: once the capture has ended, one more read takes the last ticks.
        let still = active().await;
        loop {
            let n = file.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            pending.extend_from_slice(&chunk[..n]);
        }
        let whole = pending.len() / STEREO_FRAME * STEREO_FRAME;
        for frame in pending[..whole].as_chunks::<STEREO_FRAME>().0 {
            let pcm: Vec<u8> = if think {
                // The microphone only, as the saved Think out loud recording.
                frame
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|s| [s[0], s[1]])
                    .collect()
            } else {
                frame.to_vec()
            };
            session.write_frame(seq, &pcm).await?;
            seq += 1;
        }
        if whole > 0 {
            pending.drain(..whole);
            session.touch();
        }
        if !still {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vx_core::CaptureConfig;

    fn hello(id: Uuid, mode: LiveMode) -> Hello {
        Hello {
            session_id: id,
            mode,
            title: Some("Standup\u{7}".into()),
            url: Some("https://meet.google.com/abc".into()),
            started_at: None,
            sample_rate: LIVE_SAMPLE_RATE,
            frame_ms: FRAME_MS,
            mirror: false,
        }
    }

    fn owner() -> Opener {
        Opener {
            origin: None,
            client: None,
        }
    }

    fn frame(mode: LiveMode, fill: u8) -> Vec<u8> {
        vec![fill; frame_bytes(mode)]
    }

    #[tokio::test]
    async fn frames_keep_being_written_while_an_fsync_runs_and_only_synced_frames_count() {
        let root = std::env::temp_dir().join(format!("vx-live-{}", Uuid::new_v4()));
        let hub = LiveHub::new(&root);
        let id = Uuid::new_v4();
        let s = hub
            .open(&hello(id, LiveMode::Dictation), owner())
            .await
            .unwrap();
        for seq in 0..3 {
            assert_eq!(
                s.write_frame(seq, &frame(LiveMode::Dictation, 1))
                    .await
                    .unwrap(),
                FrameOutcome::Written
            );
        }
        // The fsync holds no lock: frames written meanwhile go in, and the sync reports only
        // what it covered (at least the frames written before it started).
        let syncing = {
            let s = s.clone();
            tokio::spawn(async move { s.sync().await })
        };
        for seq in 3..10 {
            assert_eq!(
                s.write_frame(seq, &frame(LiveMode::Dictation, 2))
                    .await
                    .unwrap(),
                FrameOutcome::Written
            );
        }
        let first = syncing.await.unwrap().unwrap();
        assert!(
            (3..=10).contains(&first),
            "first sync covered {first} frames"
        );
        assert_eq!(s.sync().await.unwrap(), 10);
        assert_eq!(s.sync().await.unwrap(), 10, "nothing new: same count");
        let bytes =
            std::fs::read(root.join("live").join(id.to_string()).join("audio.pcm")).unwrap();
        assert_eq!(bytes.len(), 10 * frame_bytes(LiveMode::Dictation));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn frames_are_written_in_order_replays_are_ignored_and_gaps_are_asked_for() {
        let root = std::env::temp_dir().join(format!("vx-live-{}", Uuid::new_v4()));
        let hub = LiveHub::new(&root);
        let id = Uuid::new_v4();
        let s = hub
            .open(&hello(id, LiveMode::Meeting), owner())
            .await
            .unwrap();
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
        let again = hub
            .open(&hello(id, LiveMode::Meeting), owner())
            .await
            .unwrap();
        assert_eq!(again.frames(), 2);
        assert!(
            hub.open(&hello(id, LiveMode::Dictation), owner())
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_restarted_daemon_picks_up_audio_and_transcript_and_trims_a_torn_frame() {
        let root = std::env::temp_dir().join(format!("vx-live-{}", Uuid::new_v4()));
        let id = Uuid::new_v4();
        {
            let hub = LiveHub::new(&root);
            let s = hub
                .open(&hello(id, LiveMode::Dictation), owner())
                .await
                .unwrap();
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
            .open(&hello(Uuid::new_v4(), LiveMode::Meeting), owner())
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
        let s = state
            .live
            .open(&hello(id, LiveMode::Think), owner())
            .await
            .unwrap();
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

    fn dg_result(channel: u8, start: f64, is_final: bool, words: &[(&str, f64, u32)]) -> String {
        let words: Vec<_> = words
            .iter()
            .map(|(w, t, spk)| json!({"word": w.to_lowercase(), "punctuated_word": w, "start": t, "end": t + 0.3, "confidence": 0.99, "speaker": spk}))
            .collect();
        let transcript = words
            .iter()
            .map(|w| w["punctuated_word"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .join(" ");
        json!({
            "type": "Results", "channel_index": [channel, 2], "duration": 1.0, "start": start,
            "is_final": is_final, "speech_final": is_final, "from_finalize": false,
            "channel": {"alternatives": [{"transcript": transcript, "confidence": 0.98, "words": words}]},
            "metadata": {"request_id": "r", "model_info": {"name": "general-nova-3", "version": "x", "arch": "nova-3"}, "model_uuid": "u"}
        })
        .to_string()
    }

    #[test]
    fn live_labels_are_the_names_the_saved_transcript_uses() {
        let piece = |channel, speaker| LivePiece {
            channel,
            speaker,
            start: 0.0,
            end: 1.0,
            text: "Hi.".into(),
            confidence: None,
        };
        let label = |mode, p: LivePiece| piece_json(mode, &p, "Chris")["label"].clone();
        assert_eq!(label(LiveMode::Meeting, piece(0, Some(0))), "Chris");
        assert_eq!(label(LiveMode::Meeting, piece(1, Some(0))), "Remote 1");
        assert_eq!(label(LiveMode::Meeting, piece(1, Some(1))), "Remote 2");
        assert_eq!(label(LiveMode::Think, piece(0, Some(1))), "Chris");
        assert_eq!(label(LiveMode::Dictation, piece(0, Some(1))), "Speaker 2");
    }

    #[tokio::test]
    async fn viewers_get_numbered_finals_the_current_interim_and_no_line_twice() {
        let root = std::env::temp_dir().join(format!("vx-live-{}", Uuid::new_v4()));
        let hub = LiveHub::new(&root);
        let mut feed = hub.subscribe();
        let s = hub
            .open(&hello(Uuid::new_v4(), LiveMode::Meeting), owner())
            .await
            .unwrap();
        s.stitcher.lock().unwrap().begin_connection(0.0);
        let mut finals = tempfile_in(&root);
        handle_deepgram_text(
            &s,
            &mut finals,
            "Chris",
            &dg_result(0, 0.0, false, &[("Good", 0.1, 0)]),
        );
        // A viewer that opens mid-sentence sees the interim words.
        let snap = s.summary("Chris");
        assert_eq!(snap["final_seq"], 0);
        assert_eq!(snap["interim"]["0"][0]["text"], "Good");
        assert_eq!(snap["interim"]["0"][0]["label"], "Chris");
        handle_deepgram_text(
            &s,
            &mut finals,
            "Chris",
            &dg_result(0, 0.0, true, &[("Good", 0.1, 0), ("morning.", 0.5, 0)]),
        );
        handle_deepgram_text(
            &s,
            &mut finals,
            "Chris",
            &dg_result(1, 0.0, true, &[("Hello.", 0.2, 1)]),
        );
        let snap = s.summary("Chris");
        assert_eq!(snap["final_seq"], 2);
        assert!(
            snap["interim"].as_object().unwrap().is_empty(),
            "a final clears its channel's interim"
        );
        let labels: Vec<_> = snap["finals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["label"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(labels, ["Chris", "Remote 2"]);
        let mut seen = Vec::new();
        while let Ok(text) = feed.try_recv() {
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                v["session_id"],
                json!(s.id),
                "every feed event names its session"
            );
            if v["type"] == "transcript" {
                seen.push((v["final"].as_bool().unwrap(), v["seq"].as_u64().unwrap()));
            }
        }
        assert_eq!(seen, [(false, 0), (true, 1), (true, 2)]);
        let _ = std::fs::remove_dir_all(root);
    }

    fn tempfile_in(root: &Path) -> std::fs::File {
        std::fs::create_dir_all(root).unwrap();
        std::fs::File::create(root.join(format!("finals-{}.jsonl", Uuid::new_v4()))).unwrap()
    }

    #[tokio::test]
    async fn a_live_words_session_belongs_to_its_opener_and_ends_without_a_meeting() {
        let (state, root) = crate::test_support::test_state();
        let id = Uuid::new_v4();
        let mut h = hello(id, LiveMode::Dictation);
        h.mirror = true;
        let phone = || Opener {
            origin: Some("device:1".into()),
            client: Some("Pixel".into()),
        };
        let s = state.live.open(&h, phone()).await.unwrap();
        assert!(
            state.live.open(&h, owner()).await.is_err(),
            "the owner's extension cannot take a phone's session"
        );
        let other = Opener {
            origin: Some("device:2".into()),
            client: None,
        };
        assert!(
            state.live.open(&h, other).await.is_err(),
            "nor can another phone"
        );
        let mut plain = hello(id, LiveMode::Dictation);
        plain.mirror = false;
        assert!(
            state.live.open(&plain, phone()).await.is_err(),
            "a live-words session stays one"
        );
        for seq in 0..5 {
            s.write_frame(seq, &frame(LiveMode::Dictation, 1))
                .await
                .unwrap();
        }
        let mut feed = state.live.subscribe();
        finalize(&state, &s, true).await.unwrap();
        assert!(
            state.db.get_meeting(id).unwrap().is_none(),
            "no meeting of its own"
        );
        assert!(
            !state
                .paths
                .recordings_dir
                .join(format!("{id}.flac"))
                .exists(),
            "no FLAC"
        );
        assert!(!s.dir.exists(), "its folder is gone");
        assert_eq!(s.meta().status, LiveStatus::Finalized);
        let ended: serde_json::Value = serde_json::from_str(&feed.try_recv().unwrap()).unwrap();
        assert_eq!(
            (ended["type"].as_str(), ended["mirror"].as_bool()),
            (Some("finalized"), Some(true))
        );
        assert!(state.live.list().iter().all(|m| m.id != id));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn the_desktop_recorders_staged_audio_is_followed_into_live_words() {
        let (state, root) = crate::test_support::test_state();
        for think in [false, true] {
            let capture_id = Uuid::new_v4();
            std::fs::create_dir_all(&state.paths.recordings_dir).unwrap();
            state
                .capturer
                .start(CaptureConfig {
                    session_id: capture_id,
                    output_dir: state.paths.recordings_dir.clone(),
                    sample_rate: 16_000,
                    format: AudioFormat::Flac,
                    mic_source_override: None,
                    monitor_source_override: None,
                    auto_detect_speakerphone: false,
                    mic_only: think,
                })
                .await
                .unwrap();
            let mode = if think {
                LiveMode::Think
            } else {
                LiveMode::Meeting
            };
            let mut h = hello(Uuid::new_v4(), mode);
            h.mirror = true;
            let s = state
                .live
                .open(
                    &h,
                    Opener {
                        origin: Some("desktop".into()),
                        client: None,
                    },
                )
                .await
                .unwrap();
            let raw = state
                .paths
                .recordings_dir
                .join(format!(".{capture_id}.pcm.partial"));
            // 2.5 frames of stereo: left = 100, right = -7.
            let stereo: Vec<u8> = (0..SAMPLES_PER_FRAME * 5 / 2)
                .flat_map(|_| [100i16.to_le_bytes(), (-7i16).to_le_bytes()].concat())
                .collect();
            std::fs::write(&raw, &stereo).unwrap();
            let feeder = {
                let (state, s) = (state.clone(), s.clone());
                tokio::spawn(async move { feed_native(&state, &s, capture_id, think).await })
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                while s.frames() < 2 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("frames followed while recording");
            // The capture writes the rest of the frame, then stops.
            let mut f = std::fs::OpenOptions::new().append(true).open(&raw).unwrap();
            std::io::Write::write_all(&mut f, &stereo[..SAMPLES_PER_FRAME * 2]).unwrap();
            let _ = state.capturer.stop(capture_id).await;
            tokio::time::timeout(Duration::from_secs(5), feeder)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(s.frames(), 3, "every whole frame, including the last ticks");
            s.sync().await.unwrap();
            let pcm = std::fs::read(s.dir.join("audio.pcm")).unwrap();
            let samples: Vec<i16> = pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect();
            if think {
                assert_eq!(samples.len(), 3 * SAMPLES_PER_FRAME, "the microphone only");
                assert!(samples.iter().all(|v| *v == 100));
            } else {
                assert_eq!(
                    samples.len(),
                    3 * SAMPLES_PER_FRAME * 2,
                    "microphone and speakers"
                );
                assert_eq!(&samples[..4], &[100, -7, 100, -7]);
            }
        }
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

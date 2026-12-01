//! Desktop record/stop flow shared by the HTTP API, the KDE tray, and daemon shutdown.

use chrono::{DateTime, Utc};
use uuid::Uuid;
use vx_core::{
    AccountProfile, CaptureArtifact, CaptureConfig, ChannelLayout, Database, JobKind,
    MeetingRecord, MeetingStatus, VxError, VxResult,
};

use std::sync::Arc;

use crate::server::AppState;

pub fn new_meeting(
    id: Uuid,
    title: String,
    source: String,
    profile: AccountProfile,
    started_at: DateTime<Utc>,
) -> MeetingRecord {
    MeetingRecord {
        id,
        title,
        folder_name: None,
        status: MeetingStatus::Recording,
        source,
        profile,
        target_account_id: None,
        audio_path: None,
        audio_format: None,
        duration_ms: None,
        calendar_event_id: None,
        drive_folder_id: None,
        drive_folder_url: None,
        summary_md: None,
        transcript_json: None,
        error_message: None,
        started_at,
        ended_at: None,
        updated_at: started_at,
    }
}

/// Queue the crash-safe transcription job; the job runner picks it up from SQLite.
pub fn enqueue_transcribe(db: &Database, meeting_id: Uuid, layout: ChannelLayout) -> VxResult<()> {
    enqueue_transcribe_with_vendor(db, meeting_id, layout, None)
}

/// Queue the crash-safe transcription job, optionally overriding the STT vendor for this recording.
pub fn enqueue_transcribe_with_vendor(
    db: &Database,
    meeting_id: Uuid,
    layout: ChannelLayout,
    stt_vendor: Option<vx_core::ProviderVendor>,
) -> VxResult<()> {
    let payload = match stt_vendor {
        Some(vendor) => serde_json::json!({ "layout": layout, "stt_vendor": vendor }).to_string(),
        None => serde_json::json!({ "layout": layout }).to_string(),
    };
    crate::pipeline::enqueue(db, meeting_id, JobKind::Transcribe, payload)
}

fn config_snapshot(state: &AppState) -> VxResult<vx_core::AppConfig> {
    state
        .config
        .read()
        .map(|c| c.clone())
        .map_err(|_| VxError::Config("config lock poisoned".into()))
}

pub async fn start_recording(state: &Arc<AppState>) -> VxResult<Uuid> {
    start_recording_with_options(state, None, false, "Dashboard", None).await
}

/// One-click tray / local-auto-transcribe recording (uses free local Whisper when enabled).
pub async fn start_recording_local(state: &Arc<AppState>, trigger: &str) -> VxResult<Uuid> {
    let override_vendor = local_override_if_enabled(state);
    start_recording_with_options(state, None, false, trigger, override_vendor).await
}

/// Start capture; `title` names the meeting (auto-detection passes the app it saw).
pub async fn start_recording_titled(
    state: &Arc<AppState>,
    title: Option<String>,
) -> VxResult<Uuid> {
    start_recording_with_options(state, title, false, "Auto-Detected Meeting", local_override_if_enabled(state)).await
}

/// Auto-detected meeting recording with explicit trigger label and free local transcription.
pub async fn start_recording_autodetect(
    state: &Arc<AppState>,
    title: Option<String>,
    app_label: &str,
) -> VxResult<Uuid> {
    let trigger = format!("Auto-Detected: {app_label}");
    start_recording_with_options(state, title, false, &trigger, local_override_if_enabled(state)).await
}

/// Start a "Think out loud" session: the microphone only (no speaker audio), written up as
/// ideas, decisions, to-dos and coding tasks when it stops.
pub async fn start_think_out_loud(state: &Arc<AppState>) -> VxResult<Uuid> {
    start_recording_with_options(state, None, true, "Dashboard", None).await
}

/// One-click tray Think Out Loud (mic only + auto-transcribe with free local Whisper).
pub async fn start_think_out_loud_local(state: &Arc<AppState>, trigger: &str) -> VxResult<Uuid> {
    let override_vendor = local_override_if_enabled(state);
    start_recording_with_options(state, None, true, trigger, override_vendor).await
}

fn local_override_if_enabled(state: &AppState) -> Option<vx_core::ProviderVendor> {
    let use_local = state
        .config
        .read()
        .is_ok_and(|c| c.auto_transcribe_local && c.default_stt_vendor != vx_core::ProviderVendor::LocalWhisper);
    if use_local && vx_providers::local_whisper::available() {
        Some(vx_core::ProviderVendor::LocalWhisper)
    } else {
        None
    }
}

/// Start capture with explicit options; fires the instant desktop popup toast on start.
pub async fn start_recording_with_options(
    state: &Arc<AppState>,
    title: Option<String>,
    think: bool,
    trigger: &str,
    stt_override: Option<vx_core::ProviderVendor>,
) -> VxResult<Uuid> {
    start_capture(state, title, think, trigger, stt_override).await
}

/// Whether the desktop recording running now is a think-out-loud session.
pub async fn active_is_think(state: &AppState) -> bool {
    let Some(id) = state.capturer.active_session().await else {
        return false;
    };
    state
        .db
        .get_meeting(id)
        .ok()
        .flatten()
        .is_some_and(|m| vx_providers::transcript_doc::is_think_out_loud(&m.source))
}

async fn start_capture(
    state: &Arc<AppState>,
    title: Option<String>,
    think: bool,
    trigger: &str,
    stt_override: Option<vx_core::ProviderVendor>,
) -> VxResult<Uuid> {
    let _guard = state.record_lock.lock().await;
    if let Some(active) = state.capturer.active_session().await {
        return Err(VxError::InvalidInput(format!(
            "already recording session {active}"
        )));
    }
    let config = config_snapshot(state)?;
    let session_id = Uuid::new_v4();
    if let Some(vendor) = stt_override
        && let Ok(mut map) = state.recording_stt_overrides.lock()
    {
        map.insert(session_id, vendor);
    }
    if let Err(err) = state
        .capturer
        .start(CaptureConfig {
            session_id,
            output_dir: state.paths.recordings_dir.clone(),
            sample_rate: config.sample_rate,
            format: config.default_audio_format,
            mic_source_override: None,
            monitor_source_override: None,
            auto_detect_speakerphone: config.auto_detect_speakerphone,
            mic_only: think,
        })
        .await
    {
        if let Ok(mut map) = state.recording_stt_overrides.lock() {
            map.remove(&session_id);
        }
        return Err(err);
    }

    let now = Utc::now();
    let (default_title, source) = if think {
        (
            vx_providers::transcript_doc::THINK_OUT_LOUD,
            vx_providers::transcript_doc::SOURCE_DESKTOP_THINK,
        )
    } else {
        ("Recording", "desktop")
    };
    let mut meeting = new_meeting(
        session_id,
        title.unwrap_or_else(|| format!("{default_title} {}", now.format("%Y-%m-%d %H:%M UTC"))),
        source.into(),
        config.default_profile,
        now,
    );
    meeting.audio_format = Some(config.default_audio_format);
    // Capture is already running; a DB hiccup must not abort it, stop_recording re-creates the row.
    if let Err(err) = state.db.upsert_meeting(&meeting) {
        tracing::error!(error = %err, %session_id, "failed to persist recording row");
    }
    // Live words while it records (dashboard and phone); the recording itself is saved as before.
    crate::live::mirror_native_capture(state, session_id, think, meeting.title.clone());

    let effective_vendor = stt_override.unwrap_or(config.default_stt_vendor);
    let engine_label = if effective_vendor == vx_core::ProviderVendor::LocalWhisper {
        "Auto-Transcribe • Free Local"
    } else {
        "Auto-Transcribe • Cloud"
    };
    let target_file = state
        .paths
        .recordings_dir
        .join(format!("{session_id}.{}", config.default_audio_format.extension()));
    let meetings_dir = state.paths.data_dir.join("meetings");
    crate::notify::notify_recording_started(&crate::notify::RecordingToast {
        title: &meeting.title,
        trigger,
        engine_label,
        target_path: &target_file,
        transcripts_dir: &meetings_dir,
        think_out_loud: think,
    });
    Ok(session_id)
}

pub async fn stop_recording(state: &AppState) -> VxResult<MeetingRecord> {
    let _guard = state.record_lock.lock().await;
    let session_id = state
        .capturer
        .active_session()
        .await
        .ok_or_else(|| VxError::InvalidInput("no active recording".into()))?;
    let artifact = match state.capturer.stop(session_id).await {
        Ok(artifact) => artifact,
        // The capturer has already let the session go, so a second stop cannot help: salvage
        // what it staged now, or fail the row instead of leaving it "recording" forever.
        Err(err) => match recover_session(state, session_id).await {
            Ok(Some(artifact)) => {
                tracing::warn!(error = %err, %session_id, "capture stop failed; finalized its staged audio instead");
                artifact
            }
            Ok(None) => {
                mark_failed(state, session_id, &format!("recording failed: {err}"));
                return Err(err);
            }
            Err(recover_err) => {
                mark_failed(
                    state,
                    session_id,
                    &format!(
                        "recording failed: {err}; finalizing its staged audio also failed: {recover_err} (retried at next start)"
                    ),
                );
                return Err(err);
            }
        },
    };
    finish_capture(state, session_id, artifact)
}

/// Store the finished capture on its meeting (re-creating a missing row) and queue transcription.
fn finish_capture(
    state: &AppState,
    session_id: Uuid,
    artifact: CaptureArtifact,
) -> VxResult<MeetingRecord> {
    let mut meeting = match state.db.get_meeting(session_id)? {
        Some(m) => m,
        None => new_meeting(
            session_id,
            format!(
                "Recording {}",
                artifact.started_at.format("%Y-%m-%d %H:%M UTC")
            ),
            "desktop".into(),
            config_snapshot(state)?.default_profile,
            artifact.started_at,
        ),
    };
    meeting.status = MeetingStatus::Captured;
    meeting.audio_path = Some(artifact.audio_path);
    meeting.audio_format = Some(artifact.format);
    meeting.duration_ms = Some(artifact.duration_ms);
    meeting.ended_at = Some(artifact.ended_at);
    meeting.error_message = None;
    meeting.updated_at = Utc::now();
    state.db.upsert_meeting(&meeting)?;
    let stt_override = state
        .recording_stt_overrides
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&session_id));
    enqueue_transcribe_with_vendor(&state.db, session_id, artifact.layout, stt_override)?;
    Ok(meeting)
}

/// Encode whatever PCM the capturer staged for `session_id` (crash or failed stop).
async fn recover_session(state: &AppState, session_id: Uuid) -> VxResult<Option<CaptureArtifact>> {
    let config = config_snapshot(state)?;
    let row = state.db.get_meeting(session_id)?;
    let format = row
        .as_ref()
        .and_then(|m| m.audio_format)
        .unwrap_or(config.default_audio_format);
    // A think-out-loud session stays microphone-only after a crash too.
    let mic_only = row
        .as_ref()
        .is_some_and(|m| vx_providers::transcript_doc::is_think_out_loud(&m.source));
    let dir = state.paths.recordings_dir.clone();
    tokio::task::spawn_blocking(move || {
        vx_audio::capture::recover_partial_capture(
            &dir,
            session_id,
            format,
            config.auto_detect_speakerphone,
            mic_only,
        )
    })
    .await
    .map_err(|err| VxError::Audio(format!("capture recovery task failed: {err}")))?
}

fn mark_failed(state: &AppState, session_id: Uuid, message: &str) {
    let result = state.db.get_meeting(session_id).and_then(|meeting| {
        let Some(mut meeting) = meeting else {
            return Ok(());
        };
        meeting.status = MeetingStatus::Failed;
        meeting.error_message = Some(message.to_owned());
        meeting.updated_at = Utc::now();
        state.db.upsert_meeting(&meeting)
    });
    if let Err(err) = result {
        tracing::error!(error = %err, %session_id, "failed to mark recording as failed");
    }
}

/// Daemon start: a kill -9, crash or power loss leaves the capture staged and its row
/// "recording". Finalize every staged capture into a playable file and queue it; fail rows that
/// have nothing to recover. Returns how many recordings were recovered.
pub async fn recover_interrupted_recordings(state: &AppState) -> usize {
    let active = state.capturer.active_session().await;
    let mut recovered = 0;
    for session_id in vx_audio::capture::staged_capture_sessions(&state.paths.recordings_dir) {
        if Some(session_id) == active {
            continue;
        }
        let outcome = match recover_session(state, session_id).await {
            Ok(Some(artifact)) => finish_capture(state, session_id, artifact).map(|_| true),
            Ok(None) => Ok(false),
            Err(err) => Err(err),
        };
        match outcome {
            Ok(true) => {
                recovered += 1;
                tracing::info!(%session_id, "recovered an interrupted recording and queued it");
            }
            Ok(false) => {}
            Err(err) => {
                tracing::error!(error = %err, %session_id, "could not finalize an interrupted recording; its staged audio is kept");
                mark_failed(
                    state,
                    session_id,
                    &format!(
                        "could not finalize the interrupted recording: {err} (retried at next start)"
                    ),
                );
            }
        }
    }
    let stuck = state.db.list_meetings(10_000).unwrap_or_else(|err| {
        tracing::error!(error = %err, "could not list meetings for capture recovery");
        Vec::new()
    });
    let default_format = config_snapshot(state).map(|c| c.default_audio_format);
    for mut meeting in stuck
        .into_iter()
        .filter(|m| m.status == MeetingStatus::Recording && Some(m.id) != active)
    {
        let encoded = meeting
            .audio_format
            .or(default_format.as_ref().ok().copied())
            .map(|format| {
                let path = state.paths.recordings_dir.join(format!(
                    "{}.{}",
                    meeting.id,
                    format.extension()
                ));
                (path, format)
            })
            .filter(|(path, _)| path.exists());
        let Some((audio_path, format)) = encoded else {
            mark_failed(
                state,
                meeting.id,
                "recording was interrupted before any audio was saved",
            );
            continue;
        };
        // No PCM is left to rebuild from: a damaged file is kept for diagnosis, never queued.
        let channels = match vx_audio::verify_encoded_channels(&audio_path, format, None, None) {
            Ok((channels, _)) => channels,
            Err(err) => {
                mark_failed(
                    state,
                    meeting.id,
                    &format!(
                        "the interrupted recording's audio file is damaged and was kept as is: {err}"
                    ),
                );
                continue;
            }
        };
        // The encode finished but the row was never updated (crash or DB error right after stop).
        meeting.status = MeetingStatus::Captured;
        meeting.audio_path = Some(audio_path);
        meeting.updated_at = Utc::now();
        let queued = state
            .db
            .upsert_meeting(&meeting)
            .and_then(|()| enqueue_transcribe(&state.db, meeting.id, desktop_layout(channels)));
        match queued {
            Ok(()) => recovered += 1,
            Err(err) => {
                tracing::error!(error = %err, meeting_id = %meeting.id, "could not queue an encoded but unrecorded capture")
            }
        }
    }
    sweep_abandoned_uploads(state);
    recovered + requeue_unqueued_captures(state)
}

/// A crash mid-upload leaves `.upload-<id>.partial`; the phone keeps its copy and retries, so
/// the half-written file is deleted, unless its upload is still being received.
fn sweep_abandoned_uploads(state: &AppState) {
    let Ok(in_flight) = state.uploads_in_flight.lock() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&state.paths.recordings_dir) else {
        return;
    };
    for path in entries.filter_map(|e| e.ok()).map(|e| e.path()) {
        let id = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(".upload-")?.strip_suffix(".partial"))
            .and_then(|id| Uuid::parse_str(id).ok());
        if id.is_some_and(|id| !in_flight.contains(&id)) {
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    tracing::info!(path = %path.display(), "removed an upload a crash left half-written")
                }
                Err(err) => {
                    tracing::warn!(error = %err, path = %path.display(), "could not remove a half-written upload")
                }
            }
        }
    }
}

/// A desktop capture is saved mono only when it was a speakerphone call (silent monitor).
fn desktop_layout(channels: u16) -> ChannelLayout {
    if channels == 1 {
        ChannelLayout::MonoSpeakerphone
    } else {
        ChannelLayout::StereoMicLeftMonitorRight
    }
}

/// The channel layout a re-queued transcription uses for a meeting: a desktop capture's own
/// file says whether it was saved mono or stereo (stereo if it cannot be read).
pub fn assumed_layout(meeting: &MeetingRecord) -> ChannelLayout {
    if meeting.source != "desktop" {
        return ChannelLayout::MonoExternal;
    }
    let channels = meeting
        .audio_path
        .as_deref()
        .zip(meeting.audio_format)
        .and_then(|(path, format)| vx_audio::verify_encoded_channels(path, format, None, None).ok())
        .map_or(2, |(channels, _)| channels);
    desktop_layout(channels)
}

/// A crash between saving a Captured row and queueing its job (capture, upload or retry)
/// leaves audio no step will ever pick up: queue it.
fn requeue_unqueued_captures(state: &AppState) -> usize {
    let meetings = state.db.list_meetings(10_000).unwrap_or_default();
    let mut queued = 0;
    for meeting in meetings.iter().filter(|m| {
        m.status == MeetingStatus::Captured && m.audio_path.as_ref().is_some_and(|p| p.exists())
    }) {
        let result = state
            .db
            .has_open_job(meeting.id, JobKind::Transcribe)
            .and_then(|open| {
                (!open)
                    .then(|| enqueue_transcribe(&state.db, meeting.id, assumed_layout(meeting)))
                    .transpose()
            });
        match result {
            Ok(Some(())) => {
                queued += 1;
                tracing::info!(meeting_id = %meeting.id, "queued a captured meeting whose transcription job was lost");
            }
            Ok(None) => {}
            Err(err) => {
                tracing::error!(error = %err, meeting_id = %meeting.id, "could not queue a captured meeting")
            }
        }
    }
    queued
}

/// Called on SIGTERM/Ctrl-C and tray Quit so an in-flight capture is finalized, not lost.
pub async fn finalize_active_recording(state: &AppState) {
    if state.capturer.active_session().await.is_none() {
        return;
    }
    match stop_recording(state).await {
        Ok(m) => tracing::info!(meeting_id = %m.id, "finalized active recording before exit"),
        Err(err) => {
            tracing::error!(error = %err, "failed to finalize active recording before exit")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use tokio::sync::{Mutex, broadcast};
    use vx_core::{AppConfig, AudioCapturer, AudioFormat, AudioLevels, SecretStore, XdgPaths};

    use super::*;
    use crate::test_support::test_state;

    /// What a killed capture leaves behind: hidden staged PCM (L=mic, R=monitor).
    fn stage_pcm(dir: &std::path::Path, id: Uuid, seconds: usize) {
        std::fs::create_dir_all(dir).unwrap();
        let mut bytes = Vec::new();
        for n in 0..seconds * 16_000 {
            bytes.extend_from_slice(&((n % 200) as i16 * 50).to_le_bytes());
            bytes.extend_from_slice(&(-3000i16).to_le_bytes());
        }
        std::fs::write(dir.join(format!(".{id}.pcm.partial")), bytes).unwrap();
    }

    fn recording_row(id: Uuid) -> MeetingRecord {
        let mut m = new_meeting(
            id,
            "Recording".into(),
            "desktop".into(),
            AppConfig::default().default_profile,
            Utc::now(),
        );
        m.audio_format = Some(AudioFormat::Wav);
        m
    }

    fn queued_transcribe(db: &Database) -> Vec<Uuid> {
        std::iter::from_fn(|| db.claim_next_job().unwrap())
            .filter(|job| job.kind == JobKind::Transcribe)
            .filter_map(|job| job.meeting_id)
            .collect()
    }

    #[tokio::test]
    async fn daemon_start_finalizes_a_killed_capture_and_fails_rows_with_nothing_staged() {
        let (state, root) = test_state();
        let killed = Uuid::new_v4();
        let empty = Uuid::new_v4();
        state.db.upsert_meeting(&recording_row(killed)).unwrap();
        state.db.upsert_meeting(&recording_row(empty)).unwrap();
        stage_pcm(&state.paths.recordings_dir, killed, 2);

        assert_eq!(recover_interrupted_recordings(&state).await, 1);

        let m = state.db.get_meeting(killed).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Captured);
        assert_eq!(m.duration_ms, Some(2_000));
        let audio = m.audio_path.unwrap();
        let reader = hound::WavReader::open(&audio).unwrap();
        assert_eq!(reader.spec().channels, 2);
        assert_eq!(reader.duration(), 32_000);
        let gone = state.db.get_meeting(empty).unwrap().unwrap();
        assert_eq!(gone.status, MeetingStatus::Failed);
        assert!(gone.error_message.is_some());
        assert_eq!(queued_transcribe(&state.db), vec![killed]);
        // Idempotent: a second start finds nothing left to do.
        assert_eq!(recover_interrupted_recordings(&state).await, 0);
        let _ = std::fs::remove_dir_all(root);
    }

    fn write_wav(path: &std::path::Path, frames: usize) {
        let pcm: Vec<i16> = (0..frames * 2).map(|n| (n % 300) as i16).collect();
        vx_audio::encode_interleaved_i16(path, AudioFormat::Wav, 16_000, 2, &pcm).unwrap();
    }

    #[tokio::test]
    async fn daemon_start_queues_an_encoded_capture_whose_row_was_never_updated() {
        let (state, root) = test_state();
        let id = Uuid::new_v4();
        state.db.upsert_meeting(&recording_row(id)).unwrap();
        std::fs::create_dir_all(&state.paths.recordings_dir).unwrap();
        let audio = state.paths.recordings_dir.join(format!("{id}.wav"));
        write_wav(&audio, 16_000);

        assert_eq!(recover_interrupted_recordings(&state).await, 1);
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Captured);
        assert_eq!(m.audio_path, Some(audio));
        assert_eq!(queued_transcribe(&state.db), vec![id]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn daemon_start_fails_a_torn_encoded_capture_with_no_pcm_and_keeps_the_file() {
        let (state, root) = test_state();
        let id = Uuid::new_v4();
        state.db.upsert_meeting(&recording_row(id)).unwrap();
        std::fs::create_dir_all(&state.paths.recordings_dir).unwrap();
        let audio = state.paths.recordings_dir.join(format!("{id}.wav"));
        std::fs::write(&audio, b"RIFF").unwrap();

        assert_eq!(recover_interrupted_recordings(&state).await, 0);
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Failed);
        assert!(m.error_message.unwrap().contains("damaged"));
        assert_eq!(
            std::fs::read(&audio).unwrap(),
            b"RIFF",
            "kept for diagnosis"
        );
        assert!(queued_transcribe(&state.db).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn daemon_start_rebuilds_a_torn_final_file_from_the_staged_pcm() {
        let (state, root) = test_state();
        let id = Uuid::new_v4();
        state.db.upsert_meeting(&recording_row(id)).unwrap();
        stage_pcm(&state.paths.recordings_dir, id, 2);
        let audio = state.paths.recordings_dir.join(format!("{id}.wav"));
        std::fs::write(&audio, b"RIFF").unwrap();

        assert_eq!(recover_interrupted_recordings(&state).await, 1);
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Captured);
        let reader = hound::WavReader::open(m.audio_path.unwrap()).unwrap();
        assert_eq!(reader.duration(), 32_000);
        assert!(
            !state
                .paths
                .recordings_dir
                .join(format!(".{id}.pcm.partial"))
                .exists()
        );
        assert_eq!(queued_transcribe(&state.db), vec![id]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn daemon_start_queues_a_captured_meeting_whose_job_was_never_written() {
        let (state, root) = test_state();
        let id = Uuid::new_v4();
        let mut m = recording_row(id);
        m.status = MeetingStatus::Captured;
        m.source = "android:P".into();
        std::fs::create_dir_all(&state.paths.recordings_dir).unwrap();
        let audio = state.paths.recordings_dir.join(format!("{id}.m4a"));
        std::fs::write(&audio, b"phone audio").unwrap();
        m.audio_path = Some(audio);
        m.audio_format = Some(AudioFormat::M4a);
        // Crash after the Captured upsert, before enqueue_transcribe.
        state.db.upsert_meeting(&m).unwrap();

        assert_eq!(recover_interrupted_recordings(&state).await, 1);
        let job = state
            .db
            .claim_next_job()
            .unwrap()
            .expect("transcribe queued");
        assert_eq!((job.kind, job.meeting_id), (JobKind::Transcribe, Some(id)));
        assert!(
            job.payload_json.contains("mono_external"),
            "{}",
            job.payload_json
        );
        // A queued or running job is left alone: no duplicate on the next start.
        assert_eq!(recover_interrupted_recordings(&state).await, 0);
        assert!(state.db.claim_next_job().unwrap().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn daemon_start_keeps_a_mono_desktop_capture_mono_when_it_requeues_it() {
        let (state, root) = test_state();
        std::fs::create_dir_all(&state.paths.recordings_dir).unwrap();
        let mono: Vec<i16> = (0..16_000).map(|n| (n % 300) as i16).collect();
        // A speakerphone capture saved as Captured, crash before its job was written.
        let captured = Uuid::new_v4();
        let mut m = recording_row(captured);
        m.status = MeetingStatus::Captured;
        let audio = state.paths.recordings_dir.join(format!("{captured}.wav"));
        vx_audio::encode_interleaved_i16(&audio, AudioFormat::Wav, 16_000, 1, &mono).unwrap();
        m.audio_path = Some(audio);
        state.db.upsert_meeting(&m).unwrap();
        // A speakerphone capture encoded, crash before its row left "recording".
        let encoded = Uuid::new_v4();
        state.db.upsert_meeting(&recording_row(encoded)).unwrap();
        let audio = state.paths.recordings_dir.join(format!("{encoded}.wav"));
        vx_audio::encode_interleaved_i16(&audio, AudioFormat::Wav, 16_000, 1, &mono).unwrap();

        assert_eq!(recover_interrupted_recordings(&state).await, 2);
        let mut layouts = std::collections::HashMap::new();
        while let Some(job) = state.db.claim_next_job().unwrap() {
            layouts.insert(job.meeting_id.unwrap(), job.payload_json);
        }
        for id in [captured, encoded] {
            assert!(
                layouts[&id].contains("mono_speakerphone"),
                "{id}: {}",
                layouts[&id]
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn daemon_start_removes_uploads_a_crash_left_half_written_but_not_one_still_arriving() {
        let (state, root) = test_state();
        let dir = &state.paths.recordings_dir;
        std::fs::create_dir_all(dir).unwrap();
        let abandoned = dir.join(format!(".upload-{}.partial", Uuid::new_v4()));
        std::fs::write(&abandoned, b"half a phone call").unwrap();
        let arriving = Uuid::new_v4();
        state.uploads_in_flight.lock().unwrap().insert(arriving);
        let arriving = dir.join(format!(".upload-{arriving}.partial"));
        std::fs::write(&arriving, b"still being received").unwrap();
        let kept = dir.join(format!("{}.m4a", Uuid::new_v4()));
        std::fs::write(&kept, b"a finished upload").unwrap();

        recover_interrupted_recordings(&state).await;
        assert!(!abandoned.exists(), "abandoned upload left behind");
        assert!(arriving.exists(), "an upload still arriving was deleted");
        assert!(kept.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A capturer whose stop fails after staging audio (e.g. a write/sync error).
    struct FailingStop {
        active: Mutex<Option<CaptureConfig>>,
        stage_audio: bool,
    }

    #[async_trait]
    impl AudioCapturer for FailingStop {
        async fn start(&self, config: CaptureConfig) -> VxResult<()> {
            if self.stage_audio {
                stage_pcm(&config.output_dir, config.session_id, 1);
            }
            *self.active.lock().await = Some(config);
            Ok(())
        }
        async fn stop(&self, _: Uuid) -> VxResult<CaptureArtifact> {
            self.active.lock().await.take();
            Err(VxError::Audio(
                "sync failed: no space left on device".into(),
            ))
        }
        async fn active_session(&self) -> Option<Uuid> {
            self.active.lock().await.as_ref().map(|c| c.session_id)
        }
        fn subscribe_levels(&self) -> broadcast::Receiver<AudioLevels> {
            broadcast::channel(1).1
        }
    }

    fn failing_state(stage_audio: bool) -> (Arc<AppState>, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("vx-rec-test-{}", Uuid::new_v4()));
        let paths = XdgPaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            recordings_dir: root.join("data/recordings"),
            config_file: root.join("config/config.json"),
            secrets_file: root.join("config/secrets.json"),
            db_file: root.join("data/vxscribe.db"),
        };
        let config = AppConfig {
            default_audio_format: AudioFormat::Wav,
            ..AppConfig::default()
        };
        let capturer = Arc::new(FailingStop {
            active: Mutex::new(None),
            stage_audio,
        });
        let state = AppState::new(
            paths,
            config,
            SecretStore::default(),
            Database::open_in_memory().unwrap(),
            capturer,
        );
        (Arc::new(state), root)
    }

    #[tokio::test]
    async fn a_failed_stop_salvages_the_staged_audio() {
        let (state, root) = failing_state(true);
        let id = start_recording(&state).await.unwrap();
        let meeting = stop_recording(&state).await.unwrap();
        assert_eq!(meeting.id, id);
        assert_eq!(meeting.status, MeetingStatus::Captured);
        assert!(hound::WavReader::open(meeting.audio_path.unwrap()).is_ok());
        assert_eq!(queued_transcribe(&state.db), vec![id]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_failed_stop_with_nothing_staged_fails_the_row_instead_of_leaving_it_recording() {
        let (state, root) = failing_state(false);
        let id = start_recording(&state).await.unwrap();
        assert!(stop_recording(&state).await.is_err());
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Failed);
        assert!(m.error_message.unwrap().contains("no space left"));
        let _ = std::fs::remove_dir_all(root);
    }
}

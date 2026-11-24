//! Desktop record/stop flow shared by the HTTP API, the KDE tray, and daemon shutdown.

use chrono::{DateTime, Utc};
use uuid::Uuid;
use vx_core::{
    AccountProfile, CaptureConfig, Database, JobKind, JobStatus, MeetingRecord, MeetingStatus,
    PipelineJob, VxError, VxResult,
};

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
pub fn enqueue_transcribe(db: &Database, meeting_id: Uuid) -> VxResult<()> {
    let now = Utc::now();
    db.enqueue_job(&PipelineJob {
        id: Uuid::new_v4(),
        meeting_id: Some(meeting_id),
        kind: JobKind::Transcribe,
        status: JobStatus::Queued,
        attempts: 0,
        max_attempts: 3,
        payload_json: "{}".into(),
        last_error: None,
        created_at: now,
        updated_at: now,
    })
}

fn config_snapshot(state: &AppState) -> VxResult<vx_core::AppConfig> {
    state
        .config
        .read()
        .map(|c| c.clone())
        .map_err(|_| VxError::Config("config lock poisoned".into()))
}

pub async fn start_recording(state: &AppState) -> VxResult<Uuid> {
    let _guard = state.record_lock.lock().await;
    if let Some(active) = state.capturer.active_session().await {
        return Err(VxError::InvalidInput(format!(
            "already recording session {active}"
        )));
    }
    let config = config_snapshot(state)?;
    let session_id = Uuid::new_v4();
    state
        .capturer
        .start(CaptureConfig {
            session_id,
            output_dir: state.paths.recordings_dir.clone(),
            sample_rate: config.sample_rate,
            format: config.default_audio_format,
            mic_source_override: None,
            monitor_source_override: None,
            auto_detect_speakerphone: config.auto_detect_speakerphone,
        })
        .await?;

    let now = Utc::now();
    let mut meeting = new_meeting(
        session_id,
        format!("Recording {}", now.format("%Y-%m-%d %H:%M UTC")),
        "desktop".into(),
        config.default_profile,
        now,
    );
    meeting.audio_format = Some(config.default_audio_format);
    // Capture is already running; a DB hiccup must not abort it, stop_recording re-creates the row.
    if let Err(err) = state.db.upsert_meeting(&meeting) {
        tracing::error!(error = %err, %session_id, "failed to persist recording row");
    }
    Ok(session_id)
}

pub async fn stop_recording(state: &AppState) -> VxResult<MeetingRecord> {
    let _guard = state.record_lock.lock().await;
    let session_id = state
        .capturer
        .active_session()
        .await
        .ok_or_else(|| VxError::InvalidInput("no active recording".into()))?;
    let artifact = state.capturer.stop(session_id).await?;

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
    meeting.updated_at = Utc::now();
    state.db.upsert_meeting(&meeting)?;
    enqueue_transcribe(&state.db, session_id)?;
    Ok(meeting)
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

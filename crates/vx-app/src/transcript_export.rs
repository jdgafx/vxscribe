//! Transcript downloads: `GET /api/meetings/{id}/transcript?format=md|txt` for any meeting, and
//! the document behind the extension's `GET /api/live/sessions/{id}/transcript`. Rendered from
//! the meeting's saved transcript, so a download never waits on the notes step or Drive.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Local, Utc};
use serde::Deserialize;
use uuid::Uuid;
use vx_core::{MeetingRecord, Transcript, VxError, VxResult};

use crate::pipeline::{TranscriptFormat, render_meeting_transcript};
use crate::server::{ApiError, ApiResult, AppState};

#[derive(Deserialize)]
pub struct FormatQuery {
    #[serde(default)]
    pub format: Option<String>,
}

/// The name set in Settings for the person recording (the microphone channel).
pub fn host_name(state: &AppState) -> Option<String> {
    state
        .config
        .read()
        .ok()
        .and_then(|c| c.host_name.clone())
        .filter(|n| !n.trim().is_empty())
}

/// Raw speaker id -> the name the transcript document shows for it (empty without a transcript).
pub fn speaker_labels(
    state: &AppState,
    meeting: &MeetingRecord,
) -> std::collections::BTreeMap<String, String> {
    use vx_providers::transcript_doc::{DEFAULT_HOST_NAME, is_think_out_loud, speaker_names};
    let Some(transcript) = meeting
        .transcript_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Transcript>(raw).ok())
    else {
        return Default::default();
    };
    let host = host_name(state);
    let think = is_think_out_loud(&meeting.source);
    let names = std::collections::HashMap::new();
    let labels = speaker_names(&transcript, host.as_deref(), &names);
    let mut out = std::collections::BTreeMap::new();
    for segment in &transcript.segments {
        out.entry(segment.speaker_id.clone()).or_insert_with(|| {
            if think {
                // As in the document: one person thinking aloud, however diarization split the voice.
                host.clone().unwrap_or_else(|| DEFAULT_HOST_NAME.to_owned())
            } else {
                labels[&segment.speaker_id].clone()
            }
        });
    }
    out
}

/// The meeting's saved transcript as a document, if it has one yet.
pub fn meeting_document(
    state: &AppState,
    meeting: &MeetingRecord,
    format: TranscriptFormat,
) -> VxResult<Option<String>> {
    let Some(raw) = meeting.transcript_json.as_deref() else {
        return Ok(None);
    };
    let transcript: Transcript = serde_json::from_str(raw)?;
    Ok(Some(document(state, meeting, &transcript, format)))
}

pub fn document(
    state: &AppState,
    meeting: &MeetingRecord,
    transcript: &Transcript,
    format: TranscriptFormat,
) -> String {
    render_meeting_transcript(
        meeting,
        transcript,
        &meeting.title,
        host_name(state).as_deref(),
        &[],
        None,
        format,
    )
}

/// `<title> <yyyy-mm-dd HHMM>.<ext>`, safe on every filesystem.
pub fn file_name(title: &str, started_at: DateTime<Utc>, format: TranscriptFormat) -> String {
    let stem: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim()
        .chars()
        .take(80)
        .collect();
    let stem = if stem.is_empty() {
        "Transcript".to_owned()
    } else {
        stem
    };
    format!(
        "{} {}.{}",
        stem,
        started_at.with_timezone(&Local).format("%Y-%m-%d %H%M"),
        format.extension()
    )
}

pub fn download(name: &str, format: TranscriptFormat, body: String) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, format.mime().to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        body,
    )
        .into_response()
}

pub async fn meeting_transcript_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<FormatQuery>,
) -> ApiResult<Response> {
    let format = TranscriptFormat::parse(q.format.as_deref())?;
    let id = Uuid::parse_str(&id).map_err(|_| VxError::InvalidInput("bad meeting id".into()))?;
    let meeting = state
        .db
        .get_meeting(id)?
        .ok_or_else(|| VxError::NotFound(format!("meeting {id}")))?;
    let body = meeting_document(&state, &meeting, format)?.ok_or_else(|| {
        ApiError::Vx(VxError::NotFound(format!(
            "meeting {id} has no transcript yet ({})",
            meeting.status.as_str()
        )))
    })?;
    Ok(download(
        &file_name(&meeting.title, meeting.started_at, format),
        format,
        body,
    ))
}

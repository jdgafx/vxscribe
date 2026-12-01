use std::path::Path;
use std::sync::{Arc, RwLock};

use axum::extract::multipart::Field;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Extension, Multipart, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use chrono::Utc;
use rust_embed::RustEmbed;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;
use vx_audio::PulseRuntimeProbe;
use vx_core::{
    AppConfig, AudioCapturer, AudioFormat, Database, MeetingRecord, MeetingStatus, SecretStore,
    VxError, XdgPaths,
};

use crate::auth::{Caller, require_caller};
use crate::{pairing, recording, settings};

#[derive(RustEmbed)]
#[folder = "../../ui/"]
struct EmbeddedUi;

/// Active meeting tab reported by the Chrome extension (bridges browsers without DevTools CDP).
#[derive(Debug, Clone)]
pub struct BrowserMeetingHint {
    pub app_name: String,
    pub tab_title: String,
    pub audible: bool,
    pub updated_at: std::time::Instant,
}

pub struct AppState {
    pub paths: XdgPaths,
    pub config: RwLock<AppConfig>,
    pub secrets: RwLock<SecretStore>,
    pub db: Database,
    pub capturer: Arc<dyn AudioCapturer>,
    /// Required (with a loopback peer and Host) for [`Caller::LocalOwner`].
    pub owner_token: String,
    /// Serializes start/stop so two clicks (UI + tray) cannot race the capturer.
    pub record_lock: tokio::sync::Mutex<()>,
    /// Per-recording STT vendor overrides (e.g. `local_whisper` for 1-click tray & auto-record).
    pub recording_stt_overrides:
        std::sync::Mutex<std::collections::HashMap<Uuid, vx_core::ProviderVendor>>,
    /// Latest browser meeting tab hint sent by the Chrome extension.
    pub browser_meeting_hint: std::sync::Mutex<Option<BrowserMeetingHint>>,
    /// Last Settings "Test" result per provider and capability (memory only; never holds keys).
    /// Idempotent upload ids being written right now (a retry racing its original gets 409).
    pub uploads_in_flight: std::sync::Mutex<std::collections::HashSet<Uuid>>,
    /// Why the last sign-in did not connect, for the account panel (`{message, admin_link}`).
    pub sign_in_problem: std::sync::Mutex<Option<serde_json::Value>>,
    /// The sign-in waiting for its browser tab: provider and its task, to replace or cancel it.
    pub sign_in_pending: std::sync::Mutex<Option<(String, tokio::task::AbortHandle)>>,
    /// Sign-in apps built into this binary (tests swap in their own).
    pub oauth_builtin: crate::accounts::BuiltinClients,
    /// Live sessions streamed from the Chrome extension (`/ws/live`).
    pub live: crate::live::LiveHub,
    pub provider_tests: std::sync::Mutex<
        std::collections::HashMap<
            (vx_core::ProviderVendor, vx_core::ModelCapability),
            serde_json::Value,
        >,
    >,
}

impl AppState {
    pub fn new(
        paths: XdgPaths,
        config: AppConfig,
        secrets: SecretStore,
        db: Database,
        capturer: Arc<dyn AudioCapturer>,
    ) -> Self {
        let owner_token = crate::auth::load_or_create_owner_token(&paths).unwrap_or_else(|err| {
            // Fail closed: nobody can act as the owner until the config dir is writable.
            tracing::error!(error = %err, "cannot save the owner token; the desktop UI is locked");
            uuid::Uuid::new_v4().to_string() + &uuid::Uuid::new_v4().to_string()
        });
        Self {
            owner_token,
            live: crate::live::LiveHub::new(&paths.data_dir),
            paths,
            config: RwLock::new(config),
            secrets: RwLock::new(secrets),
            db,
            capturer,
            record_lock: tokio::sync::Mutex::new(()),
            recording_stt_overrides: Default::default(),
            browser_meeting_hint: Default::default(),
            provider_tests: Default::default(),
            uploads_in_flight: Default::default(),
            sign_in_problem: Default::default(),
            sign_in_pending: Default::default(),
            oauth_builtin: crate::accounts::BuiltinClients::COMPILED,
        }
    }
}

/// `VxError` -> HTTP status with a JSON `{ "error": ... }` body (fail-closed, never 200).
pub enum ApiError {
    Vx(VxError),
    Forbidden(&'static str),
    Conflict(&'static str),
}

impl From<VxError> for ApiError {
    fn from(err: VxError) -> Self {
        Self::Vx(err)
    }
}

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        Self::Vx(VxError::Io(err))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let err = match self {
            Self::Forbidden(msg) => {
                return (StatusCode::FORBIDDEN, Json(json!({ "error": msg }))).into_response();
            }
            Self::Conflict(msg) => {
                return (StatusCode::CONFLICT, Json(json!({ "error": msg }))).into_response();
            }
            Self::Vx(err) => err,
        };
        let status = match &err {
            VxError::NotImplemented { .. } => StatusCode::NOT_IMPLEMENTED,
            VxError::InvalidInput(_) => StatusCode::BAD_REQUEST,
            VxError::Refused(_) => StatusCode::CONFLICT,
            VxError::NotFound(_) => StatusCode::NOT_FOUND,
            VxError::MissingCredential { .. } | VxError::Config(_) => {
                StatusCode::PRECONDITION_FAILED
            }
            VxError::Auth { .. } | VxError::Provider { .. } | VxError::Cloud { .. } => {
                StatusCode::BAD_GATEWAY
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(json!({ "error": err.to_string() }))).into_response()
    }
}

pub(crate) type ApiResult<T> = Result<T, ApiError>;

/// Phone call/voice recordings are small; 1 GiB leaves room for long meetings.
const MAX_UPLOAD_BYTES: usize = 1 << 30;

/// The containers Transcribe can send to STT. Anything else is refused at upload with a clear
/// error instead of being stored and failing later.
fn upload_format(ext: &str) -> Option<AudioFormat> {
    match ext {
        "flac" => Some(AudioFormat::Flac),
        "wav" => Some(AudioFormat::Wav),
        "ogg" | "opus" => Some(AudioFormat::OggOpus),
        "m4a" | "mp4" => Some(AudioFormat::M4a),
        "webm" => Some(AudioFormat::WebM),
        _ => None,
    }
}

/// Routes under `/api` and `/ws` require a [`Caller`] (loopback owner with the owner token, or a
/// paired device).
/// The UI shell and the APK download stay public so an unpaired phone can bootstrap.
pub fn build_router(state: Arc<AppState>) -> Router {
    let protected = Router::new()
        .route("/api/health", get(health_handler))
        .route("/api/meetings", get(list_meetings_handler))
        .route(
            "/api/meetings/{id}",
            get(get_meeting_handler).delete(delete_meeting_handler),
        )
        .route("/api/meetings/{id}/drive-copy", get(drive_copy_handler))
        .route(
            "/api/meetings/{id}/transcript",
            get(crate::transcript_export::meeting_transcript_handler),
        )
        .route("/api/meetings/{id}/retry", post(retry_meeting_handler))
        .route("/api/record/start", post(record_start_handler))
        .route("/api/record/stop", post(record_stop_handler))
        .route("/api/autodetect/browser", post(browser_meeting_hint_handler))
        .route("/api/models", get(list_models_handler))
        .route("/api/models/refresh", post(refresh_models_handler))
        .route("/api/pairing/qr", post(create_pairing_qr_handler))
        .route("/api/devices", get(list_devices_handler))
        .route("/api/devices/{id}", axum::routing::delete(revoke_device_handler))
        .route("/api/accounts", get(list_accounts_handler))
        .route(
            "/api/accounts/connect",
            post(connect_account_handler)
                .get(sign_in_status_handler)
                .delete(cancel_connect_handler),
        )
        .route("/api/accounts/connect/caldav", post(connect_caldav_handler))
        .route("/api/accounts/connect/ics", post(connect_ics_handler))
        .route(
            "/api/accounts/{id}",
            post(update_account_handler).delete(remove_account_handler),
        )
        .route(
            "/api/accounts/client",
            post(settings::save_oauth_client).delete(settings::remove_oauth_client),
        )
        .route(
            "/api/settings",
            get(settings::get_settings).post(settings::update_settings),
        )
        .route(
            "/api/providers/key",
            post(settings::save_key).delete(settings::remove_key),
        )
        .route("/api/providers/test", post(settings::test_provider))
        .route(
            "/api/providers/{vendor}/models",
            get(settings::provider_models),
        )
        .route("/api/providers/verify", post(settings::verify_key))
        .route(
            "/api/upload",
            post(upload_handler).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/ws/levels", get(levels_ws_handler))
        .route("/ws/live", get(crate::live::live_ws_handler))
        .route("/ws/live/watch", get(crate::live::watch_ws_handler))
        .route(
            "/api/live/sessions",
            get(crate::live::list_sessions_handler),
        )
        .route(
            "/api/live/sessions/{id}",
            get(crate::live::get_session_handler),
        )
        .route(
            "/api/live/sessions/{id}/transcript",
            get(crate::live::transcript_handler),
        )
        .route(
            "/api/live/sessions/{id}/finish",
            post(crate::live::finish_session_handler),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_caller,
        ));

    Router::new()
        .merge(protected)
        .route("/download/vxscribe.apk", get(download_apk_handler))
        .fallback(static_ui_handler)
        .with_state(state)
}

pub(crate) fn require_local_owner(caller: &Caller) -> ApiResult<()> {
    match caller {
        Caller::LocalOwner => Ok(()),
        Caller::Device(_) => Err(ApiError::Forbidden(
            "this action is only allowed from the desktop itself",
        )),
    }
}

async fn health_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> impl IntoResponse {
    let active_session = state.capturer.active_session().await;
    let secrets = state.secrets.read().map(|s| s.clone()).unwrap_or_default();
    let deepgram_ready = secrets
        .resolve_provider_key(vx_core::ProviderVendor::Deepgram)
        .is_some();
    let stt_vendor = state
        .config
        .read()
        .map(|c| c.default_stt_vendor)
        .unwrap_or(vx_core::ProviderVendor::Deepgram);
    let stt_ready = secrets.resolve_provider_key(stt_vendor).is_some();

    // For the phone's read-only "On your computer" card: how many accounts upload to Drive.
    let drive_accounts = state
        .db
        .list_accounts()
        .map(|a| a.iter().filter(|a| a.drive_enabled).count())
        .unwrap_or(0);
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "caller": match caller { Caller::LocalOwner => "local", Caller::Device(_) => "device" },
        "device_name": match &caller { Caller::Device(d) => Some(d.device_name.clone()), Caller::LocalOwner => None },
        "drive_accounts": drive_accounts,
        "recording_active": active_session.is_some(),
        "active_session_id": active_session,
        "deepgram_key_ready": deepgram_ready,
        "stt_vendor": stt_vendor,
        "stt_key_ready": stt_ready,
        "audio_runtime": PulseRuntimeProbe::probe(),
    }))
}

/// The library list; transcripts (megabytes for a long meeting) only come with one meeting.
async fn list_meetings_handler(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<Vec<MeetingRecord>>> {
    let mut meetings = state.db.list_meetings(100)?;
    for m in &mut meetings {
        m.transcript_json = None;
    }
    Ok(Json(meetings))
}

fn find_meeting(state: &AppState, id: &str) -> ApiResult<MeetingRecord> {
    let id = Uuid::parse_str(id).map_err(|_| VxError::InvalidInput("bad meeting id".into()))?;
    Ok(state
        .db
        .get_meeting(id)?
        .ok_or_else(|| VxError::NotFound(format!("meeting {id}")))?)
}

/// The meeting, plus `speaker_labels`: each raw speaker id in its transcript and the name the
/// transcript export gives it (Settings › Your name for the microphone, "Remote n", "Speaker n"),
/// so the meeting page (desktop or phone) never shows "Channel 0".
async fn get_meeting_handler(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let meeting = find_meeting(&state, &id)?;
    let labels = crate::transcript_export::speaker_labels(&state, &meeting);
    let mut value = serde_json::to_value(&meeting).map_err(VxError::from)?;
    value["speaker_labels"] = json!(labels);
    Ok(Json(value))
}

/// Drive as the connected accounts' tokens reach it (the same one the pipeline publishes with).
fn drive_for(state: &Arc<AppState>) -> Arc<dyn vx_core::DrivePublisher> {
    crate::pipeline::Pipeline {
        state: state.clone(),
        stt: None,
        llm: None,
        calendar: None,
        drive: None,
    }
    .drive()
}

/// For the delete confirmation: is there a Drive copy, and may VXScribe trash it.
async fn drive_copy_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<crate::meetings::DriveCopy>> {
    // The desktop and a paired phone alike (the same app on both).
    let _ = &caller;
    let meeting = find_meeting(&state, &id)?;
    let drive = drive_for(&state);
    Ok(Json(
        crate::meetings::drive_copy(&state, drive.as_ref(), &meeting).await,
    ))
}

#[derive(serde::Deserialize)]
struct DeleteOptions {
    /// `trash`: also move the Drive copy to Drive's trash.
    drive: Option<String>,
}

async fn delete_meeting_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(options): axum::extract::Query<DeleteOptions>,
) -> ApiResult<Json<crate::meetings::Deleted>> {
    // The desktop and a paired phone alike (the same app on both).
    let _ = &caller;
    let id = find_meeting(&state, &id)?.id;
    let drive = drive_for(&state);
    let trash_drive = options.drive.as_deref() == Some("trash");
    Ok(Json(
        crate::meetings::delete_meeting(&state, drive.as_ref(), id, trash_drive).await?,
    ))
}

/// Re-queue a failed meeting at the first step it is missing (transcript, notes, Drive).
/// Press Retry as the desktop owner (pipeline tests).
#[cfg(test)]
pub async fn retry_for_test(state: &Arc<AppState>, id: Uuid) -> Result<MeetingRecord, String> {
    retry_meeting_handler(
        State(state.clone()),
        Extension(Caller::LocalOwner),
        axum::extract::Path(id.to_string()),
    )
    .await
    .map(|Json(m)| m)
    .map_err(|e| format!("{:?}", e.into_response().status()))
}

async fn retry_meeting_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<MeetingRecord>> {
    // The desktop and a paired phone alike (the same app on both).
    let _ = &caller;
    let mut meeting = find_meeting(&state, &id)?;
    // Checked before anything is saved, so a half-done delete keeps its status and message.
    if state.db.meeting_being_deleted(meeting.id)? {
        return Err(VxError::Refused(
            "This meeting is being deleted. Press Delete again to finish.".into(),
        )
        .into());
    }
    use vx_core::JobKind;
    // A think-out-loud session filed without a write-up (no notes model then): write it up now.
    let needs_write_up = meeting.status == MeetingStatus::Completed
        && vx_providers::transcript_doc::is_think_out_loud(&meeting.source)
        && meeting.transcript_json.is_some()
        && meeting
            .summary_md
            .as_deref()
            .is_some_and(|md| md.contains(vx_providers::think::NO_WRITE_UP_HEADING));
    let local_only = meeting.status == MeetingStatus::Completed
        && meeting.drive_folder_url.is_none()
        && meeting.folder_name.is_some()
        && !needs_write_up;
    if meeting.status != MeetingStatus::Failed && !local_only && !needs_write_up {
        return Err(ApiError::Conflict("only a failed meeting can be retried"));
    }
    let (kind, payload, status) = if needs_write_up {
        (JobKind::Summarize, "{}".into(), MeetingStatus::Summarizing)
    } else if local_only {
        // Saved here only: route again now that an account may be connected, then upload.
        let accounts = state.db.list_accounts()?;
        let route = {
            let c = state.config.read().unwrap();
            vx_cloud::AccountRouter::new(c.work_domains.clone(), c.default_profile)
        }
        .resolve(&accounts, None, meeting.target_account_id);
        let Some(target) = route.target_account_id else {
            return Err(ApiError::Conflict(crate::pipeline::local_only_reason(
                &accounts,
            )));
        };
        meeting.target_account_id = Some(target);
        meeting.profile = route.profile;
        (
            JobKind::PublishDrive,
            "{}".into(),
            MeetingStatus::Publishing,
        )
    } else if meeting.transcript_json.is_none() {
        if let Some(why) = cut_off_recording(&meeting) {
            return Err(VxError::InvalidInput(why).into());
        }
        let payload = json!({ "layout": recording::assumed_layout(&meeting) }).to_string();
        (JobKind::Transcribe, payload, MeetingStatus::Captured)
    } else if meeting.folder_name.is_none()
        || meeting.target_account_id.is_none()
        || meeting.drive_folder_url.is_some()
    {
        // shortcut: the matched calendar event is not stored, so retried notes have no invite
        // context; keep the event on the meeting record when that matters.
        (JobKind::Summarize, "{}".into(), MeetingStatus::Summarizing)
    } else {
        (
            JobKind::PublishDrive,
            "{}".into(),
            MeetingStatus::Publishing,
        )
    };
    meeting.status = status;
    meeting.error_message = None;
    meeting.updated_at = Utc::now();
    state.db.upsert_meeting(&meeting)?;
    crate::pipeline::enqueue(&state.db, meeting.id, kind, payload)?;
    tracing::info!(meeting_id = %meeting.id, kind = kind.as_str(), "meeting retry queued");
    meeting.transcript_json = None;
    Ok(Json(meeting))
}

#[derive(serde::Deserialize, Default)]
struct RecordStart {
    /// `"think"`: Think out loud (microphone only, written up as ideas and tasks).
    #[serde(default)]
    kind: Option<String>,
    /// Use free local Whisper transcription for this recording.
    #[serde(default)]
    free_local: Option<bool>,
}

async fn record_start_handler(
    State(state): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    // No body (the tray, older UIs) starts an ordinary recording.
    let parsed = if body.iter().all(u8::is_ascii_whitespace) {
        RecordStart::default()
    } else {
        serde_json::from_slice::<RecordStart>(&body)
            .map_err(|e| VxError::InvalidInput(format!("bad record request: {e}")))?
    };
    let kind = parsed.kind;
    let use_local = parsed.free_local == Some(true);
    let session_id = match (kind.as_deref(), use_local) {
        (None | Some("" | "meeting"), true) => {
            recording::start_recording_local(&state, "Dashboard (Free Local)").await?
        }
        (None | Some("" | "meeting"), false) => recording::start_recording(&state).await?,
        (Some("think"), true) => {
            recording::start_think_out_loud_local(&state, "Dashboard Think Out Loud (Free Local)")
                .await?
        }
        (Some("think"), false) => recording::start_think_out_loud(&state).await?,
        (Some(other), _) => {
            return Err(VxError::InvalidInput(format!(
                "unknown recording kind {other:?}: use \"think\" or leave it out"
            ))
            .into());
        }
    };
    Ok(
        Json(json!({ "session_id": session_id, "kind": kind.unwrap_or_else(|| "meeting".into()) }))
            .into_response(),
    )
}

#[derive(serde::Deserialize)]
struct BrowserTabHint {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    audible: bool,
}

#[derive(serde::Deserialize)]
struct BrowserHintRequest {
    #[serde(default)]
    tabs: Vec<BrowserTabHint>,
}

async fn browser_meeting_hint_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<BrowserHintRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require_local_owner(&caller)?;
    let matched = req.tabs.into_iter().find_map(|tab| {
        let app = vx_audio::detector::classify_browser_tab(&tab.title, &tab.url)?;
        Some((app.to_owned(), tab))
    });
    if let Ok(mut slot) = state.browser_meeting_hint.lock() {
        *slot = matched.as_ref().map(|(app, tab)| BrowserMeetingHint {
            app_name: app.clone(),
            tab_title: if tab.title.trim().is_empty() {
                app.clone()
            } else {
                tab.title.trim().to_owned()
            },
            audible: tab.audible,
            updated_at: std::time::Instant::now(),
        });
    }
    Ok(Json(json!({
        "detected": matched.as_ref().map(|(app, _)| app),
    })))
}

async fn record_stop_handler(State(state): State<Arc<AppState>>) -> ApiResult<Json<MeetingRecord>> {
    Ok(Json(recording::stop_recording(&state).await?))
}

async fn list_models_handler(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    Ok(Json(state.db.list_cached_models(None)?).into_response())
}

async fn refresh_models_handler(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let secrets = state
        .secrets
        .read()
        .map_err(|_| VxError::Config("secret store lock poisoned".into()))?
        .clone();
    let manager = vx_providers::ProviderCatalogManager::new();
    let reports = manager.refresh_all_configured(&state.db, &secrets).await?;
    Ok(Json(reports).into_response())
}

async fn create_pairing_qr_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<Json<pairing::PairingBundle>> {
    require_local_owner(&caller)?;
    let base_url = {
        let config = state
            .config
            .read()
            .map_err(|_| VxError::Config("config lock poisoned".into()))?;
        pairing::pairing_base_url(&config)?
    };
    // Over HTTPS the phone uses the web app (installed from Chrome); otherwise the APK.
    let (name, platform) = if base_url.starts_with("https://") {
        ("Phone (web app)", "phone")
    } else {
        ("Android Companion", "android")
    };
    Ok(Json(pairing::issue_device_pairing(
        &state.db, name, platform, &base_url,
    )?))
}

/// Unpair: the desktop revokes any paired phone (`/api/devices/<id>`); a phone forgets itself
/// (`/api/devices/self`). The token stops working at once; pairing again issues a new one.
async fn revoke_device_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Response> {
    let id = match (&caller, id.as_str()) {
        (Caller::Device(d), "self") => d.id,
        (Caller::Device(_), _) => {
            return Err(ApiError::Forbidden(
                "a phone can only unpair itself (/api/devices/self)",
            ));
        }
        (Caller::LocalOwner, raw) => {
            Uuid::parse_str(raw).map_err(|_| VxError::InvalidInput("bad device id".into()))?
        }
    };
    let revoked = state.db.revoke_paired_device(id)?;
    tracing::info!(device_id = %id, revoked, "paired device unpaired");
    Ok(Json(json!({ "id": id, "revoked": revoked })).into_response())
}

async fn list_devices_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<Response> {
    require_local_owner(&caller)?;
    let devices: Vec<_> = state
        .db
        .list_paired_devices()?
        .into_iter()
        .map(|d| {
            json!({
                "id": d.id, "device_name": d.device_name, "platform": d.platform,
                "created_at": d.created_at, "last_seen_at": d.last_seen_at, "revoked_at": d.revoked_at,
            })
        })
        .collect();
    Ok(Json(devices).into_response())
}

/// Account metadata only; tokens live in secrets.json. `full_drive_access` marks a Google sign-in
/// made before VXScribe narrowed Drive to `drive.file`: it still works, with access to all of Drive.
async fn list_accounts_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<Json<Vec<serde_json::Value>>> {
    require_local_owner(&caller)?;
    let secrets = SecretStore::load(&state.paths)?;
    let mut out = Vec::new();
    for account in state.db.list_accounts()? {
        let full_drive = secrets
            .get_oauth_token(&account.id.to_string())
            .and_then(|t| t.scope.as_deref())
            .is_some_and(|s| {
                s.split_whitespace()
                    .any(|s| s == "https://www.googleapis.com/auth/drive")
            });
        let mut row = serde_json::to_value(&account).map_err(VxError::from)?;
        row["full_drive_access"] = json!(full_drive);
        out.push(row);
    }
    Ok(Json(out))
}

/// Whether a sign-in is waiting for its tab, and the last one that did not connect and why
/// (`null` once one connects or a new one starts).
async fn sign_in_status_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<Json<serde_json::Value>> {
    require_local_owner(&caller)?;
    Ok(Json(crate::accounts::sign_in_status(&state)))
}

async fn cancel_connect_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<Json<serde_json::Value>> {
    require_local_owner(&caller)?;
    crate::accounts::cancel_connect(&state);
    Ok(Json(crate::accounts::sign_in_status(&state)))
}

#[derive(serde::Deserialize)]
struct ConnectRequest {
    provider: String,
}

/// Starts a PKCE loopback sign-in and returns the provider's consent URL for the UI to open.
#[derive(serde::Deserialize)]
struct ConnectCaldavRequest {
    email: String,
    password: String,
    #[serde(default)]
    caldav_url: Option<String>,
}

async fn connect_caldav_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<ConnectCaldavRequest>,
) -> ApiResult<Json<vx_core::ConnectedAccount>> {
    require_local_owner(&caller)?;
    let acct = crate::accounts::connect_caldav(
        &state,
        &req.email,
        &req.password,
        req.caldav_url.as_deref(),
    )
    .await?;
    tracing::info!(account_id = %acct.id, "Apple iCloud / CalDAV account connected");
    Ok(Json(acct))
}

#[derive(serde::Deserialize)]
struct ConnectIcsRequest {
    #[serde(default)]
    label: Option<String>,
    url: String,
}

async fn connect_ics_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<ConnectIcsRequest>,
) -> ApiResult<Json<vx_core::ConnectedAccount>> {
    require_local_owner(&caller)?;
    let acct = crate::accounts::connect_ics(&state, req.label.as_deref(), &req.url).await?;
    tracing::info!(account_id = %acct.id, "ICS calendar feed connected");
    Ok(Json(acct))
}

async fn connect_account_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<ConnectRequest>,
) -> ApiResult<Response> {
    require_local_owner(&caller)?;
    let mut admin_link = None;
    let started = match crate::accounts::provider_config(&req.provider, &state) {
        Ok(config) => {
            // Microsoft can stop a person on its own "needs admin approval" page and never come
            // back, so the panel shows the admin link while it waits.
            if config.kind == vx_core::CloudAccountKind::Microsoft365 {
                admin_link = Some(vx_cloud::oauth::microsoft_admin_consent_url(&config));
            }
            crate::accounts::begin_connect(state, config).await
        }
        Err(err) => Err(err),
    };
    match started {
        Ok(auth_url) => {
            Ok(Json(json!({ "auth_url": auth_url, "admin_link": admin_link })).into_response())
        }
        Err(err) => {
            tracing::warn!(provider = %req.provider, error = %err, "sign-in could not start");
            if let VxError::MissingCredential { detail, .. } = &err {
                // Shown as-is under the Connect buttons: the plain sentence, no error prefix.
                let body = Json(json!({ "error": detail }));
                return Ok((StatusCode::PRECONDITION_FAILED, body).into_response());
            }
            Err(err.into())
        }
    }
}

/// What the account list can change: read this calendar, upload meetings to this Drive, and
/// whether its meetings count as Work or Personal.
#[derive(serde::Deserialize)]
struct AccountChange {
    calendar_enabled: Option<bool>,
    drive_enabled: Option<bool>,
    profile: Option<vx_core::AccountProfile>,
}

async fn update_account_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
    Json(req): Json<AccountChange>,
) -> ApiResult<Json<vx_core::ConnectedAccount>> {
    require_local_owner(&caller)?;
    let mut acct = state
        .db
        .list_accounts()?
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| VxError::NotFound(format!("account {id}")))?;
    if let Some(on) = req.calendar_enabled {
        acct.calendar_enabled = on;
    }
    if let Some(on) = req.drive_enabled {
        let google = matches!(
            acct.kind,
            vx_core::CloudAccountKind::GooglePersonal | vx_core::CloudAccountKind::GoogleWorkspace
        );
        if on && !google {
            return Err(VxError::InvalidInput(
                "only Google accounts can receive meeting uploads (Google Drive)".into(),
            )
            .into());
        }
        acct.drive_enabled = on;
    }
    if let Some(profile) = req.profile {
        acct.profile = profile;
    }
    state.db.upsert_account(&acct)?;
    tracing::info!(account_id = %id, calendar = acct.calendar_enabled, uploads = acct.drive_enabled, profile = acct.profile.as_str(), "account settings changed");
    Ok(Json(acct))
}

async fn remove_account_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
) -> ApiResult<Response> {
    require_local_owner(&caller)?;
    let note = crate::accounts::remove_account(&state, id).await?;
    tracing::info!(account_id = %id, "account removed");
    Ok(Json(json!({ "removed": id, "note": note })).into_response())
}

/// With an `Idempotency-Key`, the (caller, key) scope that, with the body's SHA-256, names the
/// meeting: a retry whose first attempt was stored (but whose response was lost) gets the same
/// meeting back, while a different recording that happens to reuse the key gets its own.
fn idempotency_scope(
    caller: &Caller,
    headers: &axum::http::HeaderMap,
) -> ApiResult<Option<String>> {
    let Some(key) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let key = key
        .to_str()
        .ok()
        .filter(|k| {
            (1..=200).contains(&k.len())
                && k.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        })
        .ok_or_else(|| {
            VxError::InvalidInput("Idempotency-Key must be 1-200 of A-Z a-z 0-9 . _ : -".into())
        })?;
    let scope = match caller {
        Caller::LocalOwner => "owner".to_string(),
        Caller::Device(d) => d.id.to_string(),
    };
    Ok(Some(format!("vx-upload\n{scope}\n{key}")))
}

fn derived_id(seed: &str) -> Uuid {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(seed);
    let bytes: [u8; 16] = digest[..16].try_into().expect("sha256 is 32 bytes");
    uuid::Builder::from_sha1_bytes(bytes).into_uuid()
}

/// When the phone recorded the call (`X-Recording-Start` / `X-Recording-End`, Unix ms), so the
/// calendar match uses the call, not the upload. Implausible values are ignored, never refused:
/// a refused upload is a lost recording.
fn recorded_interval(
    headers: &axum::http::HeaderMap,
    now: chrono::DateTime<Utc>,
) -> Option<(chrono::DateTime<Utc>, chrono::DateTime<Utc>)> {
    let at = |name: &str| {
        let ms = headers
            .get(name)?
            .to_str()
            .ok()?
            .trim()
            .parse::<i64>()
            .ok()?;
        chrono::DateTime::from_timestamp_millis(ms)
    };
    let interval = at("x-recording-start").zip(at("x-recording-end"));
    let plausible = interval.filter(|(start, end)| {
        start <= end
            && *end <= now + chrono::TimeDelta::minutes(5)
            && *end - *start <= chrono::TimeDelta::days(1)
            && *start >= now - chrono::TimeDelta::days(3650)
    });
    if plausible.is_none() && headers.contains_key("x-recording-end") {
        tracing::warn!("ignoring implausible recording times; using the upload time");
    }
    plausible
}

/// Removes an upload id from [`AppState::uploads_in_flight`] however the handler returns.
struct InFlight<'a>(&'a AppState, Uuid);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Ok(mut set) = self.0.uploads_in_flight.lock() {
            set.remove(&self.1);
        }
    }
}

/// Multipart `file` field from the Android watcher/recorder (or desktop drag-drop). The stored
/// name is server-generated; the client filename is only used for its extension and a title.
async fn upload_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    headers: axum::http::HeaderMap,
    mut multipart: Multipart,
) -> ApiResult<Json<MeetingRecord>> {
    let scope = idempotency_scope(&caller, &headers)?;
    // Keyed before the body is read, so a retry racing its still-running original gets 409.
    let guard = scope.as_deref().map_or_else(Uuid::new_v4, derived_id);
    let fresh = state
        .uploads_in_flight
        .lock()
        .map_err(|_| VxError::Config("upload lock poisoned".into()))?
        .insert(guard);
    if !fresh {
        return Err(ApiError::Conflict(
            "this upload is still being received; retry shortly",
        ));
    }
    let _in_flight = InFlight(&state, guard);
    let bad = |e: axum::extract::multipart::MultipartError| VxError::InvalidInput(e.to_string());
    while let Some(field) = multipart.next_field().await.map_err(bad)? {
        if field.name() != Some("file") {
            continue;
        }
        let file_name = field.file_name().unwrap_or_default().to_string();
        let ext = Path::new(&file_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let format = upload_format(&ext).ok_or_else(|| {
            VxError::InvalidInput(format!(
                "unsupported audio file {file_name:?}: upload FLAC, WAV, Ogg/Opus, WebM, M4A or MP4"
            ))
        })?;

        tokio::fs::create_dir_all(&state.paths.recordings_dir).await?;
        // Named by the in-flight id, so the startup sweep can tell an abandoned one from this.
        let staging = state
            .paths
            .recordings_dir
            .join(format!(".upload-{guard}.partial"));
        let written = match write_field(field, &staging).await {
            Ok((0, _)) => Err(VxError::InvalidInput("uploaded file is empty".into()).into()),
            other => other,
        };
        let (byte_size, digest) = match written {
            Ok(written) => written,
            Err(err) => {
                let _ = tokio::fs::remove_file(&staging).await;
                return Err(err);
            }
        };
        let id = scope
            .as_deref()
            .map_or_else(Uuid::new_v4, |s| derived_id(&format!("{s}\n{digest}")));
        if let Some(existing) = state.db.get_meeting(id)? {
            // A retry of an upload already stored; re-queue it if a crash lost its job.
            let _ = tokio::fs::remove_file(&staging).await;
            if existing.status == MeetingStatus::Captured
                && !state.db.has_open_job(id, vx_core::JobKind::Transcribe)?
            {
                recording::enqueue_transcribe(&state.db, id, vx_core::ChannelLayout::MonoExternal)?;
            }
            return Ok(Json(existing));
        }
        let path = state.paths.recordings_dir.join(format!("{id}.{ext}"));
        if let Err(err) = tokio::fs::rename(&staging, &path).await {
            let _ = tokio::fs::remove_file(&staging).await;
            return Err(err.into());
        }

        let source = match &caller {
            Caller::LocalOwner => "upload".to_string(),
            Caller::Device(d) => format!("{}:{}", d.platform, d.device_name),
        };
        // `X-VX-Kind: think` (the phone app's Think out loud): written up, not noted.
        let think = headers
            .get("x-vx-kind")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|k| k.trim().eq_ignore_ascii_case("think"));
        let source = if think {
            format!(
                "{}{source}",
                vx_providers::transcript_doc::SOURCE_THINK_PREFIX
            )
        } else {
            source
        };
        let stem = Path::new(&file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Uploaded recording");
        let title: String = stem.chars().filter(|c| !c.is_control()).take(120).collect();
        let profile = state
            .config
            .read()
            .map_err(|_| VxError::Config("config lock poisoned".into()))?
            .default_profile;

        let now = Utc::now();
        let recorded = recorded_interval(&headers, now);
        let (started_at, ended_at) = recorded.unwrap_or((now, now));
        let mut meeting = recording::new_meeting(id, title, source, profile, started_at);
        meeting.status = MeetingStatus::Captured;
        meeting.audio_path = Some(path);
        meeting.audio_format = Some(format);
        meeting.ended_at = Some(ended_at);
        meeting.duration_ms = recorded.map(|(s, e)| (e - s).num_milliseconds().unsigned_abs());
        meeting.updated_at = now;
        if let Some(why) = cut_off_recording(&meeting) {
            // Accepted (2xx) so the phone stops retrying: the file is kept here, as sent.
            meeting.status = MeetingStatus::Failed;
            meeting.error_message = Some(why);
            state.db.upsert_meeting(&meeting)?;
            tracing::warn!(meeting_id = %id, byte_size, "uploaded recording was cut off before it was saved; kept, not transcribed");
            return Ok(Json(meeting));
        }
        state.db.upsert_meeting(&meeting)?;
        recording::enqueue_transcribe(&state.db, id, vx_core::ChannelLayout::MonoExternal)?;
        tracing::info!(meeting_id = %id, byte_size, "ingested uploaded recording");
        return Ok(Json(meeting));
    }
    Err(VxError::InvalidInput("multipart field `file` missing".into()).into())
}

/// Why a meeting's MP4/M4A audio cannot be transcribed, when the recording was cut off (an older
/// phone recording killed mid-way never got its index).
fn cut_off_recording(meeting: &MeetingRecord) -> Option<String> {
    let path = meeting.audio_path.as_deref()?;
    let cut = matches!(meeting.audio_format, Some(AudioFormat::M4a))
        && vx_audio::mp4_is_cut_off(path).unwrap_or(false);
    cut.then(|| {
        format!(
            "This recording was cut off before the phone finished saving it (an older .m4a phone recording that was interrupted), so it cannot be played or transcribed. The file is kept as received at {}.",
            path.display()
        )
    })
}

/// Streams the field to `path` (synced) and returns its size and SHA-256 (lowercase hex).
async fn write_field(mut field: Field<'_>, path: &Path) -> ApiResult<(u64, String)> {
    use sha2::Digest;
    let mut file = tokio::fs::File::create(path).await?;
    let mut hasher = sha2::Sha256::new();
    let mut written = 0u64;
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|e| VxError::InvalidInput(e.to_string()))?
    {
        file.write_all(&chunk).await?;
        hasher.update(&chunk);
        written += chunk.len() as u64;
    }
    file.sync_all().await?;
    Ok((written, format!("{:x}", hasher.finalize())))
}

async fn levels_ws_handler(State(state): State<Arc<AppState>>, ws: WebSocketUpgrade) -> Response {
    // Browsers drop the socket unless one offered subprotocol is selected.
    ws.protocols([crate::auth::WS_PROTOCOL])
        .on_upgrade(move |socket| stream_levels(state, socket))
}

async fn stream_levels(state: Arc<AppState>, mut socket: WebSocket) {
    let mut levels = state.capturer.subscribe_levels();
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            level = levels.recv() => match level {
                Ok(level) => {
                    let Ok(text) = serde_json::to_string(&level) else { continue };
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
        }
    }
}

async fn download_apk_handler(State(state): State<Arc<AppState>>) -> Response {
    let apk_path = state
        .config
        .read()
        .ok()
        .and_then(|c| c.android_apk_path.clone())
        .unwrap_or_else(|| state.paths.data_dir.join("vxscribe.apk"));

    match tokio::fs::read(&apk_path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    "application/vnd.android.package-archive",
                ),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"vxscribe.apk\"",
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "vxscribe.apk not built yet; see android/README.md" })),
        )
            .into_response(),
    }
}

async fn static_ui_handler(uri: Uri) -> Response {
    let raw_path = uri.path().trim_start_matches('/');
    if raw_path.starts_with("api/") || raw_path.starts_with("ws/") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown endpoint" })),
        )
            .into_response();
    }
    let path = if raw_path.is_empty() {
        "index.html"
    } else {
        raw_path
    };

    if let Some(file) = EmbeddedUi::get(path) {
        let mime = mime_guess::from_path(path).first_or_octet_stream();
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, mime.as_ref())],
            file.data.into_owned(),
        )
            .into_response();
    }

    if let Some(index) = EmbeddedUi::get("index.html") {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            index.data.into_owned(),
        )
            .into_response();
    }

    (StatusCode::NOT_FOUND, "UI assets missing").into_response()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::net::SocketAddr;
    use std::path::PathBuf;

    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    pub(crate) async fn spawn_app() -> (SocketAddr, Arc<AppState>, PathBuf) {
        let (state, root) = crate::test_support::test_state();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, state, root)
    }

    pub(crate) async fn send(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &str,
        body: &[u8],
    ) -> (u16, String) {
        let mut raw = format!(
            "{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n",
            body.len()
        )
        .into_bytes();
        raw.extend_from_slice(body);
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(&raw).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).into_owned();
        (text[9..12].parse().unwrap(), text)
    }

    /// The desktop browser: loopback Host plus the owner token (`test_support::OWNER_TOKEN`).
    pub(crate) const LOCAL: &str = "Host: 127.0.0.1:47821\r\nAuthorization: Bearer test-owner-token-0123456789abcdefghijklmnopqrstuvwxyz\r\n";
    const REMOTE: &str = "Host: desktop.example.ts.net\r\n";

    pub(crate) fn multipart(file_name: &str, bytes: &[u8]) -> (String, Vec<u8>) {
        let mut body = format!(
            "--XBOUNDARY\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n--XBOUNDARY--\r\n");
        (
            "Content-Type: multipart/form-data; boundary=XBOUNDARY\r\n".into(),
            body,
        )
    }

    #[tokio::test]
    async fn ui_is_public_and_api_is_gated() {
        let (addr, state, root) = spawn_app().await;

        let (status, body) = send(addr, "GET", "/", REMOTE, b"").await;
        assert_eq!(status, 200);
        assert!(body.contains("<title>VXScribe</title>"));

        let (status, body) = send(addr, "GET", "/api/health", LOCAL, b"").await;
        assert_eq!(status, 200);
        assert!(body.contains("\"caller\":\"local\""));

        assert_eq!(send(addr, "GET", "/api/health", REMOTE, b"").await.0, 401);
        // Another local account reaches loopback with a loopback Host, but has no owner token.
        let other_user = "Host: 127.0.0.1:47821\r\n";
        for (method, path) in [("GET", "/api/meetings"), ("POST", "/api/record/start")] {
            assert_eq!(
                send(addr, method, path, other_user, b"").await.0,
                401,
                "{path}"
            );
        }
        let wrong = format!(
            "{other_user}Authorization: Bearer {}x\r\n",
            &crate::test_support::OWNER_TOKEN[1..]
        );
        assert_eq!(send(addr, "GET", "/api/meetings", &wrong, b"").await.0, 401);
        // The owner token alone is not enough from a remote peer's Host (tailscale serve).
        let remote_owner = format!(
            "{REMOTE}Authorization: Bearer {}\r\n",
            crate::test_support::OWNER_TOKEN
        );
        assert_eq!(
            send(addr, "GET", "/api/meetings", &remote_owner, b"")
                .await
                .0,
            401
        );
        let csrf = format!("{LOCAL}Origin: https://evil.example\r\n");
        assert_eq!(
            send(addr, "POST", "/api/record/start", &csrf, b"").await.0,
            401
        );
        let proxied = format!("{LOCAL}X-Forwarded-For: 100.117.229.103\r\n");
        assert_eq!(
            send(addr, "GET", "/api/meetings", &proxied, b"").await.0,
            401
        );
        assert_eq!(send(addr, "GET", "/ws/levels", REMOTE, b"").await.0, 401);
        let ws = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
                  Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nOrigin: http://127.0.0.1:47821\r\n";
        // The reusable token never rides in the URL (access logs, proxies, devtools keep it).
        let in_url = format!("/ws/levels?token={}", crate::test_support::OWNER_TOKEN);
        assert_eq!(
            send(addr, "GET", &in_url, &format!("{other_user}{ws}"), b"")
                .await
                .0,
            401
        );
        // Browsers cannot set headers on a WebSocket; the UI offers the token as a subprotocol.
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let handshake = format!(
            "GET /ws/levels HTTP/1.1\r\n{other_user}{ws}Sec-WebSocket-Protocol: vx-levels, vx-bearer.{}\r\n\r\n",
            crate::test_support::OWNER_TOKEN
        );
        stream.write_all(handshake.as_bytes()).await.unwrap();
        let mut head = vec![0u8; 512];
        let n = stream.read(&mut head).await.unwrap();
        let head = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 101"), "{head}");
        assert!(
            head.contains("sec-websocket-protocol: vx-levels\r\n"),
            "{head}"
        );
        assert!(!head.contains(&crate::test_support::OWNER_TOKEN.to_ascii_lowercase()));
        assert_eq!(send(addr, "GET", "/api/nope", LOCAL, b"").await.0, 404);

        // Record start/stop drives the capturer (a fake here, so tests never open the mic)
        // and queues a Transcribe job carrying the capture's channel layout.
        assert_eq!(
            send(addr, "POST", "/api/record/stop", LOCAL, b"").await.0,
            400
        );
        assert_eq!(
            send(addr, "POST", "/api/record/start", LOCAL, b"").await.0,
            200
        );
        let (status, body) = send(addr, "POST", "/api/record/stop", LOCAL, b"").await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"status\":\"captured\""), "{body}");
        let job = state
            .db
            .claim_next_job()
            .unwrap()
            .expect("transcribe job queued");
        assert_eq!(job.kind, vx_core::JobKind::Transcribe);
        assert!(job.payload_json.contains("stereo_mic_left_monitor_right"));
        // Pairing refuses to embed the loopback bind address.
        assert_eq!(
            send(addr, "POST", "/api/pairing/qr", LOCAL, b"").await.0,
            412
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_phone_can_unpair_itself_and_the_desktop_can_unpair_any_phone() {
        let (addr, state, _root) = spawn_app().await;
        let token_of = |b: &pairing::PairingBundle| {
            let data = b.pairing_uri.strip_prefix("vxscribe://pair?data=").unwrap();
            let p: serde_json::Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(data).unwrap()).unwrap();
            p["token"].as_str().unwrap().to_owned()
        };
        let url = "https://desk.example-tailnet.ts.net:8443";
        let a = pairing::issue_device_pairing(&state.db, "Phone A", "phone", url).unwrap();
        let b = pairing::issue_device_pairing(&state.db, "Phone B", "phone", url).unwrap();
        let auth = |t: &str| format!("{REMOTE}Authorization: Bearer {t}\r\n");
        let (ta, tb) = (auth(&token_of(&a)), auth(&token_of(&b)));

        let (status, body) = send(addr, "GET", "/api/health", &ta, b"").await;
        assert_eq!(status, 200);
        assert!(body.contains("\"device_name\":\"Phone A\""), "{body}");
        assert!(body.contains("\"drive_accounts\":0"), "{body}");

        // A phone cannot unpair another phone, only itself.
        let other = format!("/api/devices/{}", b.device_id);
        assert_eq!(send(addr, "DELETE", &other, &ta, b"").await.0, 403);
        assert_eq!(send(addr, "GET", "/api/health", &tb, b"").await.0, 200);
        let (status, body) = send(addr, "DELETE", "/api/devices/self", &ta, b"").await;
        assert_eq!((status, body.contains("\"revoked\":true")), (200, true), "{body}");
        assert_eq!(send(addr, "GET", "/api/health", &ta, b"").await.0, 401);

        // The desktop unpairs any phone by id; the owner has no "self".
        assert_eq!(send(addr, "DELETE", "/api/devices/self", LOCAL, b"").await.0, 400);
        assert_eq!(send(addr, "DELETE", &other, LOCAL, b"").await.0, 200);
        assert_eq!(send(addr, "GET", "/api/health", &tb, b"").await.0, 401);
        let (_, list) = send(addr, "GET", "/api/devices", LOCAL, b"").await;
        assert_eq!(list.matches("\"revoked_at\":\"").count(), 2, "{list}");
    }

    #[tokio::test]
    async fn paired_device_can_upload_but_not_pair() {
        let (addr, state, root) = spawn_app().await;
        let bundle = pairing::issue_device_pairing(
            &state.db,
            "Test Phone",
            "android",
            "http://100.118.93.48:47821",
        )
        .unwrap();
        let data = bundle
            .pairing_uri
            .strip_prefix("vxscribe://pair?data=")
            .unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(data).unwrap()).unwrap();
        let token = payload["token"].as_str().unwrap();
        let auth = format!("{REMOTE}Authorization: Bearer {token}\r\n");

        let (status, body) = send(addr, "GET", "/api/health", &auth, b"").await;
        assert_eq!(status, 200);
        assert!(body.contains("\"caller\":\"device\""));
        // Signing in cloud accounts is desktop-only; a phone cannot start it or list accounts.
        let google = br#"{"provider":"google"}"#;
        let json_ct = "Content-Type: application/json\r\n";
        for (method, path) in [("POST", "/api/accounts/connect"), ("GET", "/api/accounts")] {
            let (status, _) = send(addr, method, path, &format!("{auth}{json_ct}"), google).await;
            assert_eq!(status, 403, "{path}");
        }
        let local = format!("{LOCAL}{json_ct}");
        let (status, _) = send(
            addr,
            "POST",
            "/api/accounts/connect",
            &local,
            br#"{"provider":"yahoo"}"#,
        )
        .await;
        assert_eq!(status, 400);
        if std::env::var_os("MS_CLIENT_ID").is_none() {
            let microsoft = br#"{"provider":"microsoft"}"#;
            let (status, body) =
                send(addr, "POST", "/api/accounts/connect", &local, microsoft).await;
            assert_eq!(
                status, 412,
                "no Microsoft sign-in app in the test build: {body}"
            );
        }
        let (status, body) = send(addr, "GET", "/api/accounts", LOCAL, b"").await;
        assert_eq!(status, 200);
        assert!(body.ends_with("[]"), "{body}");
        assert_eq!(
            send(addr, "POST", "/api/pairing/qr", &auth, b"").await.0,
            403
        );
        assert_eq!(send(addr, "GET", "/api/devices", &auth, b"").await.0, 403);
        let bad = format!("{REMOTE}Authorization: Bearer not-a-real-token\r\n");
        assert_eq!(send(addr, "GET", "/api/health", &bad, b"").await.0, 401);

        let (ct, body) = multipart("../../etc/evil.exe", b"MZ");
        assert_eq!(
            send(addr, "POST", "/api/upload", &format!("{auth}{ct}"), &body)
                .await
                .0,
            400
        );
        // Formats Transcribe cannot send are refused up front, not stored and failed later.
        for name in ["call.mp3", "call.amr", "call.3gp", "call.aac", "noext"] {
            let (ct, body) = multipart(name, b"ID3audio");
            let (status, text) =
                send(addr, "POST", "/api/upload", &format!("{auth}{ct}"), &body).await;
            assert_eq!(status, 400, "{name}");
            assert!(
                text.contains("upload FLAC, WAV, Ogg/Opus, WebM, M4A or MP4"),
                "{text}"
            );
        }
        assert!(state.db.list_meetings(10).unwrap().is_empty());
        let (ct, body) = multipart("Call with Bob.m4a", b"");
        assert_eq!(
            send(addr, "POST", "/api/upload", &format!("{auth}{ct}"), &body)
                .await
                .0,
            400
        );
        let leftovers = std::fs::read_dir(&state.paths.recordings_dir).map_or(0, |d| d.count());
        assert_eq!(leftovers, 0, "rejected uploads must not leave files behind");

        let audio = vec![7u8; 3 * 1024 * 1024]; // above axum's 2 MB default body limit
        let (ct, body) = multipart("Call with Bob.m4a", &audio);
        let (status, text) = send(addr, "POST", "/api/upload", &format!("{auth}{ct}"), &body).await;
        assert_eq!(status, 200, "{text}");

        let meetings = state.db.list_meetings(10).unwrap();
        assert_eq!(meetings.len(), 1);
        let m = &meetings[0];
        assert_eq!(m.title, "Call with Bob");
        assert_eq!(m.source, "android:Test Phone");
        assert_eq!(m.status, MeetingStatus::Captured);
        // Android records AAC in MP4; Deepgram takes it as-is, so it must reach STT typed.
        assert_eq!(m.audio_format.map(|f| f.mime_type()), Some("audio/mp4"));
        let stored = m.audio_path.as_ref().unwrap();
        assert!(stored.starts_with(&state.paths.recordings_dir));
        assert_eq!(
            stored.file_name().unwrap().to_str().unwrap(),
            format!("{}.m4a", m.id)
        );
        assert_eq!(std::fs::read(stored).unwrap(), audio);
        let job = state
            .db
            .claim_next_job()
            .unwrap()
            .expect("transcribe job queued");
        assert_eq!(job.meeting_id, Some(m.id));

        // The phone retries after a lost response: same key -> same meeting, no second job.
        let keyed = format!("{auth}{ct}Idempotency-Key: media:42\r\n");
        let (status, first) = send(addr, "POST", "/api/upload", &keyed, &body).await;
        assert_eq!(status, 200, "{first}");
        let (status, again) = send(addr, "POST", "/api/upload", &keyed, &body).await;
        assert_eq!(status, 200, "{again}");
        let id_of = |raw: &str| {
            let json: serde_json::Value =
                serde_json::from_str(&raw[raw.find("\r\n\r\n").unwrap() + 4..]).unwrap();
            json["id"].as_str().unwrap().to_owned()
        };
        assert_eq!(id_of(&first), id_of(&again));
        assert_eq!(state.db.list_meetings(10).unwrap().len(), 2);
        assert!(state.db.claim_next_job().unwrap().is_some());
        assert!(
            state.db.claim_next_job().unwrap().is_none(),
            "retry queued a second job"
        );
        // A different key is a different recording; a malformed key is refused.
        let other = format!("{auth}{ct}Idempotency-Key: media:43\r\n");
        let (_, third) = send(addr, "POST", "/api/upload", &other, &body).await;
        assert_ne!(id_of(&third), id_of(&first));
        let bad_key = format!("{auth}{ct}Idempotency-Key: has space\r\n");
        assert_eq!(
            send(addr, "POST", "/api/upload", &bad_key, &body).await.0,
            400
        );
        // A retry racing its still-running original is told to come back, not duplicated.
        let mut h = axum::http::HeaderMap::new();
        h.insert("idempotency-key", "file:x.m4a:9".parse().unwrap());
        let Ok(Some(scope)) = idempotency_scope(&Caller::LocalOwner, &h) else {
            panic!("valid key")
        };
        let racing = derived_id(&scope);
        state.uploads_in_flight.lock().unwrap().insert(racing);
        let owner_keyed = format!("{LOCAL}{ct}Idempotency-Key: file:x.m4a:9\r\n");
        assert_eq!(
            send(addr, "POST", "/api/upload", &owner_keyed, &body)
                .await
                .0,
            409
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn an_idempotency_key_is_bound_to_the_uploaded_bytes() {
        let (addr, state, root) = spawn_app().await;
        let keyed = |body_ct: &str| format!("{LOCAL}{body_ct}Idempotency-Key: file:call.m4a:4\r\n");
        let (ct, first_body) = multipart("call.m4a", b"AAAA");
        let (status, first) = send(addr, "POST", "/api/upload", &keyed(&ct), &first_body).await;
        assert_eq!(status, 200, "{first}");
        // Another recording that happens to share the key (same name and length).
        let (ct, second_body) = multipart("call.m4a", b"BBBB");
        let (status, second) = send(addr, "POST", "/api/upload", &keyed(&ct), &second_body).await;
        assert_eq!(status, 200, "{second}");
        let meetings = state.db.list_meetings(10).unwrap();
        assert_eq!(meetings.len(), 2, "the second recording was swallowed");
        let mut stored: Vec<Vec<u8>> = meetings
            .iter()
            .map(|m| std::fs::read(m.audio_path.as_ref().unwrap()).unwrap())
            .collect();
        stored.sort();
        assert_eq!(stored, [b"AAAA".to_vec(), b"BBBB".to_vec()]);
        // A true retry (same key, same bytes) still lands on the first meeting.
        let (ct, again_body) = multipart("call.m4a", b"AAAA");
        let (status, _) = send(addr, "POST", "/api/upload", &keyed(&ct), &again_body).await;
        assert_eq!(status, 200);
        assert_eq!(state.db.list_meetings(10).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(root);
    }

    /// An MP4 box: 32-bit size, type, payload.
    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(payload);
        b
    }

    #[tokio::test]
    async fn an_older_phone_recording_cut_off_before_its_index_says_so_and_is_kept() {
        let (addr, state, root) = spawn_app().await;
        // What MediaRecorder leaves when killed: ftyp, then an mdat whose size was never
        // written back, and no moov (the index MP4 players need), which it writes only on stop.
        let mut cut = mp4_box(b"ftyp", b"M4A \0\0\0\0isomM4A ");
        cut.extend_from_slice(&0u32.to_be_bytes());
        cut.extend_from_slice(b"mdat");
        cut.extend_from_slice(&[0x21; 3000]);
        let (ct, body) = multipart("rec_old.m4a", &cut);
        let (status, text) =
            send(addr, "POST", "/api/upload", &format!("{LOCAL}{ct}"), &body).await;
        assert_eq!(status, 200, "{text}");
        let m = state.db.list_meetings(10).unwrap().remove(0);
        assert_eq!(m.status, MeetingStatus::Failed);
        let why = m.error_message.unwrap();
        assert!(why.contains("cut off") && why.contains("kept"), "{why}");
        assert_eq!(
            std::fs::read(m.audio_path.unwrap()).unwrap(),
            cut,
            "file kept as sent"
        );
        assert!(
            state.db.claim_next_job().unwrap().is_none(),
            "nothing to transcribe"
        );
        // Retry says the same plain thing instead of sending it to the provider.
        let retry = format!("/api/meetings/{}/retry", m.id);
        let (status, text) = send(addr, "POST", &retry, LOCAL, b"").await;
        assert!(status >= 400 && text.contains("cut off"), "{status} {text}");
        assert!(state.db.claim_next_job().unwrap().is_none());

        // A moov the cut tore is no index either.
        let mut torn = mp4_box(b"ftyp", b"M4A \0\0\0\0isomM4A ");
        torn.extend(mp4_box(b"mdat", &[0x21; 3000]));
        torn.extend(&mp4_box(b"moov", &[0; 64])[..40]);
        let path = root.join("torn.m4a");
        std::fs::write(&path, &torn).unwrap();
        assert!(vx_audio::mp4_is_cut_off(&path).unwrap(), "torn moov");

        // A finished older recording (moov written at stop) still goes to transcription.
        let mut whole = mp4_box(b"ftyp", b"M4A \0\0\0\0isomM4A ");
        whole.extend(mp4_box(b"mdat", &[0x21; 3000]));
        whole.extend(mp4_box(b"moov", &[0; 64]));
        let (ct, body) = multipart("rec_old_whole.m4a", &whole);
        let (status, text) =
            send(addr, "POST", "/api/upload", &format!("{LOCAL}{ct}"), &body).await;
        assert_eq!(status, 200, "{text}");
        let job = state
            .db
            .claim_next_job()
            .unwrap()
            .expect("transcribe queued");
        assert_eq!(job.kind, vx_core::JobKind::Transcribe);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_dropped_upload_connection_leaves_no_staging_file() {
        let (addr, state, root) = spawn_app().await;
        let (ct, body) = multipart("call.m4a", &vec![1u8; 4 << 20]);
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST /api/upload HTTP/1.1\r\nContent-Length: {}\r\n{LOCAL}{ct}\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&body[..body.len() / 2]).await.unwrap();
        let staged = || {
            std::fs::read_dir(&state.paths.recordings_dir)
                .map(|d| d.filter_map(Result::ok).count())
                .unwrap_or(0)
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while staged() == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(staged(), 1, "the upload never started writing");
        drop(stream); // the phone left the tailnet mid-upload
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while staged() > 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(staged(), 0, "a dropped upload left its staging file");
        assert!(state.db.list_meetings(10).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_meeting_transcript_downloads_as_markdown_or_text_with_the_host_named() {
        let (addr, state, root) = spawn_app().await;
        state.config.write().unwrap().host_name = Some("Chris".into());
        let mut m = recording::new_meeting(
            Uuid::new_v4(),
            "Acme / pilot".into(),
            "chrome-extension:meeting".into(),
            vx_core::AccountProfile::Personal,
            Utc::now(),
        );
        m.duration_ms = Some(65_000);
        let path = format!("/api/meetings/{}/transcript", m.id);
        state.db.upsert_meeting(&m).unwrap();
        let (status, body) = send(addr, "GET", &path, LOCAL, b"").await;
        assert_eq!(status, 404, "no transcript yet: {body}");
        m.transcript_json = Some(
            r#"{"provider":"deepgram","model_id":"nova-3","language":"en","duration_sec":65.0,
                "segments":[
                  {"index":0,"start_sec":1.2,"end_sec":3.0,"channel":0,"speaker_id":"Channel 0","speaker_name":null,"text":"Hi all.","confidence":0.9},
                  {"index":1,"start_sec":4.0,"end_sec":6.0,"channel":1,"speaker_id":"Channel 1 Speaker 0","speaker_name":null,"text":"Hello Chris.","confidence":0.9},
                  {"index":2,"start_sec":7.0,"end_sec":9.0,"channel":1,"speaker_id":"Channel 1 Speaker 1","speaker_name":null,"text":"Morning.","confidence":0.9}],
                "full_text":"Hi all. Hello Chris. Morning.","created_at":"2026-11-28T16:00:00Z"}"#
                .into(),
        );
        state.db.upsert_meeting(&m).unwrap();
        let (status, md) = send(addr, "GET", &format!("{path}?format=md"), LOCAL, b"").await;
        assert_eq!(status, 200, "{md}");
        assert!(md.contains("content-type: text/markdown"), "{md}");
        assert!(md.contains("filename=\"Acme _ pilot "), "{md}");
        assert!(md.contains("# Acme / pilot\n\n- **Date:** "), "{md}");
        assert!(
            md.contains(
                "- **Duration:** 1 min 05 s\n- **Participants:** Chris, Remote 1, Remote 2\n"
            ),
            "{md}"
        );
        assert!(md.contains("**[00:01] Chris:** Hi all.\n\n**[00:04] Remote 1:** Hello Chris.\n\n**[00:07] Remote 2:** Morning."), "{md}");
        // The meeting page (desktop and phone) gets the same names, never "Channel 0".
        let (status, page) =
            send(addr, "GET", &format!("/api/meetings/{}", m.id), LOCAL, b"").await;
        assert_eq!(status, 200, "{page}");
        assert!(
            page.contains(r#""speaker_labels":{"Channel 0":"Chris","Channel 1 Speaker 0":"Remote 1","Channel 1 Speaker 1":"Remote 2"}"#),
            "{page}"
        );
        let (status, txt) = send(addr, "GET", &path, LOCAL, b"").await;
        assert_eq!(status, 200, "{txt}");
        assert!(txt.contains("content-type: text/plain"), "{txt}");
        assert!(txt.contains("\nParticipants: Chris, Remote 1, Remote 2\nSource: Browser meeting (your microphone + the meeting tab)\n\n[00:01] Chris: Hi all.\n\n[00:04] Remote 1: Hello Chris."), "{txt}");
        assert_eq!(
            send(addr, "GET", &format!("{path}?format=pdf"), LOCAL, b"")
                .await
                .0,
            400
        );
        assert_eq!(
            send(addr, "GET", &path, "Host: 127.0.0.1:47821\r\n", b"")
                .await
                .0,
            401
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn meeting_page_api_shows_one_meeting_and_retries_a_failed_one() {
        let (addr, state, root) = spawn_app().await;
        let mut m = recording::new_meeting(
            Uuid::new_v4(),
            "Acme pilot".into(),
            "android:P".into(),
            vx_core::AccountProfile::Personal,
            Utc::now(),
        );
        m.status = MeetingStatus::Failed;
        m.transcript_json = Some(r#"{"segments":[],"full_text":"hello"}"#.into());
        m.error_message = Some("LLM down".into());
        state.db.upsert_meeting(&m).unwrap();
        let one = format!("/api/meetings/{}", m.id);

        let (status, body) = send(addr, "GET", "/api/meetings", LOCAL, b"").await;
        assert_eq!(status, 200);
        assert!(
            body.contains("Acme pilot") && !body.contains("full_text"),
            "{body}"
        );
        let (status, body) = send(addr, "GET", &one, LOCAL, b"").await;
        assert_eq!(status, 200);
        assert!(body.contains("full_text"), "{body}");
        let missing = format!("/api/meetings/{}", Uuid::new_v4());
        assert_eq!(send(addr, "GET", &missing, LOCAL, b"").await.0, 404);
        assert_eq!(
            send(addr, "GET", "/api/meetings/nope", LOCAL, b"").await.0,
            400
        );
        let other_user = "Host: 127.0.0.1:47821\r\n";
        assert_eq!(send(addr, "GET", &one, other_user, b"").await.0, 401);

        // Transcript present, no notes yet -> Summarize again.
        let retry = format!("{one}/retry");
        let (status, body) = send(addr, "POST", &retry, LOCAL, b"").await;
        assert_eq!(status, 200, "{body}");
        let job = state.db.claim_next_job().unwrap().expect("retry queued");
        assert_eq!(
            (job.kind, job.meeting_id),
            (vx_core::JobKind::Summarize, Some(m.id))
        );
        let now = state.db.get_meeting(m.id).unwrap().unwrap();
        assert_eq!(now.status, MeetingStatus::Summarizing);
        assert!(now.error_message.is_none());
        // Not failed any more: a second click must not queue a duplicate.
        assert_eq!(send(addr, "POST", &retry, LOCAL, b"").await.0, 409);

        // No transcript -> Transcribe; a phone upload is mono.
        let mut m2 = now.clone();
        m2.status = MeetingStatus::Failed;
        m2.transcript_json = None;
        state.db.upsert_meeting(&m2).unwrap();
        assert_eq!(send(addr, "POST", &retry, LOCAL, b"").await.0, 200);
        let job = state.db.claim_next_job().unwrap().expect("retry queued");
        assert_eq!(job.kind, vx_core::JobKind::Transcribe);
        assert!(
            job.payload_json.contains("mono_external"),
            "{}",
            job.payload_json
        );

        // Notes written, routed, not in Drive yet -> PublishDrive.
        let mut m3 = m2.clone();
        m3.status = MeetingStatus::Failed;
        m3.transcript_json = Some("{}".into());
        m3.folder_name = Some("2026-11-24_19-26 — Acme".into());
        m3.target_account_id = Some(Uuid::new_v4());
        state.db.upsert_meeting(&m3).unwrap();
        assert_eq!(send(addr, "POST", &retry, LOCAL, b"").await.0, 200);
        let job = state.db.claim_next_job().unwrap().expect("retry queued");
        assert_eq!(job.kind, vx_core::JobKind::PublishDrive);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_local_only_meeting_is_uploaded_on_retry_once_a_drive_account_exists() {
        let (addr, state, root) = spawn_app().await;
        let mut m = recording::new_meeting(
            Uuid::new_v4(),
            "Acme pilot".into(),
            "desktop".into(),
            vx_core::AccountProfile::Personal,
            Utc::now(),
        );
        m.status = MeetingStatus::Completed;
        m.transcript_json = Some("{}".into());
        m.folder_name = Some("2026-11-24_19-26 — Acme".into());
        m.error_message = Some(crate::pipeline::local_only_reason(&[]).into());
        state.db.upsert_meeting(&m).unwrap();
        let retry = format!("/api/meetings/{}/retry", m.id);

        // Still nowhere to upload: say why, queue nothing.
        let (status, body) = send(addr, "POST", &retry, LOCAL, b"").await;
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("no Google account is connected"), "{body}");
        assert!(state.db.claim_next_job().unwrap().is_none());

        let account = test_account(
            "me@gmail.com",
            vx_core::CloudAccountKind::GooglePersonal,
            vx_core::AccountProfile::Personal,
        );
        state.db.upsert_account(&account).unwrap();
        let (status, body) = send(addr, "POST", &retry, LOCAL, b"").await;
        assert_eq!(status, 200, "{body}");
        let job = state.db.claim_next_job().unwrap().expect("upload queued");
        assert_eq!(
            (job.kind, job.meeting_id),
            (vx_core::JobKind::PublishDrive, Some(m.id))
        );
        let now = state.db.get_meeting(m.id).unwrap().unwrap();
        assert_eq!(now.status, MeetingStatus::Publishing);
        assert_eq!(now.target_account_id, Some(account.id));
        assert!(now.error_message.is_none());
        // A delete that stopped part way: Retry must not revive it or wipe its message.
        state.db.complete_job(job.id, None, false).unwrap();
        let mut half = now.clone();
        half.status = MeetingStatus::Failed;
        state.db.upsert_meeting(&half).unwrap();
        let note = "Delete did not finish: test.";
        assert!(state.db.begin_meeting_delete(m.id, note).unwrap());
        let (status, body) = send(addr, "POST", &retry, LOCAL, b"").await;
        assert_eq!(status, 409, "{body}");
        let kept = state.db.get_meeting(m.id).unwrap().unwrap();
        assert_eq!(
            (kept.status, kept.error_message.as_deref()),
            (MeetingStatus::Failed, Some(note))
        );
        assert!(state.db.claim_next_job().unwrap().is_none());
        state.db.delete_meeting(m.id).unwrap();
        state.db.upsert_meeting(&now).unwrap();
        // Already uploaded: nothing to retry.
        let mut done = now.clone();
        done.status = MeetingStatus::Completed;
        done.drive_folder_url = Some("https://drive.google.com/drive/folders/F1".into());
        state.db.upsert_meeting(&done).unwrap();
        assert_eq!(send(addr, "POST", &retry, LOCAL, b"").await.0, 409);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn settings_save_keys_masked_and_switch_defaults() {
        let (addr, state, root) = spawn_app().await;
        let json_ct = "Content-Type: application/json\r\n";
        let local = format!("{LOCAL}{json_ct}");

        let (status, body) = send(addr, "GET", "/api/settings", LOCAL, b"").await;
        assert_eq!(status, 200);
        assert!(body.contains("\"first_run\":true"), "{body}");
        // No text-to-speech anywhere: not in the API, not in the Settings/wizard script.
        assert!(
            !body.contains("tts") && !body.contains("ElevenLabs"),
            "{body}"
        );
        let (_, js) = send(addr, "GET", "/settings.js", LOCAL, b"").await;
        assert!(js.contains("Speech-to-text") && !js.contains("tts") && !js.contains("Voice"));
        assert!(body.contains("\"vendor\":\"local_whisper\""), "{body}");

        // An existing OAuth token must survive a key save (both live in secrets.json).
        let mut store = SecretStore::default();
        store.set_oauth_token(
            "acct-1",
            vx_core::config::OAuthTokenRecord {
                access_token: "ya29.oauth".into(),
                refresh_token: Some("1//refresh".into()),
                token_type: "Bearer".into(),
                scope: None,
                expires_at: None,
                client_id: None,
            },
        );
        store.save(&state.paths).unwrap();

        let secret = "aai_test_key_1234567890";
        let req = format!(r#"{{"vendor":"assembly_ai","api_key":"  {secret} "}}"#);
        let (status, body) = send(addr, "POST", "/api/providers/key", &local, req.as_bytes()).await;
        assert_eq!(status, 200);
        assert!(!body.contains(secret), "response leaked the key");
        assert!(body.contains("••••7890") && body.contains("\"source\":\"saved\""));
        let saved = SecretStore::load(&state.paths).unwrap();
        assert!(
            saved.get_api_key("ASSEMBLYAI_API_KEY") == Some(secret),
            "key not trimmed+saved"
        );
        assert!(
            saved.get_oauth_token("acct-1").is_some(),
            "OAuth token was lost"
        );
        assert!(
            state
                .secrets
                .read()
                .unwrap()
                .get_api_key("ASSEMBLYAI_API_KEY")
                .is_some()
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state.paths.secrets_file)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let (_, body) = send(addr, "GET", "/api/settings", LOCAL, b"").await;
        assert!(!body.contains(secret));

        let (status, _) = send(
            addr,
            "DELETE",
            "/api/providers/key",
            &local,
            br#"{"vendor":"assembly_ai"}"#,
        )
        .await;
        assert_eq!(status, 200);
        assert!(
            SecretStore::load(&state.paths)
                .unwrap()
                .get_api_key("ASSEMBLYAI_API_KEY")
                .is_none()
        );

        // The OAuth app behind "Connect Google" is set from the UI, shown masked only.
        let client_id = "123456789-abcdefgh.apps.googleusercontent.com";
        let client_secret = "GOCSPX-test_secret_5678";
        let req = format!(
            r#"{{"provider":"google","client_id":"{client_id}","client_secret":"{client_secret}"}}"#
        );
        let (status, body) =
            send(addr, "POST", "/api/accounts/client", &local, req.as_bytes()).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            !body.contains(client_id) && !body.contains(client_secret),
            "echoed: {body}"
        );
        assert!(
            body.contains("••••.com") && body.contains("••••5678"),
            "{body}"
        );
        let saved = SecretStore::load(&state.paths).unwrap();
        assert_eq!(saved.get_api_key("GOOGLE_CLIENT_ID"), Some(client_id));
        assert_eq!(
            saved.get_api_key("GOOGLE_CLIENT_SECRET"),
            Some(client_secret)
        );
        assert!(
            saved.get_oauth_token("acct-1").is_some(),
            "OAuth token was lost"
        );
        let google = crate::accounts::provider_config("google", &state).unwrap();
        assert_eq!(google.client_id, client_id);
        let (_, body) = send(addr, "GET", "/api/settings", LOCAL, b"").await;
        assert!(!body.contains(client_id) && !body.contains(client_secret));
        let (status, _) = send(
            addr,
            "POST",
            "/api/accounts/client",
            &local,
            br#"{"provider":"yahoo","client_id":"abcdefghijklmnop"}"#,
        )
        .await;
        assert_eq!(status, 400);
        let (status, _) = send(
            addr,
            "DELETE",
            "/api/accounts/client",
            &local,
            br#"{"provider":"google"}"#,
        )
        .await;
        assert_eq!(status, 200);
        let saved = SecretStore::load(&state.paths).unwrap();
        assert!(saved.get_api_key("GOOGLE_CLIENT_ID").is_none());
        assert!(saved.get_api_key("GOOGLE_CLIENT_SECRET").is_none());
        // Removing the override falls back to the built-in app, shown without any of its value.
        if std::env::var_os("GOOGLE_CLIENT_ID").is_none() {
            let google = crate::accounts::provider_config("google", &state).unwrap();
            assert_eq!(google.client_id, "builtin-id.apps.googleusercontent.com");
            let (_, body) = send(addr, "GET", "/api/settings", LOCAL, b"").await;
            assert!(body.contains(r#""source":"built_in""#), "{body}");
            assert!(
                !body.contains("builtin-secret") && !body.contains("••••cret"),
                "{body}"
            );
        }

        for bad in [
            r#"{"vendor":"assembly_ai","api_key":"two words"}"#,
            r#"{"vendor":"local_cli","api_key":"abcdefghijklmnop"}"#,
        ] {
            assert_eq!(
                send(addr, "POST", "/api/providers/key", &local, bad.as_bytes())
                    .await
                    .0,
                400,
                "{bad}"
            );
        }

        // A CLI override (`--bind`) lives in memory only and must not be written to config.json.
        state.config.write().unwrap().bind_addr = "0.0.0.0:9".into();
        let update = br#"{"stt":{"vendor":"groq","model":"whisper-large-v3-turbo"},
            "llm":{"vendor":"local_cli","model":"codex"},"default_profile":"personal",
            "work_domains":[" @Example.COM ",""]}"#;
        let (status, body) = send(addr, "POST", "/api/settings", &local, update).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"first_run\":false"));
        let disk = AppConfig::load_or_default(&state.paths).unwrap();
        assert_eq!(disk.default_stt_vendor, vx_core::ProviderVendor::Groq);
        assert_eq!(disk.default_llm_model, "codex");
        assert_eq!(disk.work_domains, ["example.com"]);
        assert_eq!(disk.bind_addr, AppConfig::default().bind_addr);
        let live = state.config.read().unwrap().clone();
        assert_eq!(live.default_stt_vendor, vx_core::ProviderVendor::Groq);
        assert_eq!(live.default_profile, vx_core::AccountProfile::Personal);
        assert_eq!(live.bind_addr, "0.0.0.0:9");

        for bad in [
            &br#"{"stt":{"vendor":"eleven_labs","model":"x"}}"#[..],
            br#"{"stt":{"vendor":"local_whisper","model":"--bad"}}"#,
            br#"{"llm":{"vendor":"eleven_labs","model":"eleven_multilingual_v2"}}"#,
            br#"{"llm":{"vendor":"local_cli","model":"bash"}}"#,
            br#"{"llm":{"vendor":"open_router","model":"  "}}"#,
            br#"{"work_domains":["not a domain"]}"#,
        ] {
            let (status, body) = send(addr, "POST", "/api/settings", &local, bad).await;
            assert_eq!(status, 400, "{body}");
        }
        assert_eq!(
            state.config.read().unwrap().default_stt_vendor,
            vx_core::ProviderVendor::Groq
        );

        // Rejected before any network call.
        for bad in [
            &br#"{"capability":"llm","vendor":"deepgram"}"#[..],
            br#"{"capability":"stt","vendor":"deepgram","api_key":"has space"}"#,
            br#"{"capability":"llm","vendor":"local_whisper"}"#,
            br#"{"capability":"tts","vendor":"open_ai"}"#,
            br#"{"capability":"tts","vendor":"eleven_labs"}"#,
        ] {
            assert_eq!(
                send(addr, "POST", "/api/providers/test", &local, bad)
                    .await
                    .0,
                400
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn paired_phone_cannot_see_or_change_provider_settings() {
        let (addr, state, root) = spawn_app().await;
        let bundle =
            pairing::issue_device_pairing(&state.db, "P", "android", "http://100.1.1.1:47821")
                .unwrap();
        let data = bundle
            .pairing_uri
            .strip_prefix("vxscribe://pair?data=")
            .unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(data).unwrap()).unwrap();
        let auth = format!(
            "{REMOTE}Authorization: Bearer {}\r\nContent-Type: application/json\r\n",
            payload["token"].as_str().unwrap()
        );
        let key = br#"{"vendor":"deepgram","api_key":"abcdefghijklmnop"}"#;
        for (method, path, body) in [
            ("GET", "/api/settings", &b""[..]),
            (
                "POST",
                "/api/settings",
                br#"{"default_profile":"personal"}"#,
            ),
            ("POST", "/api/providers/key", key),
            ("DELETE", "/api/providers/key", br#"{"vendor":"deepgram"}"#),
            (
                "POST",
                "/api/accounts/client",
                br#"{"provider":"google","client_id":"abcdefghijklmnop"}"#,
            ),
            (
                "DELETE",
                "/api/accounts/client",
                br#"{"provider":"google"}"#,
            ),
            (
                "POST",
                "/api/providers/test",
                br#"{"capability":"stt","vendor":"deepgram"}"#,
            ),
            ("GET", "/api/providers/gemini/models?refresh=true", &b""[..]),
        ] {
            assert_eq!(
                send(addr, method, path, &auth, body).await.0,
                403,
                "{method} {path}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn every_provider_model_picker_gets_models_or_an_error_never_nothing() {
        let (addr, _state, root) = spawn_app().await;
        for vendor in [
            "deepgram",
            "open_ai",
            "groq",
            "assembly_ai",
            "gemini",
            "open_router",
            "anthropic",
            "local_cli",
            "local_whisper",
        ] {
            let path = format!("/api/providers/{vendor}/models?refresh=true");
            let (status, body) = send(addr, "GET", &path, LOCAL, b"").await;
            assert_eq!(status, 200, "{vendor}: {body}");
            let list = json_of(&body);
            let models = list["models"].as_array().unwrap();
            let error = list["error"].as_str().unwrap_or("");
            assert!(
                !models.is_empty() || !error.is_empty(),
                "{vendor}: empty with no error"
            );
            for m in models {
                assert!(
                    !m["capabilities"].as_array().unwrap().is_empty(),
                    "{vendor}: {m}"
                );
            }
            eprintln!(
                "{vendor}: source={} models={} unclassified={} error={error:?}",
                list["source"],
                models.len(),
                list["unclassified"]
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_picked_model_is_saved_survives_a_restart_and_is_the_one_transcription_uses() {
        let (addr, state, root) = spawn_app().await;
        let local = format!("{LOCAL}Content-Type: application/json\r\n");
        let pick = br#"{"stt":{"vendor":"gemini","model":"gemini-3-pro-preview"}}"#;
        let (status, body) = send(addr, "POST", "/api/settings", &local, pick).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(json_of(&body)["stt"]["model"], "gemini-3-pro-preview");
        // A restart reads config.json again.
        let reloaded = AppConfig::load_or_default(&state.paths).unwrap();
        assert_eq!(reloaded.default_stt_vendor, vx_core::ProviderVendor::Gemini);
        assert_eq!(reloaded.default_stt_model, "gemini-3-pro-preview");
        *state.config.write().unwrap() = reloaded;
        let (_, body) = send(addr, "GET", "/api/settings", LOCAL, b"").await;
        assert_eq!(json_of(&body)["stt"]["model"], "gemini-3-pro-preview");
        let pipeline = crate::pipeline::Pipeline {
            state: state.clone(),
            stt: None,
            llm: None,
            calendar: None,
            drive: None,
        };
        let stt = pipeline.stt();
        assert_eq!(stt.vendor(), vx_core::ProviderVendor::Gemini);
        assert_eq!(stt.default_model(), "gemini-3-pro-preview");
        let _ = std::fs::remove_dir_all(root);
    }

    fn json_of(raw: &str) -> serde_json::Value {
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap_or_default()).unwrap()
    }

    async fn serve(state: Arc<AppState>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    fn test_account(
        email: &str,
        kind: vx_core::CloudAccountKind,
        profile: vx_core::AccountProfile,
    ) -> vx_core::ConnectedAccount {
        vx_core::ConnectedAccount {
            id: uuid::Uuid::new_v4(),
            label: email.into(),
            email: email.into(),
            kind,
            profile,
            drive_root_folder_id: Some("folder-1".into()),
            drive_root_folder_name: Some("Meetings".into()),
            calendar_enabled: true,
            drive_enabled: kind != vx_core::CloudAccountKind::Microsoft365,
            mail_invite_lookup_enabled: false,
            connected_at: chrono::Utc::now(),
        }
    }

    /// Fresh install, empty data folder, nothing typed: Connect Google opens Google's own
    /// sign-in page with the sign-in app built into the binary, and Settings never shows
    /// a "not set" Google client.
    #[tokio::test]
    async fn fresh_install_connect_google_opens_google_sign_in() {
        let (addr, _state, root) = spawn_app().await;
        let local = format!("{LOCAL}Content-Type: application/json\r\n");
        let (status, body) = send(
            addr,
            "POST",
            "/api/accounts/connect",
            &local,
            br#"{"provider":"google"}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let auth_url = json_of(&body)["auth_url"].as_str().unwrap().to_owned();
        assert!(
            auth_url.starts_with("https://accounts.google.com/"),
            "{auth_url}"
        );
        let (_, body) = send(addr, "GET", "/api/settings", LOCAL, b"").await;
        let google = json_of(&body)["oauth_clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["provider"] == "google")
            .unwrap()
            .clone();
        assert_eq!(google["client_id"]["configured"], true, "{google}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Any number of accounts; each can be removed, and its calendar / upload / work-or-personal
    /// choice changed. Only the desktop owner can do either.
    #[tokio::test]
    async fn accounts_can_be_changed_and_removed() {
        let (addr, state, root) = spawn_app().await;
        let json_ct = "Content-Type: application/json\r\n";
        let local = format!("{LOCAL}{json_ct}");
        let a = test_account(
            "one@example.com",
            vx_core::CloudAccountKind::GooglePersonal,
            vx_core::AccountProfile::Personal,
        );
        let b = test_account(
            "two@example.org",
            vx_core::CloudAccountKind::GoogleWorkspace,
            vx_core::AccountProfile::Personal,
        );
        let c = test_account(
            "three@example.net",
            vx_core::CloudAccountKind::Microsoft365,
            vx_core::AccountProfile::Personal,
        );
        let mut store = SecretStore::default();
        for acct in [&a, &b, &c] {
            state.db.upsert_account(acct).unwrap();
            store.set_oauth_token(
                acct.id.to_string(),
                vx_core::config::OAuthTokenRecord {
                    access_token: "at".into(),
                    refresh_token: Some("rt".into()),
                    token_type: "Bearer".into(),
                    scope: None,
                    expires_at: None,
                    client_id: None,
                },
            );
        }
        store.save(&state.paths).unwrap();

        // b: stop reading its calendar, keep uploads, mark it Work.
        let path = format!("/api/accounts/{}", b.id);
        let (status, body) = send(
            addr,
            "POST",
            &path,
            &local,
            br#"{"calendar_enabled":false,"drive_enabled":true,"profile":"work"}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let saved = state.db.list_accounts().unwrap();
        let sb = saved.iter().find(|x| x.id == b.id).unwrap();
        assert!(!sb.calendar_enabled && sb.drive_enabled);
        assert_eq!(serde_json::to_value(sb.profile).unwrap(), "work");
        assert_eq!(sb.drive_root_folder_id.as_deref(), Some("folder-1"));

        // The account list UI keys account kinds on the API's serde spelling.
        let (_, list) = send(addr, "GET", "/api/accounts", LOCAL, b"").await;
        assert!(list.contains(r#""kind":"microsoft365""#), "{list}");
        let (_, js) = send(addr, "GET", "/app.js", LOCAL, b"").await;
        assert!(
            js.contains(r#"a.kind === "google_personal" || a.kind === "google_workspace""#)
                && js.contains("microsoft365")
        );

        // A Microsoft account has no Drive: it cannot be made an upload target.
        let (status, _) = send(
            addr,
            "POST",
            &format!("/api/accounts/{}", c.id),
            &local,
            br#"{"drive_enabled":true}"#,
        )
        .await;
        assert_eq!(status, 400);

        // Remove a: its row and its token are gone; the others stay.
        let (status, body) = send(
            addr,
            "DELETE",
            &format!("/api/accounts/{}", a.id),
            LOCAL,
            b"",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let left: Vec<_> = state
            .db
            .list_accounts()
            .unwrap()
            .into_iter()
            .map(|x| x.id)
            .collect();
        assert_eq!(left, [b.id, c.id]);
        let disk = SecretStore::load(&state.paths).unwrap();
        assert!(disk.get_oauth_token(&a.id.to_string()).is_none());
        assert!(disk.get_oauth_token(&b.id.to_string()).is_some());
        let (status, _) = send(
            addr,
            "DELETE",
            &format!("/api/accounts/{}", a.id),
            LOCAL,
            b"",
        )
        .await;
        assert_eq!(status, 404);

        // A phone (paired device) cannot change or remove accounts.
        let bundle =
            pairing::issue_device_pairing(&state.db, "P", "android", "http://100.1.1.1:47821")
                .unwrap();
        let data = bundle.pairing_uri.split("data=").nth(1).unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(data).unwrap()).unwrap();
        let phone = format!(
            "{REMOTE}Authorization: Bearer {}\r\n{json_ct}",
            payload["token"].as_str().unwrap()
        );
        assert_eq!(
            send(addr, "POST", &path, &phone, br#"{"calendar_enabled":true}"#)
                .await
                .0,
            403
        );
        assert_eq!(send(addr, "DELETE", &path, &phone, b"").await.0, 403);
        let _ = std::fs::remove_dir_all(root);
    }

    #[derive(Clone, Default)]
    struct LogBuf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// When sign-in cannot start: a plain message for the page, a log line, and the UI opens
    /// no tab before the server has answered.
    #[tokio::test]
    async fn connect_that_cannot_start_explains_and_logs() {
        let logs = LogBuf::default();
        let sink = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let (addr, _state, root) = spawn_app().await; // the test build has no Microsoft app
        let local = format!("{LOCAL}Content-Type: application/json\r\n");
        let (status, body) = send(
            addr,
            "POST",
            "/api/accounts/connect",
            &local,
            br#"{"provider":"microsoft"}"#,
        )
        .await;
        assert_eq!(status, 412, "{body}");
        let msg = json_of(&body)["error"].as_str().unwrap().to_owned();
        assert!(
            msg.starts_with("This copy of VXScribe was built without a Microsoft sign-in app")
                && msg.contains("Settings"),
            "{msg}"
        );
        assert!(
            !msg.contains("secret store") && !msg.contains("MS_CLIENT_ID"),
            "{msg}"
        );
        let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("sign-in could not start") && logged.contains("microsoft"),
            "{logged}"
        );
        let (_, js) = send(addr, "GET", "/app.js", LOCAL, b"").await;
        assert!(
            !js.contains("about:blank"),
            "a tab must not open before the server answers"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Upgrade: a data folder written by an older build (profile `work_pme`, the removed
    /// text-to-speech settings) keeps its accounts, tokens and work-meeting destination.
    #[tokio::test]
    async fn older_data_folder_keeps_accounts_and_work_routing() {
        let (template, root) = crate::test_support::test_state();
        let paths = template.paths.clone();
        drop(template);
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::write(
            &paths.config_file,
            r#"{"bind_addr":"127.0.0.1:47821","external_base_url":null,
            "default_stt_vendor":"deepgram","default_stt_model":"nova-3",
            "default_tts_vendor":"deepgram","default_tts_model":"aura-2-thalia-en",
            "default_llm_vendor":"local_cli","default_llm_model":"claude",
            "default_audio_format":"ogg_opus","sample_rate":16000,
            "auto_detect_meetings":true,"auto_detect_speakerphone":true,
            "bleed_window_sec":1.5,"bleed_jaccard":0.6,"default_profile":"work_pme",
            "work_domains":["example.com"],"android_apk_path":null}"#,
        )
        .unwrap();
        let work_id = uuid::Uuid::new_v4();
        let home_id = uuid::Uuid::new_v4();
        {
            drop(Database::open(&paths.db_file).unwrap()); // current schema
            let conn = rusqlite::Connection::open(&paths.db_file).unwrap();
            for (id, email, kind, profile, folder) in [
                (
                    home_id,
                    "me@gmail.com",
                    "google_personal",
                    "personal",
                    "home-folder",
                ),
                (
                    work_id,
                    "me@example.com",
                    "google_workspace",
                    "work_pme",
                    "work-folder",
                ),
            ] {
                conn.execute(
                    "INSERT INTO connected_accounts (id, label, email, kind, profile,
                     drive_root_folder_id, drive_root_folder_name, calendar_enabled,
                     drive_enabled, mail_invite_lookup_enabled, connected_at)
                     VALUES (?1, ?2, ?2, ?3, ?4, ?5, NULL, 1, 1, 0, '2026-11-24T19:00:00+00:00')",
                    rusqlite::params![id.to_string(), email, kind, profile, folder],
                )
                .unwrap();
            }
        }
        let mut store = SecretStore::default();
        store.set_api_key("GOOGLE_CLIENT_ID", "saved-id.apps.googleusercontent.com");
        store.set_api_key("GOOGLE_CLIENT_SECRET", "saved-secret");
        for id in [home_id, work_id] {
            store.set_oauth_token(
                id.to_string(),
                vx_core::config::OAuthTokenRecord {
                    access_token: "at".into(),
                    refresh_token: Some("rt".into()),
                    token_type: "Bearer".into(),
                    scope: None,
                    expires_at: None,
                    client_id: None,
                },
            );
        }
        store.save(&paths).unwrap();

        let config = vx_core::AppConfig::load_or_default(&paths).unwrap();
        let state = Arc::new(AppState::new(
            paths.clone(),
            config,
            SecretStore::load(&paths).unwrap(),
            Database::open(&paths.db_file).unwrap(),
            Arc::new(crate::test_support::FakeCapturer::default()),
        ));
        let addr = serve(state.clone()).await;
        let (status, body) = send(addr, "GET", "/api/accounts", LOCAL, b"").await;
        assert_eq!(status, 200);
        let accounts = json_of(&body);
        let work = accounts
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == work_id.to_string())
            .unwrap();
        assert_eq!(work["profile"], "work", "{body}");
        assert_eq!(work["drive_root_folder_id"], "work-folder");
        let (_, body) = send(addr, "GET", "/api/settings", LOCAL, b"").await;
        assert_eq!(json_of(&body)["default_profile"], "work", "{body}");

        // Tokens are still found by account id, and the saved sign-in app still wins.
        let disk = SecretStore::load(&paths).unwrap();
        assert!(disk.get_oauth_token(&work_id.to_string()).is_some());
        assert!(disk.get_oauth_token(&home_id.to_string()).is_some());
        let local = format!("{LOCAL}Content-Type: application/json\r\n");
        let (_, body) = send(
            addr,
            "POST",
            "/api/accounts/connect",
            &local,
            br#"{"provider":"google"}"#,
        )
        .await;
        assert!(
            body.contains("client_id=saved-id.apps.googleusercontent.com"),
            "{body}"
        );

        // A meeting with someone at the work domain goes to the work account, as before.
        let event = vx_core::CalendarEvent {
            external_id: "e1".into(),
            account_id: home_id,
            profile: vx_core::AccountProfile::Personal,
            title: "Review".into(),
            start_time: chrono::Utc::now(),
            end_time: chrono::Utc::now(),
            organizer_email: Some("me@gmail.com".into()),
            organizer_name: None,
            attendees: vec![vx_core::Attendee {
                email: "colleague@example.com".into(),
                display_name: None,
                response_status: None,
            }],
            meeting_url: None,
            description: None,
        };
        let c = state.config.read().unwrap().clone();
        let route = vx_cloud::AccountRouter::new(c.work_domains, c.default_profile).resolve(
            &state.db.list_accounts().unwrap(),
            Some(&event),
            None,
        );
        assert_eq!(route.target_account_id, Some(work_id), "{}", route.reason);
        let _ = std::fs::remove_dir_all(root);
    }

    /// "Import a file" on the desktop page sends a local audio or video file through the same
    /// upload pipeline a phone uses (the Drive `_Inbox` poller is gone).
    #[tokio::test]
    async fn import_a_file_from_the_desktop_page_runs_it_through_the_pipeline() {
        let (addr, state, root) = spawn_app().await;
        let (_, html) = send(addr, "GET", "/", LOCAL, b"").await;
        assert!(html.contains(r#"id="import-file""#), "no import control");
        assert!(html.contains(r#"type="file""#) && html.contains(".flac") && html.contains(".mp4"));
        let (_, js) = send(addr, "GET", "/app.js", LOCAL, b"").await;
        assert!(js.contains("new FormData") && js.contains(r#""/api/upload""#));

        let fixture = include_bytes!("../assets/provider-test.flac");
        let (ct, body) = multipart("team call.flac", fixture);
        let (status, text) =
            send(addr, "POST", "/api/upload", &format!("{LOCAL}{ct}"), &body).await;
        assert_eq!(status, 200, "{text}");
        let m = json_of(&text);
        assert_eq!(m["source"], "upload");
        assert_eq!(m["title"], "team call");
        let id = uuid::Uuid::parse_str(m["id"].as_str().unwrap()).unwrap();
        assert!(
            state
                .db
                .has_open_job(id, vx_core::JobKind::Transcribe)
                .unwrap()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// An account signed in before the narrow Drive scope still has full Drive access: it keeps
    /// working, and its row says so and how to narrow it.
    #[tokio::test]
    async fn an_older_full_drive_sign_in_is_flagged_and_keeps_its_account() {
        let (addr, state, root) = spawn_app().await;
        let old = test_account(
            "old@example.com",
            vx_core::CloudAccountKind::GooglePersonal,
            vx_core::AccountProfile::Personal,
        );
        let new = test_account(
            "new@example.com",
            vx_core::CloudAccountKind::GooglePersonal,
            vx_core::AccountProfile::Personal,
        );
        let mut store = SecretStore::default();
        for (acct, scope) in [
            (
                &old,
                "openid https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/calendar.readonly",
            ),
            (
                &new,
                "openid https://www.googleapis.com/auth/drive.file https://www.googleapis.com/auth/calendar.readonly",
            ),
        ] {
            state.db.upsert_account(acct).unwrap();
            store.set_oauth_token(
                acct.id.to_string(),
                vx_core::config::OAuthTokenRecord {
                    access_token: "at".into(),
                    refresh_token: Some("rt".into()),
                    token_type: "Bearer".into(),
                    scope: Some(scope.into()),
                    expires_at: None,
                    client_id: None,
                },
            );
        }
        store.save(&state.paths).unwrap();
        let (status, body) = send(addr, "GET", "/api/accounts", LOCAL, b"").await;
        assert_eq!(status, 200, "{body}");
        let list = json_of(&body);
        let flag = |email: &str| {
            list.as_array()
                .unwrap()
                .iter()
                .find(|a| a["email"] == email)
                .unwrap()["full_drive_access"]
                .clone()
        };
        assert_eq!(flag("old@example.com"), true);
        assert_eq!(flag("new@example.com"), false);
        let (_, js) = send(addr, "GET", "/app.js", LOCAL, b"").await;
        assert!(js.contains("full_drive_access") && js.contains("Reconnect"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Microsoft refuses because the person's organisation lets only an admin approve apps: the
    /// app says so, says nothing was connected, and gives the link an admin opens to approve.
    #[tokio::test]
    async fn microsoft_admin_refusal_shows_in_the_app_with_the_admin_link() {
        let (addr, state, root) = spawn_app().await;
        let local = format!("{LOCAL}Content-Type: application/json\r\n");
        let ms_id = "11111111-2222-3333-4444-555555555555";
        let (status, body) = send(
            addr,
            "POST",
            "/api/accounts/client",
            &local,
            format!(r#"{{"provider":"microsoft","client_id":"{ms_id}"}}"#).as_bytes(),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = send(
            addr,
            "POST",
            "/api/accounts/connect",
            &local,
            br#"{"provider":"microsoft"}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let auth = url::Url::parse(json_of(&body)["auth_url"].as_str().unwrap()).unwrap();
        let q: std::collections::HashMap<_, _> = auth.query_pairs().into_owned().collect();
        let redirect = url::Url::parse(&q["redirect_uri"]).unwrap();
        let mut back = tokio::net::TcpStream::connect(("127.0.0.1", redirect.port().unwrap()))
            .await
            .unwrap();
        let get = format!(
            "GET /callback?error=access_denied&error_description=AADSTS65001%3a+consent+needed&state={} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            q["state"]
        );
        tokio::io::AsyncWriteExt::write_all(&mut back, get.as_bytes())
            .await
            .unwrap();
        let mut page = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut back, &mut page)
            .await
            .unwrap();
        assert!(page.contains("must approve VXScribe"), "{page}");

        let mut problem = serde_json::Value::Null;
        for _ in 0..50 {
            let (_, body) = send(addr, "GET", "/api/accounts/connect", LOCAL, b"").await;
            problem = json_of(&body)["problem"].clone();
            if !problem.is_null() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let msg = problem["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("an admin of your organisation must approve VXScribe"),
            "{problem}"
        );
        assert!(msg.contains("Nothing was connected"), "{problem}");
        let link = problem["admin_link"].as_str().unwrap_or_default();
        assert!(
            link.starts_with(&format!(
                "https://login.microsoftonline.com/organizations/v2.0/adminconsent?client_id={ms_id}&"
            )),
            "{link}"
        );
        assert!(link.contains("Calendars.Read"), "{link}");
        assert!(
            state.db.list_accounts().unwrap().is_empty(),
            "nothing was connected"
        );
        let (_, js) = send(addr, "GET", "/app.js", LOCAL, b"").await;
        assert!(js.contains("admin_link"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The name notes use for the person recording is a setting, saved like the other defaults.
    #[tokio::test]
    async fn the_hosts_name_in_notes_is_a_setting() {
        let (addr, state, root) = spawn_app().await;
        let local = format!("{LOCAL}Content-Type: application/json\r\n");
        let (_, body) = send(addr, "GET", "/api/settings", LOCAL, b"").await;
        assert!(json_of(&body)["host_name"].is_null(), "{body}");
        let (status, body) = send(
            addr,
            "POST",
            "/api/settings",
            &local,
            br#"{"host_name":"  Alex  "}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(json_of(&body)["host_name"], "Alex");
        let disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state.paths.config_file).unwrap())
                .unwrap();
        assert_eq!(disk["host_name"], "Alex");
        let (_, body) = send(
            addr,
            "POST",
            "/api/settings",
            &local,
            br#"{"host_name":""}"#,
        )
        .await;
        assert!(json_of(&body)["host_name"].is_null(), "{body}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Pressing Connect again replaces the sign-in still waiting (its return address stops
    /// listening), the app can tell a sign-in is waiting, and Cancel ends it.
    #[tokio::test]
    async fn connect_again_replaces_the_waiting_sign_in_and_cancel_ends_it() {
        let (addr, _state, root) = spawn_app().await; // Google is built into the test build
        let local = format!("{LOCAL}Content-Type: application/json\r\n");
        let port = |body: &str| {
            let auth = url::Url::parse(json_of(body)["auth_url"].as_str().unwrap()).unwrap();
            let q: std::collections::HashMap<_, _> = auth.query_pairs().into_owned().collect();
            url::Url::parse(&q["redirect_uri"]).unwrap().port().unwrap()
        };
        let listening = |p: u16| async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            tokio::net::TcpStream::connect(("127.0.0.1", p))
                .await
                .is_ok()
        };
        let google = br#"{"provider":"google"}"#;
        let (status, first) = send(addr, "POST", "/api/accounts/connect", &local, google).await;
        assert_eq!(status, 200, "{first}");
        let (_, second) = send(addr, "POST", "/api/accounts/connect", &local, google).await;
        assert!(
            !listening(port(&first)).await,
            "the first sign-in was replaced"
        );
        assert!(listening(port(&second)).await);
        let (_, body) = send(addr, "GET", "/api/accounts/connect", LOCAL, b"").await;
        assert_eq!(json_of(&body)["pending"], "google", "{body}");
        let (status, body) = send(addr, "DELETE", "/api/accounts/connect", LOCAL, b"").await;
        assert_eq!(status, 200, "{body}");
        let (_, body) = send(addr, "GET", "/api/accounts/connect", LOCAL, b"").await;
        assert!(json_of(&body)["pending"].is_null(), "{body}");
        assert!(!listening(port(&second)).await, "cancelled");
        let (_, js) = send(addr, "GET", "/app.js", LOCAL, b"").await;
        assert!(js.contains("Cancel sign-in"), "the page offers Cancel");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Remove forgets the account on this computer only, and says where to withdraw
    /// VXScribe's access at the provider.
    #[tokio::test]
    async fn remove_says_it_is_local_and_where_to_withdraw_access() {
        let (addr, state, root) = spawn_app().await;
        let acct = vx_core::ConnectedAccount {
            id: Uuid::new_v4(),
            label: "a@example.com".into(),
            email: "a@example.com".into(),
            kind: vx_core::CloudAccountKind::GooglePersonal,
            profile: vx_core::AccountProfile::Personal,
            drive_root_folder_id: None,
            drive_root_folder_name: None,
            calendar_enabled: true,
            drive_enabled: true,
            mail_invite_lookup_enabled: false,
            connected_at: chrono::Utc::now(),
        };
        state.db.upsert_account(&acct).unwrap();
        let (status, body) = send(
            addr,
            "DELETE",
            &format!("/api/accounts/{}", acct.id),
            LOCAL,
            b"",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let note = json_of(&body)["note"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(note.contains("this computer"), "{note}");
        assert!(
            note.contains("https://myaccount.google.com/connections"),
            "{note}"
        );
        let (_, js) = send(addr, "GET", "/app.js", LOCAL, b"").await;
        assert!(js.contains(".note"), "the page shows the note");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A Google sign-in app needs its Client secret too; saving only the ID is refused with a
    /// plain reason instead of failing later, after consent.
    #[tokio::test]
    async fn a_google_sign_in_app_without_its_secret_is_refused() {
        let (addr, _state, root) = spawn_app().await;
        let local = format!("{LOCAL}Content-Type: application/json\r\n");
        let (status, body) = send(
            addr,
            "POST",
            "/api/accounts/client",
            &local,
            br#"{"provider":"google","client_id":"x.apps.googleusercontent.com"}"#,
        )
        .await;
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("Client secret"), "{body}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Settings does not promise a built-in sign-in app this copy may not have, and the setup
    /// wizard keeps its account list up to date while a sign-in is finishing.
    #[tokio::test]
    async fn sign_in_copy_and_wizard_follow_the_real_state() {
        let (addr, _state, root) = spawn_app().await;
        let (_, html) = send(addr, "GET", "/", LOCAL, b"").await;
        assert!(
            !html.contains("ships with its own"),
            "Settings overpromises"
        );
        assert!(
            html.contains("not set"),
            "Settings explains a missing sign-in app"
        );
        let (_, js) = send(addr, "GET", "/settings.js", LOCAL, b"").await;
        assert!(
            !js.contains("setTimeout(() => renderAccounts(list), 4000)"),
            "wizard refreshes only once"
        );
        assert!(js.contains("isConnected"), "wizard polls while it is open");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn the_meeting_page_deletes_a_meeting_after_an_in_page_confirmation() {
        let (addr, state, root) = spawn_app().await;
        let id = Uuid::new_v4();
        let mut m = recording::new_meeting(
            id,
            "Made-up review".into(),
            "desktop".into(),
            vx_core::AccountProfile::Personal,
            Utc::now(),
        );
        m.status = MeetingStatus::Completed;
        std::fs::create_dir_all(&state.paths.recordings_dir).unwrap();
        let audio = state.paths.recordings_dir.join(format!("{id}.wav"));
        std::fs::write(&audio, b"made-up").unwrap();
        m.audio_path = Some(audio.clone());
        state.db.upsert_meeting(&m).unwrap();
        let one = format!("/api/meetings/{id}");

        let (status, copy) = send(addr, "GET", &format!("{one}/drive-copy"), LOCAL, b"").await;
        assert_eq!(status, 200, "{copy}");
        assert!(copy.contains(r#""exists":false"#), "{copy}");
        let (status, body) = send(addr, "DELETE", &one, LOCAL, b"").await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""drive":"none""#), "{body}");
        assert!(state.db.get_meeting(id).unwrap().is_none());
        assert!(!audio.exists());
        assert!(root.join(format!("Trash/files/{id}.wav")).exists());
        assert_eq!(send(addr, "GET", &one, LOCAL, b"").await.0, 404);
        assert_eq!(send(addr, "DELETE", &one, LOCAL, b"").await.0, 404);

        let (_, html) = send(addr, "GET", "/", LOCAL, b"").await;
        assert!(html.contains(r#"id="meeting-delete""#), "delete control");
        assert!(
            html.contains("Move this meeting to the trash?"),
            "in-page confirmation"
        );
        let (_, js) = send(addr, "GET", "/app.js", LOCAL, b"").await;
        assert!(
            js.contains("/drive-copy"),
            "the confirmation asks about Drive"
        );
        assert!(!js.contains("confirm("), "no browser dialog");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browser_meeting_hint_zoom_oauth_and_ics_connector_routes() {
        let (addr, state, root) = spawn_app().await;
        let local = format!("{LOCAL}Content-Type: application/json\r\n");

        // Browser meeting tab hint recognizes Zoom/Meet/NHEP and clears on non-meeting tabs.
        let (status, body) = send(
            addr,
            "POST",
            "/api/autodetect/browser",
            &local,
            br#"{"tabs":[{"title":"NHEP Weekly Sync","url":"https://meet.google.com/abc-defg-hij","audible":true}]}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""detected":"Google Meet""#), "{body}");
        assert!(state.browser_meeting_hint.lock().unwrap().is_some());

        let (status, body) = send(
            addr,
            "POST",
            "/api/autodetect/browser",
            &local,
            br#"{"tabs":[{"title":"News","url":"https://example.com","audible":false}]}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""detected":null"#), "{body}");
        assert!(state.browser_meeting_hint.lock().unwrap().is_none());

        // Zoom OAuth fails closed with 412 when ZOOM_CLIENT_ID is not configured, then builds a
        // real PKCE zoom.us authorize URL once configured.
        let (status, body) = send(
            addr,
            "POST",
            "/api/accounts/connect",
            &local,
            br#"{"provider":"zoom"}"#,
        )
        .await;
        assert_eq!(status, 412, "{body}");
        let (status, body) = send(
            addr,
            "POST",
            "/api/accounts/client",
            &local,
            br#"{"provider":"zoom","client_id":"zoom-cid-1","client_secret":"zoom-sec-1"}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = send(
            addr,
            "POST",
            "/api/accounts/connect",
            &local,
            br#"{"provider":"zoom"}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let auth_url = json_of(&body)["auth_url"].as_str().unwrap().to_owned();
        assert!(auth_url.starts_with("https://zoom.us/oauth/authorize"), "{auth_url}");
        assert!(auth_url.contains("code_challenge_method=S256"), "{auth_url}");
        let _ = send(addr, "DELETE", "/api/accounts/connect", LOCAL, b"").await;

        // ICS connector validates live against the server and refuses non-VCALENDAR payloads.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ics_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for body_str in ["not a calendar", "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nEND:VCALENDAR\r\n"] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/calendar\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body_str.len(),
                    body_str
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let bad_req = format!(r#"{{"url":"http://{ics_addr}/cal.ics"}}"#);
        let (status, body) = send(addr, "POST", "/api/accounts/connect/ics", &local, bad_req.as_bytes()).await;
        assert_eq!(status, 502, "non-VCALENDAR must fail closed: {body}");

        let ok_req = format!(r#"{{"label":"Team Cal","url":"http://{ics_addr}/cal.ics"}}"#);
        let (status, body) = send(addr, "POST", "/api/accounts/connect/ics", &local, ok_req.as_bytes()).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""label":"Team Cal""#), "{body}");

        // Dashboard UI includes Auto-Record bar and all 1-click connectors.
        let (_, html) = send(addr, "GET", "/", LOCAL, b"").await;
        assert!(html.contains(r#"id="btn-auto-record""#), "auto-record button");
        assert!(html.contains(r#"id="connectors-grid""#), "connectors grid");

        let _ = std::fs::remove_dir_all(root);
    }
}

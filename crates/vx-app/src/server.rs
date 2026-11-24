use std::sync::{Arc, RwLock};

use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde_json::json;
use tower_http::cors::CorsLayer;
use vx_audio::PulseRuntimeProbe;
use vx_core::{AppConfig, AudioCapturer, Database, SecretStore, XdgPaths, discover_deepgram_api_key};

use crate::pairing;

#[derive(RustEmbed)]
#[folder = "../../ui/"]
struct EmbeddedUi;

pub struct AppState {
    pub paths: XdgPaths,
    pub config: RwLock<AppConfig>,
    pub secrets: RwLock<SecretStore>,
    pub db: Database,
    pub capturer: Arc<dyn AudioCapturer>,
}

impl AppState {
    pub fn new(
        paths: XdgPaths,
        config: AppConfig,
        secrets: SecretStore,
        db: Database,
        capturer: Arc<dyn AudioCapturer>,
    ) -> Self {
        Self {
            paths,
            config: RwLock::new(config),
            secrets: RwLock::new(secrets),
            db,
            capturer,
        }
    }
}

/// Core HTTP/WS router. Worker 4 expands all API endpoints (record/stop, WebSocket L/R meters,
/// calendar events, provider settings + "Refresh to Newest", OAuth start/callback, meeting library,
/// Android upload ingest, and QR device auth middleware).
pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(health_handler))
        .route("/api/meetings", get(list_meetings_handler))
        .route("/api/models", get(list_models_handler))
        .route("/api/models/refresh", post(refresh_models_handler))
        .route("/api/pairing/qr", post(create_pairing_qr_handler))
        .route("/download/vxscribe.apk", get(download_apk_handler))
        .fallback(static_ui_handler)
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let active_session = state.capturer.active_session().await;
    let audio_probe = PulseRuntimeProbe::probe();
    let deepgram_ready = state
        .secrets
        .read()
        .ok()
        .and_then(|s| s.resolve_provider_key(vx_core::ProviderVendor::Deepgram))
        .is_some()
        || discover_deepgram_api_key().is_some();

    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "recording_active": active_session.is_some(),
        "active_session_id": active_session,
        "deepgram_key_ready": deepgram_ready,
        "audio_runtime": audio_probe,
    }))
}

async fn list_meetings_handler(State(state): State<Arc<AppState>>) -> Response {
    match state.db.list_meetings(100) {
        Ok(meetings) => Json(meetings).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn list_models_handler(State(state): State<Arc<AppState>>) -> Response {
    match state.db.list_cached_models(None) {
        Ok(models) => Json(models).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn refresh_models_handler(State(state): State<Arc<AppState>>) -> Response {
    let secrets = match state.secrets.read() {
        Ok(guard) => guard.clone(),
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "secret store lock poisoned" })),
            )
                .into_response();
        }
    };
    let manager = vx_providers::ProviderCatalogManager::new();
    match manager.refresh_all_configured(&state.db, &secrets).await {
        Ok(reports) => Json(reports).into_response(),
        Err(err) => (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn create_pairing_qr_handler(State(state): State<Arc<AppState>>) -> Response {
    let base_url = state
        .config
        .read()
        .ok()
        .and_then(|c| c.external_base_url.clone().or_else(|| Some(format!("http://{}", c.bind_addr))))
        .unwrap_or_else(|| "http://127.0.0.1:47821".to_string());

    match pairing::issue_device_pairing(&state.db, "Android Companion", "android", &base_url) {
        Ok(bundle) => Json(bundle).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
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
            Json(json!({
                "error": "vxscribe.apk not built yet",
                "expected_path": apk_path,
            })),
        )
            .into_response(),
    }
}

async fn static_ui_handler(uri: Uri) -> Response {
    let raw_path = uri.path().trim_start_matches('/');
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

//! Settings > Providers and the first-run wizard: which speech-to-text and notes providers
//! exist, whether each has a key (never the key itself), saving keys to `secrets.json`, a real tiny
//! Test request per provider, and saving the defaults to `config.json`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use serde::Deserialize;
use serde_json::{Value, json};
use vx_core::{
    AccountProfile, AppConfig, AudioFormat, ChannelLayout, LlmMessage, LlmProvider, LlmRequest,
    ModelCapability, ProviderVendor, SecretKeySource, SecretStore, SttProvider, SttRequest,
    VxError, VxResult, provider_key_name,
};
use vx_providers::{LlmRouter, SttRouter};

use crate::auth::Caller;
use crate::server::{ApiResult, AppState, require_local_owner};

struct ProviderInfo {
    vendor: ProviderVendor,
    label: &'static str,
    /// Default model per capability; `None` means the provider does not offer it.
    stt: Option<&'static str>,
    llm: Option<&'static str>,
    /// Why a listed provider cannot be selected yet.
    unavailable: Option<&'static str>,
}

const PROVIDERS: &[ProviderInfo] = &[
    p(ProviderVendor::Deepgram, "Deepgram", Some("nova-3"), None),
    p(
        ProviderVendor::OpenAi,
        "OpenAI",
        Some("gpt-4o-transcribe"),
        Some("gpt-4.1-mini"),
    ),
    p(
        ProviderVendor::Groq,
        "Groq",
        Some("whisper-large-v3-turbo"),
        None,
    ),
    p(
        ProviderVendor::AssemblyAi,
        "AssemblyAI",
        Some("universal-2"),
        None,
    ),
    p(
        ProviderVendor::Gemini,
        "Google Gemini",
        Some("gemini-4-hydrogen"),
        Some("gemini-4-hydrogen"),
    ),
    p(
        ProviderVendor::OpenRouter,
        "OpenRouter",
        Some("google/gemini-2.5-flash"),
        Some("openai/gpt-4.1-mini"),
    ),
    p(
        ProviderVendor::Anthropic,
        "Anthropic",
        None,
        Some("claude-sonnet-4-5"),
    ),
    p(
        ProviderVendor::LocalCli,
        "Claude or Codex on this computer",
        None,
        Some("claude"),
    ),
    p(
        ProviderVendor::LocalWhisper,
        "Local Whisper (free, on-device)",
        Some("small.en"),
        None,
    ),
];

const fn p(
    vendor: ProviderVendor,
    label: &'static str,
    stt: Option<&'static str>,
    llm: Option<&'static str>,
) -> ProviderInfo {
    ProviderInfo {
        vendor,
        label,
        stt,
        llm,
        unavailable: None,
    }
}

/// The name people know a provider by ("OpenRouter"), from its id ("openrouter"); an unknown id
/// is returned capitalized.
pub fn vendor_label(id: &str) -> String {
    PROVIDERS
        .iter()
        .find(|p| p.vendor.as_str() == id)
        .map(|p| p.label.to_owned())
        .unwrap_or_else(|| {
            let mut name = id.to_owned();
            if let Some(first) = name.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            name
        })
}

/// Speech-to-text and notes providers only: the recorder has no text-to-speech.
fn info(vendor: ProviderVendor) -> VxResult<&'static ProviderInfo> {
    PROVIDERS
        .iter()
        .find(|p| p.vendor == vendor)
        .ok_or_else(|| VxError::InvalidInput(format!("{} is not offered", vendor.as_str())))
}

fn default_model(info: &ProviderInfo, cap: ModelCapability) -> Option<&'static str> {
    match cap {
        ModelCapability::Stt => info.stt,
        ModelCapability::Llm => info.llm,
        ModelCapability::Tts | ModelCapability::Other => None,
    }
}

/// Default speech-to-text model for a vendor.
pub fn default_stt_model_for(vendor: ProviderVendor) -> Option<&'static str> {
    PROVIDERS.iter().find(|p| p.vendor == vendor).and_then(|p| p.stt)
}

/// Last four characters at most, and nothing for short keys, so a saved key is never shown whole.
pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 12 {
        return "••••".into();
    }
    format!(
        "••••{}",
        chars[chars.len() - 4..].iter().collect::<String>()
    )
}

fn key_status(secrets: &SecretStore, vendor: ProviderVendor) -> Value {
    if vendor == ProviderVendor::LocalCli {
        let found: Vec<&str> = ["claude", "codex"]
            .into_iter()
            .filter(|b| vx_providers::llm::find_cli(b).is_some())
            .collect();
        return json!({ "configured": !found.is_empty(), "source": "cli", "detail": found.join(", ") });
    }
    if vendor == ProviderVendor::LocalWhisper {
        let ready = vx_providers::local_whisper::available();
        let cached = vx_providers::local_whisper::cached_models();
        let detail = if cached.is_empty() {
            "faster-whisper".to_owned()
        } else {
            format!("faster-whisper ({})", cached.join(", "))
        };
        return json!({ "configured": ready, "source": "local", "detail": detail });
    }
    if provider_key_name(vendor).is_none() {
        return json!({ "configured": false, "source": null });
    }
    match secrets.resolve_provider_key(vendor) {
        None => json!({ "configured": false, "source": null }),
        Some((key, source)) => {
            let (source, path) = match source {
                SecretKeySource::VxSecretStore => ("saved", None),
                SecretKeySource::ProcessEnv => ("environment", None),
                SecretKeySource::ShellProfileFile(p) => ("detected", Some(p)),
            };
            json!({ "configured": true, "source": source, "path": path, "masked": mask_key(&key) })
        }
    }
}

/// The OAuth app each "Connect" button signs in with: (provider, client id name, secret name).
/// Same names `accounts::provider_config` reads, in `secrets.json`, the environment, or built in.
const OAUTH_CLIENTS: &[(&str, &str, Option<&str>)] = &[
    ("google", "GOOGLE_CLIENT_ID", Some("GOOGLE_CLIENT_SECRET")),
    ("microsoft", "MS_CLIENT_ID", None),
    ("zoom", "ZOOM_CLIENT_ID", Some("ZOOM_CLIENT_SECRET")),
];

fn oauth_client(provider: &str) -> VxResult<(&'static str, Option<&'static str>)> {
    OAUTH_CLIENTS
        .iter()
        .find(|(p, ..)| *p == provider)
        .map(|(_, id, secret)| (*id, *secret))
        .ok_or_else(|| {
            VxError::InvalidInput(format!(
                "unknown provider {provider:?}; expected google, microsoft, or zoom"
            ))
        })
}

/// Configured or not, and only ever masked.
fn named_secret_status(secrets: &SecretStore, name: &str, builtin: Option<&str>) -> Value {
    let saved = secrets.get_api_key(name).map(|v| ("saved", v.to_owned()));
    let env = || std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    match saved.or_else(|| env().map(|v| ("environment", v))) {
        Some((source, v)) => {
            json!({ "configured": true, "source": source, "masked": mask_key(&v) })
        }
        // Built into the binary: nothing of the value is shown.
        None if builtin.is_some() => json!({ "configured": true, "source": "built_in" }),
        None => json!({ "configured": false, "source": null }),
    }
}

/// What a recording made now needs and still lacks, in words for the home screen and setup.
pub fn readiness(state: &AppState, config: &AppConfig, secrets: &SecretStore) -> VxResult<Value> {
    let label = |v: ProviderVendor| {
        PROVIDERS
            .iter()
            .find(|p| p.vendor == v)
            .map_or("", |p| p.label)
    };
    let has_key = |v: ProviderVendor| {
        (provider_key_name(v).is_none()
            && v != ProviderVendor::LocalCli
            && v != ProviderVendor::LocalWhisper)
            || key_status(secrets, v)["configured"] == true
    };
    let stt = has_key(config.default_stt_vendor);
    let llm = has_key(config.default_llm_vendor);
    let drive = state.db.list_accounts()?.iter().any(|a| {
        matches!(
            a.kind,
            vx_core::CloudAccountKind::GooglePersonal | vx_core::CloudAccountKind::GoogleWorkspace
        )
    });
    let google_app = named_secret_status(
        secrets,
        "GOOGLE_CLIENT_ID",
        state.oauth_builtin.google_client_id,
    )["configured"]
        == true;
    let mut missing = Vec::new();
    if !stt {
        missing.push(format!(
            "{} API key, for the transcript (Settings › Providers)",
            label(config.default_stt_vendor)
        ));
    }
    if !llm {
        missing.push(format!(
            "{} API key, for the notes (Settings › Providers)",
            label(config.default_llm_vendor)
        ));
    }
    if !drive && !google_app {
        missing.push("A Google sign-in app, so you can connect Google Drive, then a Google account for Drive".to_string());
    } else if !drive {
        missing.push("Google account for Drive (Connect Google)".to_string());
    }
    let recording_now = if !stt {
        "Until then, each recording is kept on this computer and finishes by itself once the key is added."
    } else if !llm {
        "Until then, each recording gets its transcript, and the notes follow by themselves once the key is added."
    } else if !drive {
        "Until then, recordings get a transcript and notes but stay on this computer (not uploaded to Google Drive)."
    } else {
        "Recordings get a transcript and notes, and are saved to Google Drive."
    };
    Ok(json!({
        "ready": missing.is_empty(),
        "missing": missing,
        "recording_now": recording_now,
        "google_sign_in_app": google_app,
    }))
}

/// A key or account was just saved: meetings parked for one try again now.
pub fn wake_waiting(state: &AppState) {
    match state.db.release_waiting_jobs() {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            jobs = n,
            "requeued jobs that were waiting for a key or account"
        ),
        Err(err) => tracing::error!(error = %err, "could not requeue waiting jobs"),
    }
}

fn caps_json(config: &AppConfig) -> Value {
    json!({
        "stt": { "vendor": config.default_stt_vendor, "model": config.default_stt_model },
        "llm": { "vendor": config.default_llm_vendor, "model": config.default_llm_model },
    })
}

fn view(state: &AppState) -> VxResult<Value> {
    let secrets = SecretStore::load(&state.paths)?;
    let config = state
        .config
        .read()
        .map_err(|_| VxError::Config("config lock poisoned".into()))?
        .clone();
    let tests = state
        .provider_tests
        .lock()
        .map_err(|_| VxError::Config("lock poisoned".into()))?
        .clone();
    let providers: Vec<Value> = PROVIDERS
        .iter()
        .map(|p| {
            let v = p.vendor;
            let vendor_tests: serde_json::Map<String, Value> = tests
                .iter()
                .filter(|((tv, _), _)| *tv == v)
                .map(|((_, cap), r)| (cap_name(*cap).to_string(), r.clone()))
                .collect();
            json!({
                "vendor": v,
                "label": p.label,
                "models": { "stt": p.stt, "llm": p.llm },
                "needs_key": provider_key_name(v).is_some(),
                "key_name": provider_key_name(v),
                "unavailable": p.unavailable,
                "key": key_status(&secrets, v),
                "tests": vendor_tests,
            })
        })
        .collect();
    let mut out = caps_json(&config);
    out["first_run"] =
        json!(!state.paths.config_file.exists() && !state.paths.secrets_file.exists());
    out["default_profile"] = json!(config.default_profile);
    out["work_domains"] = json!(config.work_domains);
    out["host_name"] = json!(config.host_name);
    out["auto_detect_meetings"] = json!(config.auto_detect_meetings);
    out["auto_transcribe_local"] = json!(config.auto_transcribe_local);
    out["readiness"] = readiness(state, &config, &secrets)?;
    out["providers"] = json!(providers);
    let builtin = &state.oauth_builtin;
    out["oauth_clients"] = OAUTH_CLIENTS
        .iter()
        .map(|(provider, id, secret)| {
            json!({
                "provider": provider,
                "client_id_name": id,
                "client_id": named_secret_status(&secrets, id, builtin.get(id)),
                // The built-in secret only pairs with the built-in ID.
                "client_secret": secret.map(|s| {
                    let paired = secrets.get_api_key(id).is_none() && std::env::var(id).is_err();
                    named_secret_status(&secrets, s, builtin.get(s).filter(|_| paired))
                }),
            })
        })
        .collect();
    Ok(out)
}

fn cap_name(cap: ModelCapability) -> &'static str {
    match cap {
        ModelCapability::Stt => "stt",
        ModelCapability::Llm => "llm",
        ModelCapability::Tts => "tts",
        ModelCapability::Other => "other",
    }
}

pub async fn get_settings(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> ApiResult<Json<Value>> {
    require_local_owner(&caller)?;
    Ok(Json(view(&state)?))
}

fn clean_key(raw: &str) -> VxResult<String> {
    let key = raw.trim();
    if key.is_empty() || key.len() > 512 || !key.chars().all(|c| c.is_ascii_graphic()) {
        return Err(VxError::InvalidInput(
            "that does not look like an API key (empty, too long, or contains spaces)".into(),
        ));
    }
    Ok(key.to_string())
}

fn key_name(vendor: ProviderVendor) -> VxResult<&'static str> {
    provider_key_name(vendor).ok_or_else(|| {
        VxError::InvalidInput(format!("{} does not use an API key", vendor.as_str()))
    })
}

/// Re-read from disk under the shared lock so OAuth tokens written meanwhile are never lost.
async fn update_secrets(state: &AppState, f: impl FnOnce(&mut SecretStore)) -> VxResult<()> {
    let _guard = crate::accounts::SECRETS_WRITE.lock().await;
    let mut store = SecretStore::load(&state.paths)?;
    f(&mut store);
    store.save(&state.paths)?;
    if let Ok(mut snapshot) = state.secrets.write() {
        *snapshot = store;
    }
    Ok(())
}

fn forget_tests(state: &AppState, vendor: ProviderVendor) {
    if let Ok(mut tests) = state.provider_tests.lock() {
        tests.retain(|(v, _), _| *v != vendor);
    }
}

#[derive(Deserialize)]
pub struct KeyRequest {
    vendor: ProviderVendor,
    #[serde(default)]
    api_key: Option<String>,
}

pub async fn save_key(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<KeyRequest>,
) -> ApiResult<Json<Value>> {
    require_local_owner(&caller)?;
    let name = key_name(req.vendor)?;
    let key = clean_key(req.api_key.as_deref().unwrap_or_default())?;
    update_secrets(&state, |s| s.set_api_key(name, key)).await?;
    forget_tests(&state, req.vendor);
    wake_waiting(&state);
    tracing::info!(vendor = req.vendor.as_str(), "provider API key saved");
    Ok(Json(view(&state)?))
}

pub async fn remove_key(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<KeyRequest>,
) -> ApiResult<Json<Value>> {
    require_local_owner(&caller)?;
    let name = key_name(req.vendor)?;
    update_secrets(&state, |s| {
        s.remove_api_key(name);
    })
    .await?;
    forget_tests(&state, req.vendor);
    tracing::info!(vendor = req.vendor.as_str(), "provider API key removed");
    Ok(Json(view(&state)?))
}

#[derive(Deserialize)]
pub struct OAuthClientRequest {
    provider: String,
    #[serde(default)]
    client_id: Option<String>,
    /// Google desktop clients have one; empty or absent removes a previously saved one.
    #[serde(default)]
    client_secret: Option<String>,
}

pub async fn save_oauth_client(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<OAuthClientRequest>,
) -> ApiResult<Json<Value>> {
    require_local_owner(&caller)?;
    let (id_name, secret_name) = oauth_client(&req.provider)?;
    let id = clean_key(req.client_id.as_deref().unwrap_or_default())?;
    let secret = match req.client_secret.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() && secret_name.is_some() => Some(clean_key(s)?),
        _ => None,
    };
    // Google's token exchange for a Desktop app client needs its secret; without it the
    // sign-in would fail only after consent.
    if secret_name.is_some() && secret.is_none() {
        return Err(VxError::InvalidInput(
            "A Google sign-in app needs both its Client ID and its Client secret (Google Cloud › Credentials › your Desktop app client).".into(),
        )
        .into());
    }
    update_secrets(&state, |s| {
        s.set_api_key(id_name, id);
        if let Some(name) = secret_name {
            match secret {
                Some(v) => s.set_api_key(name, v),
                None => {
                    s.remove_api_key(name);
                }
            }
        }
    })
    .await?;
    tracing::info!(provider = %req.provider, "OAuth client saved");
    Ok(Json(view(&state)?))
}

pub async fn remove_oauth_client(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<OAuthClientRequest>,
) -> ApiResult<Json<Value>> {
    require_local_owner(&caller)?;
    let (id_name, secret_name) = oauth_client(&req.provider)?;
    update_secrets(&state, |s| {
        s.remove_api_key(id_name);
        if let Some(name) = secret_name {
            s.remove_api_key(name);
        }
    })
    .await?;
    tracing::info!(provider = %req.provider, "OAuth client removed");
    Ok(Json(view(&state)?))
}

#[derive(Deserialize)]
pub struct TestRequest {
    capability: ModelCapability,
    vendor: ProviderVendor,
    #[serde(default)]
    model: Option<String>,
    /// A key typed but not saved yet: tested as-is, and saved only if the test passes.
    #[serde(default)]
    api_key: Option<String>,
}

const TEST_TIMEOUT: Duration = Duration::from_secs(90);
/// 3 s of speech ("Testing, one, two, three."), 16 kHz mono FLAC.
const TEST_CLIP: &[u8] = include_bytes!("../assets/provider-test.flac");

/// Runs one real, tiny request (a 3 s spoken clip or a one-word reply).
/// A failed test is a normal answer (`ok: false`), not an HTTP error.
pub async fn test_provider(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<TestRequest>,
) -> ApiResult<Json<Value>> {
    require_local_owner(&caller)?;
    let p = info(req.vendor)?;
    let cap = req.capability;
    let fallback = default_model(p, cap).ok_or_else(|| {
        VxError::InvalidInput(format!("{} does not offer {}", p.label, cap_name(cap)))
    })?;
    if let Some(why) = p.unavailable {
        return Err(VxError::InvalidInput(why.into()).into());
    }
    let model = match req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        Some(m) => clean_model(req.vendor, m)?,
        None => current_model(&state, cap, req.vendor).unwrap_or_else(|| fallback.to_string()),
    };
    let typed = req.api_key.as_deref().map(clean_key).transpose()?;
    if typed.is_some() {
        key_name(req.vendor)?;
    }

    let started = Instant::now();
    let outcome = match tokio::time::timeout(
        TEST_TIMEOUT,
        run_test(&state, cap, req.vendor, &model, typed.clone()),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => Err(VxError::Provider {
            provider: req.vendor.as_str().into(),
            detail: "no answer within 90 seconds".into(),
        }),
    };
    let (ok, message) = match outcome {
        Ok(m) => (true, m),
        Err(e) => (false, e.to_string()),
    };
    if ok && let Some(key) = typed {
        let name = key_name(req.vendor)?;
        update_secrets(&state, |s| s.set_api_key(name, key)).await?;
        forget_tests(&state, req.vendor);
    }
    let result = json!({
        "ok": ok,
        "message": message,
        "model": model,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "at": chrono::Utc::now(),
    });
    tracing::info!(
        vendor = req.vendor.as_str(),
        capability = cap_name(cap),
        ok,
        "provider test"
    );
    if let Ok(mut tests) = state.provider_tests.lock() {
        tests.insert((req.vendor, cap), result.clone());
    }
    Ok(Json(result))
}

#[derive(Deserialize)]
pub struct VerifyKeyRequest {
    vendor: ProviderVendor,
    /// A key typed but not saved yet. Without one, the key this daemon already uses is checked.
    #[serde(default)]
    api_key: Option<String>,
}

/// Free key check (Deepgram `GET /v1/projects`: no audio, no credits) of the key typed in or,
/// with none typed, of the key this daemon already finds (saved, environment or shell profile).
/// A typed key that Deepgram accepts is saved to `secrets.json`. The answer never holds the key.
pub async fn verify_key(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<VerifyKeyRequest>,
) -> ApiResult<Json<Value>> {
    require_local_owner(&caller)?;
    if req.vendor != ProviderVendor::Deepgram {
        return Err(VxError::InvalidInput(
            "only the Deepgram key has a free check; use Test for other providers".into(),
        )
        .into());
    }
    let typed = req.api_key.as_deref().map(clean_key).transpose()?;
    let (key, source) = match typed.clone() {
        Some(k) => (k, "typed"),
        None => {
            let secrets = SecretStore::load(&state.paths)?;
            match secrets.resolve_provider_key(ProviderVendor::Deepgram) {
                Some((k, _)) => (k, "found"),
                None => {
                    return Ok(Json(json!({
                        "ok": false,
                        "configured": false,
                        "saved": false,
                        "message": "No Deepgram API key is set up on this computer yet.",
                    })));
                }
            }
        }
    };
    let check = vx_providers::keycheck::check_deepgram_key(&key).await;
    drop(key);
    let saved = check.is_valid() && typed.is_some();
    if saved && let Some(k) = typed {
        let name = key_name(ProviderVendor::Deepgram)?;
        update_secrets(&state, |s| s.set_api_key(name, k)).await?;
        forget_tests(&state, ProviderVendor::Deepgram);
        wake_waiting(&state);
    }
    tracing::info!(ok = check.is_valid(), source, saved, "Deepgram key check");
    let secrets = SecretStore::load(&state.paths)?;
    Ok(Json(json!({
        "ok": check.is_valid(),
        "configured": true,
        "saved": saved,
        "checked": source,
        "message": check.message(),
        "key": key_status(&secrets, ProviderVendor::Deepgram),
    })))
}

fn current_model(state: &AppState, cap: ModelCapability, vendor: ProviderVendor) -> Option<String> {
    let c = state.config.read().ok()?;
    let (v, m) = match cap {
        ModelCapability::Stt => (c.default_stt_vendor, &c.default_stt_model),
        ModelCapability::Llm => (c.default_llm_vendor, &c.default_llm_model),
        ModelCapability::Tts | ModelCapability::Other => return None,
    };
    (v == vendor).then(|| m.clone())
}

async fn run_test(
    state: &AppState,
    cap: ModelCapability,
    vendor: ProviderVendor,
    model: &str,
    key: Option<String>,
) -> VxResult<String> {
    match cap {
        ModelCapability::Stt => {
            let mut stt = SttRouter::new(vendor, model);
            if let Some(k) = key {
                stt = stt.with_api_key(k);
            }
            tokio::fs::create_dir_all(&state.paths.state_dir).await?;
            let path = state
                .paths
                .state_dir
                .join(format!("provider-test-{}.flac", uuid::Uuid::new_v4()));
            // Real speech: providers answer silence with no words, which reads as a failure.
            tokio::fs::write(&path, TEST_CLIP).await?;
            let result = stt
                .transcribe(SttRequest {
                    audio_path: path.clone(),
                    format: AudioFormat::Flac,
                    layout: ChannelLayout::MonoExternal,
                    model_id: None,
                    language: None,
                    enable_diarization: false,
                    enable_multichannel: false,
                    keyterms: Vec::new(),
                })
                .await;
            let _ = tokio::fs::remove_file(&path).await;
            let heard: String = result?.full_text.trim().chars().take(60).collect();
            Ok(format!("Heard: \"{heard}\""))
        }
        ModelCapability::Llm => {
            let mut llm = LlmRouter::new(vendor, model);
            if let Some(k) = key {
                llm = llm.with_api_key(k);
            }
            let reply = llm
                .complete(LlmRequest {
                    model_id: None,
                    messages: vec![LlmMessage {
                        role: "user".into(),
                        content: "Reply with the single word OK.".into(),
                    }],
                    temperature: None,
                    max_tokens: None,
                    expect_json: false,
                })
                .await?;
            let said: String = reply.content.trim().chars().take(40).collect();
            Ok(format!("Model replied: {said}"))
        }
        ModelCapability::Tts | ModelCapability::Other => Err(VxError::InvalidInput(
            "only speech-to-text and notes can be tested".into(),
        )),
    }
}

fn clean_model(vendor: ProviderVendor, model: &str) -> VxResult<String> {
    let model = model.trim();
    if model.is_empty() || model.len() > 200 || model.chars().any(char::is_control) {
        return Err(VxError::InvalidInput(
            "model name is empty or not valid".into(),
        ));
    }
    if vendor == ProviderVendor::LocalCli {
        vx_providers::llm::cli_argv(model)?;
    }
    if vendor == ProviderVendor::LocalWhisper {
        vx_providers::local_whisper::validate_model_id(model)?;
    }
    Ok(model.to_string())
}

#[derive(Deserialize)]
pub struct ModelsQuery {
    /// Call the provider's live models endpoint now (Settings open, Refresh); otherwise the cache.
    #[serde(default)]
    refresh: bool,
}

/// `GET /api/providers/{vendor}/models`: every model the provider lists, for the Settings picker.
/// A missing key or failed call comes back as `error` (with the last good list, if any), never as
/// an empty answer without one.
pub async fn provider_models(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Path(vendor): Path<ProviderVendor>,
    Query(query): Query<ModelsQuery>,
) -> ApiResult<Json<Value>> {
    require_local_owner(&caller)?;
    let p = info(vendor)?;
    if let Some(why) = p.unavailable {
        return Ok(Json(json!({
            "vendor": vendor, "source": "none", "endpoint": null, "error": why, "models": [],
            "unclassified": 0,
        })));
    }
    if vendor == ProviderVendor::LocalCli {
        let models: Vec<Value> = ["claude", "codex"]
            .iter()
            .map(|m| json!({ "model_id": m, "display_name": m, "capabilities": ["llm"], "recommended_for": [] }))
            .collect();
        return Ok(Json(json!({
            "vendor": vendor, "source": "fixed", "endpoint": null, "error": null,
            "note": "Runs the claude or codex command installed on this computer; there is no model list to fetch.",
            "models": models, "unclassified": 0,
        })));
    }
    if vendor == ProviderVendor::LocalWhisper {
        let cached = vx_providers::local_whisper::cached_models();
        let models: Vec<Value> = vx_providers::local_whisper::KNOWN_MODELS
            .iter()
            .map(|m| {
                let is_cached = cached.iter().any(|c| c == m);
                let label = if is_cached {
                    format!("{m} (downloaded)")
                } else {
                    (*m).to_owned()
                };
                let rec = if *m == vx_providers::local_whisper::DEFAULT_MODEL {
                    vec!["stt"]
                } else {
                    Vec::new()
                };
                json!({
                    "model_id": m,
                    "display_name": label,
                    "capabilities": ["stt"],
                    "recommended_for": rec,
                })
            })
            .collect();
        let note = if cached.is_empty() {
            "Free on-device Whisper models via faster-whisper (downloads on first use).".to_owned()
        } else {
            format!(
                "Free on-device Whisper models (ready offline: {}).",
                cached.join(", ")
            )
        };
        return Ok(Json(json!({
            "vendor": vendor, "source": "fixed", "endpoint": null, "error": null,
            "note": note, "models": models, "unclassified": 0,
        })));
    }
    let secrets = SecretStore::load(&state.paths)?;
    let list = vx_providers::ProviderCatalogManager::new()
        .provider_models(&state.db, &secrets, vendor, query.refresh)
        .await?;
    tracing::info!(
        vendor = vendor.as_str(),
        source = ?list.source,
        models = list.models.len(),
        unclassified = list.unclassified,
        pages = ?list.pages,
        error = list.error.as_deref().unwrap_or(""),
        "provider model list"
    );
    Ok(Json(json!(list)))
}

#[derive(Deserialize)]
pub struct Choice {
    vendor: ProviderVendor,
    model: String,
}

#[derive(Deserialize)]
pub struct SettingsUpdate {
    stt: Option<Choice>,
    llm: Option<Choice>,
    default_profile: Option<AccountProfile>,
    work_domains: Option<Vec<String>>,
    /// Empty clears it.
    host_name: Option<String>,
    auto_detect_meetings: Option<bool>,
    auto_transcribe_local: Option<bool>,
}

static CONFIG_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Persist `auto_detect_meetings` to `config.json` and live `AppState` (shared by Tray, Dashboard, and Extension).
pub async fn set_auto_detect_meetings(state: &AppState, on: bool) -> VxResult<bool> {
    let _guard = CONFIG_WRITE.lock().await;
    let mut disk = AppConfig::load_or_default(&state.paths)?;
    disk.auto_detect_meetings = on;
    disk.save(&state.paths)?;
    let mut live = state
        .config
        .write()
        .map_err(|_| VxError::Config("config lock poisoned".into()))?;
    live.auto_detect_meetings = on;
    tracing::info!(auto_detect_meetings = on, "auto-record toggle updated");
    Ok(on)
}

type Apply = Box<dyn Fn(&mut AppConfig) + Send>;

fn choice(
    c: Choice,
    cap: ModelCapability,
    set: fn(&mut AppConfig, ProviderVendor, String),
) -> VxResult<Apply> {
    let p = info(c.vendor)?;
    if default_model(p, cap).is_none() {
        return Err(VxError::InvalidInput(format!(
            "{} does not offer {}",
            p.label,
            cap_name(cap)
        )));
    }
    if let Some(why) = p.unavailable {
        return Err(VxError::InvalidInput(why.into()));
    }
    let model = clean_model(c.vendor, &c.model)?;
    let vendor = c.vendor;
    Ok(Box::new(move |cfg| set(cfg, vendor, model.clone())))
}

/// Saves only the fields sent. Applied to the file on disk (not the in-memory config, which holds
/// `--bind`/`--external-url` overrides) and mirrored in memory, so the next job uses it at once.
pub async fn update_settings(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<SettingsUpdate>,
) -> ApiResult<Json<Value>> {
    require_local_owner(&caller)?;
    let mut changes: Vec<Apply> = Vec::new();
    if let Some(c) = req.stt {
        changes.push(choice(c, ModelCapability::Stt, |cfg, v, m| {
            cfg.default_stt_vendor = v;
            cfg.default_stt_model = m;
        })?);
    }
    if let Some(c) = req.llm {
        changes.push(choice(c, ModelCapability::Llm, |cfg, v, m| {
            cfg.default_llm_vendor = v;
            cfg.default_llm_model = m;
        })?);
    }
    if let Some(profile) = req.default_profile {
        changes.push(Box::new(move |cfg| cfg.default_profile = profile));
    }
    if let Some(on) = req.auto_detect_meetings {
        changes.push(Box::new(move |cfg| cfg.auto_detect_meetings = on));
    }
    if let Some(on) = req.auto_transcribe_local {
        changes.push(Box::new(move |cfg| cfg.auto_transcribe_local = on));
    }
    if let Some(name) = req.host_name {
        let name: String = name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect();
        let name = Some(name).filter(|n| !n.is_empty());
        changes.push(Box::new(move |cfg| cfg.host_name = name.clone()));
    }
    if let Some(domains) = req.work_domains {
        let mut clean = Vec::new();
        for d in domains {
            let d = d.trim().trim_start_matches('@').to_ascii_lowercase();
            if d.is_empty() {
                continue;
            }
            if d.len() > 253
                || !d.contains('.')
                || !d
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
            {
                return Err(VxError::InvalidInput(format!("{d:?} is not an email domain")).into());
            }
            clean.push(d);
        }
        changes.push(Box::new(move |cfg| cfg.work_domains = clean.clone()));
    }

    {
        let _guard = CONFIG_WRITE.lock().await;
        let mut disk = AppConfig::load_or_default(&state.paths)?;
        changes.iter().for_each(|f| f(&mut disk));
        disk.save(&state.paths)?;
        let mut live = state
            .config
            .write()
            .map_err(|_| VxError::Config("config lock poisoned".into()))?;
        changes.iter().for_each(|f| f(&mut live));
    }
    tracing::info!("settings saved");
    Ok(Json(view(&state)?))
}

#[cfg(test)]
mod readiness_tests {
    use super::*;
    use crate::test_support::test_state;

    #[test]
    fn a_clean_install_says_what_is_missing_and_what_a_recording_made_now_does() {
        let (mut state, root) = test_state();
        std::sync::Arc::get_mut(&mut state).unwrap().oauth_builtin =
            crate::accounts::BuiltinClients::default();
        let config = state.config.read().unwrap().clone();
        // Saved keys only: DEEPGRAM_API_KEY / OPENROUTER_API_KEY in this machine's environment or
        // ~/.profile / ~/.bashrc must not make a clean install look configured.
        let r = readiness(&state, &config, &SecretStore::default().saved_keys_only()).unwrap();
        assert_eq!(r["ready"], false, "{r}");
        let missing = r["missing"].to_string();
        for needed in ["Deepgram", "OpenRouter", "Google sign-in app", "Drive"] {
            assert!(missing.contains(needed), "{needed}: {missing}");
        }
        let now = r["recording_now"].as_str().unwrap();
        assert!(
            now.contains("kept on this computer") && now.contains("by itself"),
            "{now}"
        );

        let mut keys = SecretStore::default().saved_keys_only();
        keys.set_api_key("DEEPGRAM_API_KEY", "dg_made_up_test_key_0001");
        keys.set_api_key("OPENROUTER_API_KEY", "or_made_up_test_key_0001");
        let r = readiness(&state, &config, &keys).unwrap();
        assert!(
            r["recording_now"]
                .as_str()
                .unwrap()
                .contains("not uploaded"),
            "{r}"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_never_show_more_than_the_last_four() {
        assert_eq!(mask_key("dg_0123456789abcdef"), "••••cdef");
        assert_eq!(mask_key("short-key"), "••••");
        assert_eq!(mask_key(""), "••••");
    }

    #[test]
    fn every_vendor_is_listed_once() {
        use ProviderVendor::*;
        for v in [
            Deepgram,
            OpenRouter,
            OpenAi,
            Anthropic,
            Groq,
            AssemblyAi,
            Gemini,
            LocalWhisper,
            LocalCli,
        ] {
            assert_eq!(
                PROVIDERS.iter().filter(|p| p.vendor == v).count(),
                1,
                "{v:?}"
            );
        }
    }

    #[test]
    fn no_provider_offers_text_to_speech() {
        assert!(
            PROVIDERS
                .iter()
                .all(|p| p.vendor != ProviderVendor::ElevenLabs)
        );
        assert!(
            PROVIDERS
                .iter()
                .all(|p| default_model(p, ModelCapability::Tts).is_none())
        );
    }

    #[test]
    fn keys_with_spaces_or_nothing_are_rejected() {
        assert!(clean_key("  abc123  ").is_ok_and(|k| k == "abc123"));
        assert!(clean_key("   ").is_err());
        assert!(clean_key("two words").is_err());
        assert!(clean_key("line\nbreak").is_err());
    }
}

use std::collections::HashSet;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};
use vx_core::{
    Database, ModelCapability, ModelCatalogEntry, ModelCatalogRefresher, ModelRefreshReport,
    ProviderVendor, SecretStore, VxError, VxResult,
};

use crate::common;

const DEEPGRAM_MODELS_URL: &str = "https://api.deepgram.com/v1/models";
const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
const OPENAI_MODELS_URL: &str = "https://api.openai.com/v1/models";
const GROQ_MODELS_URL: &str = "https://api.groq.com/openai/v1/models";
const GEMINI_MODELS_URL: &str = "https://generativelanguage.googleapis.com/v1beta/models";
const ELEVENLABS_MODELS_URL: &str = "https://api.elevenlabs.io/v1/models";
const ANTHROPIC_MODELS_URL: &str = "https://api.anthropic.com/v1/models";
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Largest page Gemini and Anthropic accept; fewer round trips, same result.
const MAX_PAGE_SIZE: u32 = 1000;
/// A catalog that keeps handing out page tokens past this is treated as broken, not followed forever.
const MAX_PAGES: usize = 50;

/// AssemblyAI documents its speech-to-text models but no API lists them (its LLM Gateway and
/// text-to-speech model lists do not include them).
pub const ASSEMBLYAI_DOCS_URL: &str =
    "https://www.assemblyai.com/docs/pre-recorded-audio/select-the-speech-model";
pub const ASSEMBLYAI_NO_MODELS_API: &str = "AssemblyAI has no API that lists its speech-to-text models, so this list is not live: it is copied from AssemblyAI's docs (select-the-speech-model, checked 2026-11-29).";

const PROVIDERS: [ProviderVendor; 8] = [
    ProviderVendor::Deepgram,
    ProviderVendor::OpenRouter,
    ProviderVendor::OpenAi,
    ProviderVendor::Groq,
    ProviderVendor::Gemini,
    ProviderVendor::ElevenLabs,
    ProviderVendor::AssemblyAi,
    ProviderVendor::Anthropic,
];

/// The provider's own "list models" endpoint, `None` when it has none.
pub fn live_endpoint(vendor: ProviderVendor) -> Option<&'static str> {
    match vendor {
        ProviderVendor::Deepgram => Some(DEEPGRAM_MODELS_URL),
        ProviderVendor::OpenRouter => Some(OPENROUTER_MODELS_URL),
        ProviderVendor::OpenAi => Some(OPENAI_MODELS_URL),
        ProviderVendor::Groq => Some(GROQ_MODELS_URL),
        ProviderVendor::Gemini => Some(GEMINI_MODELS_URL),
        ProviderVendor::ElevenLabs => Some(ELEVENLABS_MODELS_URL),
        ProviderVendor::Anthropic => Some(ANTHROPIC_MODELS_URL),
        ProviderVendor::AssemblyAi | ProviderVendor::LocalWhisper | ProviderVendor::LocalCli => {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct CatalogRefreshResult {
    pub models: Vec<ModelCatalogEntry>,
    pub reports: Vec<ModelRefreshReport>,
}

/// Where a provider's model list came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelListSource {
    /// Fetched from the provider's models endpoint just now.
    Live,
    /// The last good live list, saved on this computer (the live call failed or was not made).
    Cache,
    /// No API lists the provider's speech-to-text models; the list comes from its documentation.
    Documented,
    /// Nothing to show: no key, or the call failed and nothing was ever cached.
    None,
}

/// One model, once, with every capability it was sorted into (`other` when none fit).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderModel {
    pub model_id: String,
    pub display_name: String,
    pub capabilities: Vec<ModelCapability>,
    pub recommended_for: Vec<ModelCapability>,
}

/// What the Settings model picker shows for one provider.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderModelList {
    pub vendor: ProviderVendor,
    pub source: ModelListSource,
    /// The live endpoint used (or that would be used).
    pub endpoint: Option<&'static str>,
    /// When the models shown were fetched.
    pub fetched_at: Option<DateTime<Utc>>,
    /// Why the live list is not shown (missing key, HTTP error, ...).
    pub error: Option<String>,
    pub note: Option<String>,
    /// Pages fetched for this live list (Gemini/Anthropic paginate).
    pub pages: Option<usize>,
    /// Models only labelled `other`: before this list kept everything, these were dropped.
    pub unclassified: usize,
    pub models: Vec<ProviderModel>,
}

/// Collapse catalog rows (one per model and capability) into one entry per model, in order.
pub fn group_models(entries: &[ModelCatalogEntry]) -> Vec<ProviderModel> {
    let mut out: Vec<ProviderModel> = Vec::new();
    for e in entries {
        let index = match out.iter().position(|m| m.model_id == e.model_id) {
            Some(i) => i,
            None => {
                out.push(ProviderModel {
                    model_id: e.model_id.clone(),
                    display_name: e.display_name.clone(),
                    capabilities: Vec::new(),
                    recommended_for: Vec::new(),
                });
                out.len() - 1
            }
        };
        let m = &mut out[index];
        if !m.capabilities.contains(&e.capability) {
            m.capabilities.push(e.capability);
        }
        if e.is_recommended_newest && !m.recommended_for.contains(&e.capability) {
            m.recommended_for.push(e.capability);
        }
    }
    out
}

fn unclassified(models: &[ProviderModel]) -> usize {
    models
        .iter()
        .filter(|m| m.capabilities == [ModelCapability::Other])
        .count()
}

fn missing_key_error(_vendor: ProviderVendor) -> String {
    "Add this provider's key under AI providers to see its models.".to_string()
}

pub struct ProviderCatalogManager {
    client: Client,
}

impl ProviderCatalogManager {
    pub fn new() -> Self {
        Self {
            client: common::http_client(),
        }
    }

    pub async fn refresh_all_configured(
        &self,
        db: &Database,
        secrets: &SecretStore,
    ) -> VxResult<Vec<ModelRefreshReport>> {
        Ok(self
            .refresh_all_configured_entries(db, secrets)
            .await?
            .reports)
    }

    pub async fn refresh_all_configured_entries(
        &self,
        db: &Database,
        secrets: &SecretStore,
    ) -> VxResult<CatalogRefreshResult> {
        let mut models = Vec::new();
        let mut reports = Vec::new();
        for vendor in PROVIDERS {
            let Some((api_key, _)) = secrets.resolve_provider_key(vendor) else {
                continue;
            };
            let refresher =
                VendorCatalogRefresher::with_client(vendor, api_key, self.client.clone());
            let refreshed_at = Utc::now();
            match refresher.fetch_live_models().await {
                Ok(entries) if entries.is_empty() => reports.push(ModelRefreshReport {
                    vendor,
                    models_discovered: 0,
                    selected_stt: None,
                    selected_tts: None,
                    selected_llm: None,
                    refreshed_at,
                    error: Some("provider returned no models".to_owned()),
                }),
                Ok(entries) => {
                    if vendor != ProviderVendor::AssemblyAi {
                        db.replace_vendor_models(vendor, &entries)?;
                    }
                    let selected_stt = selected(&entries, ModelCapability::Stt);
                    let selected_tts = selected(&entries, ModelCapability::Tts);
                    let selected_llm = selected(&entries, ModelCapability::Llm);
                    reports.push(ModelRefreshReport {
                        vendor,
                        models_discovered: group_models(&entries).len(),
                        selected_stt,
                        selected_tts,
                        selected_llm,
                        refreshed_at,
                        error: None,
                    });
                    models.extend(entries);
                }
                Err(error) => reports.push(ModelRefreshReport {
                    vendor,
                    models_discovered: 0,
                    selected_stt: None,
                    selected_tts: None,
                    selected_llm: None,
                    refreshed_at,
                    error: Some(error.to_string()),
                }),
            }
        }
        Ok(CatalogRefreshResult { models, reports })
    }

    /// One provider's models for the Settings picker. `refresh` calls the live endpoint with the
    /// saved key (and saves a good answer); otherwise, or when that fails, the last good list is
    /// returned marked as cached, with the error. Never an empty list without an error.
    pub async fn provider_models(
        &self,
        db: &Database,
        secrets: &SecretStore,
        vendor: ProviderVendor,
        refresh: bool,
    ) -> VxResult<ProviderModelList> {
        let key = secrets.resolve_provider_key(vendor).map(|(k, _)| k);
        if vendor == ProviderVendor::AssemblyAi {
            let entries = documented_assemblyai();
            let models = group_models(&entries);
            return Ok(ProviderModelList {
                vendor,
                source: ModelListSource::Documented,
                endpoint: None,
                fetched_at: None,
                error: key.is_none().then(|| missing_key_error(vendor)),
                note: Some(ASSEMBLYAI_NO_MODELS_API.to_owned()),
                pages: None,
                unclassified: unclassified(&models),
                models,
            });
        }
        let Some(endpoint) = live_endpoint(vendor) else {
            return Err(VxError::InvalidInput(format!(
                "{} has no models endpoint",
                vendor.as_str()
            )));
        };
        let cached = |error: Option<String>| -> VxResult<ProviderModelList> {
            let entries = db.list_vendor_models(vendor)?;
            let fetched_at = entries.iter().map(|e| e.fetched_at).max();
            let models = group_models(&entries);
            let error = match (error, models.is_empty()) {
                (Some(e), _) => Some(e),
                (None, true) => Some("No list fetched yet. Press Refresh.".to_owned()),
                (None, false) => None,
            };
            Ok(ProviderModelList {
                vendor,
                source: if models.is_empty() {
                    ModelListSource::None
                } else {
                    ModelListSource::Cache
                },
                endpoint: Some(endpoint),
                fetched_at,
                error,
                note: None,
                pages: None,
                unclassified: unclassified(&models),
                models,
            })
        };
        if !refresh {
            return cached(None);
        }
        let key = match key {
            Some(k) => k,
            // OpenRouter lists its models without a key.
            None if vendor == ProviderVendor::OpenRouter => String::new(),
            None => return cached(Some(missing_key_error(vendor))),
        };
        let refresher = VendorCatalogRefresher::with_client(vendor, key, self.client.clone());
        match refresher.fetch_live_catalog().await {
            Ok((entries, pages)) => {
                db.replace_vendor_models(vendor, &entries)?;
                let models = group_models(&entries);
                Ok(ProviderModelList {
                    vendor,
                    source: ModelListSource::Live,
                    endpoint: Some(endpoint),
                    fetched_at: entries.iter().map(|e| e.fetched_at).max(),
                    error: None,
                    note: None,
                    pages: Some(pages),
                    unclassified: unclassified(&models),
                    models,
                })
            }
            Err(error) => {
                tracing::warn!(vendor = vendor.as_str(), %error, "live model list failed");
                cached(Some(error.to_string()))
            }
        }
    }
}

impl Default for ProviderCatalogManager {
    fn default() -> Self {
        Self::new()
    }
}

pub struct VendorCatalogRefresher {
    vendor: ProviderVendor,
    api_key: String,
    client: Client,
    /// Replaces the provider's models URL (tests point it at a local server).
    base_url: Option<String>,
    page_size: u32,
}

impl VendorCatalogRefresher {
    pub fn new(vendor: ProviderVendor, api_key: impl Into<String>) -> Self {
        Self::with_client(vendor, api_key, common::http_client())
    }

    fn with_client(vendor: ProviderVendor, api_key: impl Into<String>, client: Client) -> Self {
        Self {
            vendor,
            api_key: api_key.into(),
            client,
            base_url: None,
            page_size: MAX_PAGE_SIZE,
        }
    }

    /// Ask for smaller pages (Gemini `pageSize`, Anthropic `limit`); the full list is the same.
    pub fn with_page_size(mut self, page_size: u32) -> Self {
        self.page_size = page_size.clamp(1, MAX_PAGE_SIZE);
        self
    }

    #[cfg(test)]
    fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    fn url(&self) -> VxResult<String> {
        if let Some(url) = &self.base_url {
            return Ok(url.clone());
        }
        live_endpoint(self.vendor)
            .map(str::to_owned)
            .ok_or_else(|| {
                VxError::Config(format!(
                    "{} has no live model catalog",
                    self.vendor.as_str()
                ))
            })
    }

    async fn fetch_json(&self, url: &str, query: &[(&str, String)]) -> VxResult<Value> {
        let request = self.client.get(url).query(query);
        let request = match self.vendor {
            ProviderVendor::Deepgram => request.header(
                reqwest::header::AUTHORIZATION,
                format!("Token {}", self.api_key),
            ),
            ProviderVendor::OpenRouter if self.api_key.trim().is_empty() => request,
            ProviderVendor::OpenRouter | ProviderVendor::OpenAi | ProviderVendor::Groq => {
                request.bearer_auth(&self.api_key)
            }
            ProviderVendor::Gemini => request.header("x-goog-api-key", &self.api_key),
            ProviderVendor::ElevenLabs => request.header("xi-api-key", &self.api_key),
            ProviderVendor::Anthropic => request
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", ANTHROPIC_VERSION),
            ProviderVendor::AssemblyAi
            | ProviderVendor::LocalWhisper
            | ProviderVendor::LocalCli => {
                return Err(VxError::Config(format!(
                    "{} has no live catalog endpoint",
                    self.vendor.as_str()
                )));
            }
        };
        let response = request
            .send()
            .await
            .map_err(|_| common::safe_request_error(self.vendor))?;
        common::response_json(response, self.vendor).await
    }

    /// The provider's whole list, following every page. Returns the merged JSON (same shape as one
    /// page) and how many pages it took.
    async fn fetch_all_pages(&self) -> VxResult<(Value, usize)> {
        let url = self.url()?;
        let (list_key, mut cursor): (&str, Option<String>) = match self.vendor {
            ProviderVendor::Gemini => ("models", None),
            ProviderVendor::Anthropic => ("data", None),
            _ => return Ok((self.fetch_json(&url, &[]).await?, 1)),
        };
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        let mut pages = 0;
        loop {
            let mut query = Vec::new();
            match self.vendor {
                ProviderVendor::Gemini => {
                    query.push(("pageSize", self.page_size.to_string()));
                    if let Some(token) = &cursor {
                        query.push(("pageToken", token.clone()));
                    }
                }
                _ => {
                    query.push(("limit", self.page_size.to_string()));
                    if let Some(after) = &cursor {
                        query.push(("after_id", after.clone()));
                    }
                }
            }
            let page = self.fetch_json(&url, &query).await?;
            pages += 1;
            if !page.is_object() {
                return Err(malformed_catalog(self.vendor));
            }
            // A last page with no models may leave the list out entirely.
            if let Some(items) = page.get(list_key) {
                all.extend(
                    items
                        .as_array()
                        .ok_or_else(|| malformed_catalog(self.vendor))?
                        .iter()
                        .cloned(),
                );
            }
            let next = match self.vendor {
                ProviderVendor::Gemini => page
                    .get("nextPageToken")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned),
                _ => page
                    .get("has_more")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    .then(|| {
                        page.get("last_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .flatten(),
            };
            let Some(next) = next else { break };
            if !seen.insert(next.clone()) || pages >= MAX_PAGES {
                return Err(VxError::Provider {
                    provider: self.vendor.as_str().to_owned(),
                    detail: format!("model list paging did not end after {pages} pages"),
                });
            }
            cursor = Some(next);
        }
        Ok((json!({ list_key: all }), pages))
    }

    /// Every model the provider lists, labelled by capability, and the pages it took.
    pub async fn fetch_live_catalog(&self) -> VxResult<(Vec<ModelCatalogEntry>, usize)> {
        if self.api_key.trim().is_empty() && self.vendor != ProviderVendor::OpenRouter {
            return Err(VxError::MissingCredential {
                provider: self.vendor.as_str().to_owned(),
                detail: "API key is not configured".to_owned(),
            });
        }
        if self.vendor == ProviderVendor::AssemblyAi {
            return Ok((documented_assemblyai(), 0));
        }
        let (raw, pages) = self.fetch_all_pages().await?;
        let mut entries = classify_models(self.vendor, &raw)?;
        mark_recommended(self.vendor, &mut entries);
        if entries.is_empty() {
            return Err(VxError::Provider {
                provider: self.vendor.as_str().to_owned(),
                detail: "live model catalog was empty".to_owned(),
            });
        }
        Ok((entries, pages))
    }
}

#[async_trait]
impl ModelCatalogRefresher for VendorCatalogRefresher {
    fn vendor(&self) -> ProviderVendor {
        self.vendor
    }

    async fn fetch_live_models(&self) -> VxResult<Vec<ModelCatalogEntry>> {
        Ok(self.fetch_live_catalog().await?.0)
    }
}

fn classify_models(vendor: ProviderVendor, raw: &Value) -> VxResult<Vec<ModelCatalogEntry>> {
    let fetched_at = Utc::now();
    let mut out = Vec::new();
    match vendor {
        ProviderVendor::Deepgram => {
            let stt = raw
                .get("stt")
                .and_then(Value::as_array)
                .ok_or_else(|| malformed_catalog(vendor))?;
            for model in stt {
                if let Some(id) = first_string(model, &["canonical_name", "model_id", "name"]) {
                    out.push(entry(
                        vendor,
                        id,
                        model
                            .get("display_name")
                            .and_then(Value::as_str)
                            .unwrap_or(id),
                        ModelCapability::Stt,
                        model,
                        fetched_at,
                        true,
                        true,
                    ));
                }
            }
            if let Some(tts) = raw.get("tts").and_then(Value::as_array) {
                for model in tts {
                    if let Some(id) = first_string(model, &["canonical_name", "model_id", "name"]) {
                        out.push(entry(
                            vendor,
                            id,
                            model
                                .get("display_name")
                                .and_then(Value::as_str)
                                .unwrap_or(id),
                            ModelCapability::Tts,
                            model,
                            fetched_at,
                            false,
                            false,
                        ));
                    }
                }
            }
        }
        ProviderVendor::OpenRouter => {
            let models = raw
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| malformed_catalog(vendor))?;
            for model in models {
                let Some(id) = model.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let input = string_array(model.pointer("/architecture/input_modalities"));
                let output = string_array(model.pointer("/architecture/output_modalities"));
                let audio_in = input.iter().any(|m| m == "audio");
                let audio_out = output.iter().any(|m| m == "audio");
                let text_chat =
                    input.iter().any(|m| m == "text") && output.iter().any(|m| m == "text");
                let speech_output = audio_out && text_chat && is_speech_output_model(model, id);
                if audio_in {
                    out.push(entry(
                        vendor,
                        id,
                        display_name(model, id),
                        ModelCapability::Stt,
                        model,
                        fetched_at,
                        false,
                        false,
                    ));
                }
                if speech_output {
                    out.push(entry(
                        vendor,
                        id,
                        display_name(model, id),
                        ModelCapability::Tts,
                        model,
                        fetched_at,
                        false,
                        false,
                    ));
                }
                if text_chat {
                    out.push(entry(
                        vendor,
                        id,
                        display_name(model, id),
                        ModelCapability::Llm,
                        model,
                        fetched_at,
                        false,
                        false,
                    ));
                }
            }
        }
        ProviderVendor::OpenAi => {
            let models = raw
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| malformed_catalog(vendor))?;
            for model in models {
                let Some(id) = model.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let lower = id.to_ascii_lowercase();
                let capability = if lower.contains("transcribe") || lower.contains("whisper") {
                    Some(ModelCapability::Stt)
                } else if lower.contains("tts") {
                    Some(ModelCapability::Tts)
                } else if is_openai_llm(&lower) {
                    Some(ModelCapability::Llm)
                } else {
                    None
                };
                if let Some(capability) = capability {
                    out.push(entry(
                        vendor,
                        id,
                        display_name(model, id),
                        capability,
                        model,
                        fetched_at,
                        false,
                        false,
                    ));
                }
            }
        }
        ProviderVendor::Groq => {
            let models = raw
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| malformed_catalog(vendor))?;
            for model in models {
                let Some(id) = model.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let lower = id.to_ascii_lowercase();
                let capability = if lower.contains("whisper") || lower.contains("transcribe") {
                    Some(ModelCapability::Stt)
                } else if lower.contains("tts") {
                    Some(ModelCapability::Tts)
                } else if lower.contains("embedding") || lower.contains("moderation") {
                    None
                } else {
                    Some(ModelCapability::Llm)
                };
                if let Some(capability) = capability {
                    out.push(entry(
                        vendor,
                        id,
                        display_name(model, id),
                        capability,
                        model,
                        fetched_at,
                        false,
                        false,
                    ));
                }
            }
        }
        ProviderVendor::Gemini => {
            let models = raw
                .get("models")
                .and_then(Value::as_array)
                .ok_or_else(|| malformed_catalog(vendor))?;
            for model in models {
                let Some(full_name) = model.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let id = full_name.strip_prefix("models/").unwrap_or(full_name);
                if !id.to_ascii_lowercase().contains("gemini") {
                    continue;
                }
                let methods = string_array(model.get("supportedGenerationMethods"));
                if !methods.is_empty() && !methods.iter().any(|m| m == "generatecontent") {
                    continue;
                }
                let lower = id.to_ascii_lowercase();
                let description = model
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if lower.contains("tts") || description.contains("text-to-speech") {
                    out.push(entry(
                        vendor,
                        id,
                        display_name(model, id),
                        ModelCapability::Tts,
                        model,
                        fetched_at,
                        false,
                        false,
                    ));
                } else {
                    out.push(entry(
                        vendor,
                        id,
                        display_name(model, id),
                        ModelCapability::Llm,
                        model,
                        fetched_at,
                        false,
                        false,
                    ));
                    if methods.iter().any(|m| m == "generatecontent") {
                        out.push(entry(
                            vendor,
                            id,
                            display_name(model, id),
                            ModelCapability::Stt,
                            model,
                            fetched_at,
                            false,
                            false,
                        ));
                    }
                }
            }
        }
        ProviderVendor::ElevenLabs => {
            let models = raw
                .as_array()
                .or_else(|| raw.get("models").and_then(Value::as_array))
                .ok_or_else(|| malformed_catalog(vendor))?;
            for model in models {
                let Some(id) = model
                    .get("model_id")
                    .or_else(|| model.get("id"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                if model
                    .get("can_do_text_to_speech")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
                {
                    out.push(entry(
                        vendor,
                        id,
                        display_name(model, id),
                        ModelCapability::Tts,
                        model,
                        fetched_at,
                        false,
                        false,
                    ));
                }
            }
        }
        ProviderVendor::Anthropic => {
            let models = raw
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| malformed_catalog(vendor))?;
            for model in models {
                let Some(id) = model.get("id").and_then(Value::as_str) else {
                    continue;
                };
                out.push(entry(
                    vendor,
                    id,
                    display_name(model, id),
                    ModelCapability::Llm,
                    model,
                    fetched_at,
                    false,
                    false,
                ));
            }
        }
        ProviderVendor::AssemblyAi => out = documented_assemblyai_at(fetched_at),
        _ => {
            return Err(VxError::Config(format!(
                "{} has no catalog classifier",
                vendor.as_str()
            )));
        }
    }
    // Keep everything: a model none of the rules above sorted is listed as `other`, not dropped.
    let classified: HashSet<String> = out.iter().map(|m| m.model_id.clone()).collect();
    for (id, model) in listed_models(vendor, raw) {
        if !classified.contains(id) {
            out.push(entry(
                vendor,
                id,
                display_name(model, id),
                ModelCapability::Other,
                model,
                fetched_at,
                false,
                false,
            ));
        }
    }
    // Catalogs list one entry per version/language; the cache keeps one row per model id.
    let mut seen = HashSet::new();
    out.retain(|m| seen.insert((m.model_id.clone(), m.capability)));
    Ok(out)
}

/// Every model id in a raw catalog response, with its JSON, whatever it can do.
fn listed_models(vendor: ProviderVendor, raw: &Value) -> Vec<(&str, &Value)> {
    let list = |key: &str| raw.get(key).and_then(Value::as_array).into_iter().flatten();
    match vendor {
        ProviderVendor::Deepgram => list("stt")
            .chain(list("tts"))
            .filter_map(|m| {
                first_string(m, &["canonical_name", "model_id", "name"]).map(|id| (id, m))
            })
            .collect(),
        ProviderVendor::OpenRouter
        | ProviderVendor::OpenAi
        | ProviderVendor::Groq
        | ProviderVendor::Anthropic => list("data")
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(|id| (id, m)))
            .collect(),
        ProviderVendor::Gemini => list("models")
            .filter_map(|m| {
                let name = m.get("name").and_then(Value::as_str)?;
                Some((name.strip_prefix("models/").unwrap_or(name), m))
            })
            .collect(),
        ProviderVendor::ElevenLabs => raw
            .as_array()
            .into_iter()
            .flatten()
            .chain(list("models"))
            .filter_map(|m| {
                m.get("model_id")
                    .or_else(|| m.get("id"))
                    .and_then(Value::as_str)
                    .map(|id| (id, m))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn documented_assemblyai() -> Vec<ModelCatalogEntry> {
    documented_assemblyai_at(Utc::now())
}

/// AssemblyAI's pre-recorded `speech_models` values as its docs list them (no API lists them).
fn documented_assemblyai_at(fetched_at: DateTime<Utc>) -> Vec<ModelCatalogEntry> {
    [
        (
            "assemblyai-stt-3-7",
            "AssemblyAI-STT-3.7 (recommended)",
            true,
        ),
        ("universal-2", "Universal-2 (99+ languages)", false),
        ("universal-3-5-pro", "Universal-3.5 Pro (deprecated)", false),
        ("universal-3-pro", "Universal-3 Pro (deprecated)", false),
    ]
    .into_iter()
    .map(|(id, name, recommended)| ModelCatalogEntry {
        vendor: ProviderVendor::AssemblyAi,
        model_id: id.to_owned(),
        display_name: name.to_owned(),
        capability: ModelCapability::Stt,
        context_length: None,
        supports_diarization: true,
        supports_multichannel: true,
        is_recommended_newest: recommended,
        released_at: None,
        fetched_at,
        raw_metadata_json: Some(json!({ "source": ASSEMBLYAI_DOCS_URL }).to_string()),
    })
    .collect()
}

#[allow(clippy::too_many_arguments)]
fn entry(
    vendor: ProviderVendor,
    model_id: &str,
    display_name: &str,
    capability: ModelCapability,
    raw: &Value,
    fetched_at: DateTime<Utc>,
    supports_diarization: bool,
    supports_multichannel: bool,
) -> ModelCatalogEntry {
    let context_length = raw
        .get("context_length")
        .or_else(|| raw.get("input_token_limit"))
        .and_then(Value::as_u64);
    let released_at = raw
        .get("created")
        .and_then(Value::as_i64)
        .and_then(|ts| Utc.timestamp_opt(ts, 0).single())
        .or_else(|| {
            raw.get("release_date")
                .or_else(|| raw.get("updated_at"))
                .and_then(Value::as_str)
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .map(|dt| dt.with_timezone(&Utc))
        });
    ModelCatalogEntry {
        vendor,
        model_id: model_id.to_owned(),
        display_name: display_name.to_owned(),
        capability,
        context_length,
        supports_diarization,
        supports_multichannel,
        is_recommended_newest: false,
        released_at,
        fetched_at,
        raw_metadata_json: Some(raw.to_string()),
    }
}

fn mark_recommended(vendor: ProviderVendor, entries: &mut [ModelCatalogEntry]) {
    for capability in [
        ModelCapability::Stt,
        ModelCapability::Tts,
        ModelCapability::Llm,
    ] {
        let mut candidates = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.capability == capability)
            .collect::<Vec<_>>();
        if vendor == ProviderVendor::Deepgram {
            let family = match capability {
                ModelCapability::Stt => Some("nova"),
                ModelCapability::Tts => Some("aura"),
                ModelCapability::Llm | ModelCapability::Other => None,
            };
            if let Some(family) = family {
                let family_candidates = candidates
                    .iter()
                    .filter(|(_, entry)| entry.model_id.to_ascii_lowercase().contains(family))
                    .copied()
                    .collect::<Vec<_>>();
                if !family_candidates.is_empty() {
                    candidates = family_candidates;
                }
            }
        }
        if let Some((index, _)) = entries
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                candidates
                    .iter()
                    .any(|(candidate_index, _)| index == candidate_index)
            })
            .max_by(|(_, a), (_, b)| compare_models(vendor, a, b))
        {
            entries[index].is_recommended_newest = true;
        }
    }
}

fn compare_models(
    vendor: ProviderVendor,
    a: &ModelCatalogEntry,
    b: &ModelCatalogEntry,
) -> std::cmp::Ordering {
    let by_date = a.released_at.cmp(&b.released_at);
    if by_date != std::cmp::Ordering::Equal {
        return by_date;
    }
    if vendor == ProviderVendor::Deepgram && a.capability == ModelCapability::Stt {
        let version_order = version_rank(&a.model_id).cmp(&version_rank(&b.model_id));
        if version_order != std::cmp::Ordering::Equal {
            return version_order;
        }
        let family_rank = |id: &str| {
            let id = id.to_ascii_lowercase();
            if id.contains("meeting") {
                3
            } else if id.contains("general") {
                2
            } else if id.contains("nova-3") || id.contains("nova3") {
                1
            } else {
                0
            }
        };
        let family_order = family_rank(&a.model_id).cmp(&family_rank(&b.model_id));
        if family_order != std::cmp::Ordering::Equal {
            return family_order;
        }
        return a.model_id.cmp(&b.model_id);
    }
    model_rank(vendor, &a.model_id).cmp(&model_rank(vendor, &b.model_id))
}

fn version_rank(id: &str) -> u64 {
    id.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
}

fn model_rank(vendor: ProviderVendor, id: &str) -> (u64, String) {
    let lower = id.to_ascii_lowercase();
    let version = version_rank(id);
    let bonus = if vendor == ProviderVendor::Deepgram
        && (lower.contains("nova") || lower.contains("aura"))
    {
        1_000
    } else {
        0
    };
    (bonus + version, lower)
}

fn selected(entries: &[ModelCatalogEntry], capability: ModelCapability) -> Option<String> {
    entries
        .iter()
        .find(|entry| entry.capability == capability && entry.is_recommended_newest)
        .map(|entry| entry.model_id.clone())
}

fn is_openai_llm(id: &str) -> bool {
    ![
        "embedding",
        "moderation",
        "realtime",
        "search",
        "image",
        "audio",
        "transcribe",
        "whisper",
    ]
    .iter()
    .any(|part| id.contains(part))
        && (id.starts_with("gpt-")
            || id.starts_with("o1")
            || id.starts_with("o3")
            || id.starts_with("o4")
            || id.starts_with("chatgpt-"))
}

fn first_string<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
}

fn display_name<'a>(model: &'a Value, fallback: &'a str) -> &'a str {
    // Gemini's `name` is the resource path ("models/gemini-2.5-flash"); its label is displayName.
    model
        .get("display_name")
        .or_else(|| model.get("displayName"))
        .or_else(|| model.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback)
}

fn is_speech_output_model(model: &Value, id: &str) -> bool {
    let name = model.get("name").and_then(Value::as_str).unwrap_or("");
    let description = model
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let label = format!("{id} {name} {description}").to_ascii_lowercase();
    !label.contains("music")
        && ["tts", "text-to-speech", "speech", "voice", "spoken"]
            .iter()
            .any(|hint| label.contains(hint))
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_ascii_lowercase)
        .collect()
}

fn malformed_catalog(vendor: ProviderVendor) -> VxError {
    VxError::Provider {
        provider: vendor.as_str().to_owned(),
        detail: "live model catalog response had an unexpected shape".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepgram_catalog_separates_stt_and_tts_and_selects_newest() {
        let raw = json!({"stt":[{"name":"general","canonical_name":"nova-2-general","display_name":"Nova 2"},{"name":"general","canonical_name":"nova-3-general","display_name":"Nova 3"},{"name":"meeting","canonical_name":"nova-3-meeting"},{"name":"phonecall","canonical_name":"phonecall-dQw4w9WgXcQ"}],"tts":[{"name":"thalia","canonical_name":"aura-1-thalia-en"},{"name":"thalia","canonical_name":"aura-2-thalia-en"},{"name":"zeus","canonical_name":"zeus"}]});
        let mut models = classify_models(ProviderVendor::Deepgram, &raw).unwrap();
        mark_recommended(ProviderVendor::Deepgram, &mut models);
        assert_eq!(
            models
                .iter()
                .filter(|m| m.capability == ModelCapability::Stt)
                .count(),
            4
        );
        assert_eq!(
            selected(&models, ModelCapability::Stt).as_deref(),
            Some("nova-3-meeting")
        );
        assert_eq!(
            selected(&models, ModelCapability::Tts).as_deref(),
            Some("aura-2-thalia-en")
        );
    }

    #[test]
    fn repeated_model_versions_are_stored_once() {
        // Live Deepgram lists one entry per version/language under the same canonical name;
        // the catalog table is unique on (vendor, model, capability), so Refresh failed.
        let raw = json!({"stt":[
            {"name":"general-nova-3","canonical_name":"nova-3","version":"2025-01-01"},
            {"name":"general-nova-3","canonical_name":"nova-3","version":"2025-06-01"},
            {"name":"general-nova-2","canonical_name":"nova-2"}],
            "tts":[{"canonical_name":"aura-2-thalia-en"},{"canonical_name":"aura-2-thalia-en"}]});
        let models = classify_models(ProviderVendor::Deepgram, &raw).unwrap();
        let ids: Vec<_> = models.iter().map(|m| m.model_id.as_str()).collect();
        assert_eq!(ids, ["nova-3", "nova-2", "aura-2-thalia-en"]);
        let db = Database::open_in_memory().unwrap();
        db.replace_vendor_models(ProviderVendor::Deepgram, &models)
            .unwrap();
    }

    #[test]
    fn openrouter_classifies_modalities_and_selects_latest_created_model() {
        let raw = json!({"data":[
            {"id":"org/old-audio","name":"Old audio","description":"voice speech output","created":100,"architecture":{"input_modalities":["text","audio"],"output_modalities":["text"]},"context_length":4000},
            {"id":"org/new-audio-tts","name":"New speech model","description":"text-to-speech voice generation","created":200,"architecture":{"input_modalities":["text","audio"],"output_modalities":["text","audio"]},"context_length":8000,"pricing":{"prompt":"0"}}
        ]});
        let mut models = classify_models(ProviderVendor::OpenRouter, &raw).unwrap();
        mark_recommended(ProviderVendor::OpenRouter, &mut models);
        assert_eq!(
            models
                .iter()
                .filter(|m| m.capability == ModelCapability::Stt)
                .count(),
            2
        );
        assert_eq!(
            selected(&models, ModelCapability::Stt).as_deref(),
            Some("org/new-audio-tts")
        );
        assert_eq!(
            selected(&models, ModelCapability::Tts).as_deref(),
            Some("org/new-audio-tts")
        );
        assert_eq!(
            selected(&models, ModelCapability::Llm).as_deref(),
            Some("org/new-audio-tts")
        );
        assert!(
            models
                .iter()
                .find(|m| m.model_id == "org/new-audio-tts" && m.capability == ModelCapability::Llm)
                .unwrap()
                .raw_metadata_json
                .as_ref()
                .unwrap()
                .contains("pricing")
        );
    }

    #[test]
    fn openai_groq_gemini_elevenlabs_and_assemblyai_catalogs_classify_models() {
        let openai = classify_models(ProviderVendor::OpenAi, &json!({"data":[{"id":"whisper-1"},{"id":"gpt-4.1-mini"},{"id":"tts-1"},{"id":"text-embedding-3-small"}]})).unwrap();
        assert_eq!(openai.len(), 4);
        assert_eq!(
            openai
                .iter()
                .find(|m| m.model_id == "text-embedding-3-small")
                .unwrap()
                .capability,
            ModelCapability::Other
        );
        let groq = classify_models(
            ProviderVendor::Groq,
            &json!({"data":[{"id":"whisper-large-v3-turbo"},{"id":"llama-3.3-70b-versatile"}]}),
        )
        .unwrap();
        assert!(groq.iter().any(|m| m.capability == ModelCapability::Stt));
        assert!(groq.iter().any(|m| m.capability == ModelCapability::Llm));
        let gemini = classify_models(ProviderVendor::Gemini, &json!({"models":[{"name":"models/gemini-2.5-flash","supportedGenerationMethods":["generateContent"]},{"name":"models/gemini-2.5-flash-preview-tts","supportedGenerationMethods":["generateContent"]}]})).unwrap();
        assert!(gemini.iter().any(|m| m.capability == ModelCapability::Stt));
        assert!(gemini.iter().any(|m| m.capability == ModelCapability::Llm));
        assert!(gemini.iter().any(|m| m.capability == ModelCapability::Tts));
        let eleven = classify_models(ProviderVendor::ElevenLabs, &json!({"models":[{"model_id":"eleven_multilingual_v2","name":"Multilingual v2","can_do_text_to_speech":true}]})).unwrap();
        assert_eq!(eleven[0].capability, ModelCapability::Tts);
        let docs = documented_assemblyai();
        assert!(docs.iter().all(|m| m.capability == ModelCapability::Stt));
        assert_eq!(
            selected(&docs, ModelCapability::Stt).as_deref(),
            Some("assemblyai-stt-3-7")
        );
    }

    #[test]
    fn every_listed_model_is_kept_and_unsortable_ones_are_labelled_other() {
        // Shapes as the live Gemini endpoint returns them.
        let raw = json!({"models":[
            {"name":"models/gemini-3-pro-preview","displayName":"Gemini 3 Pro Preview","supportedGenerationMethods":["generateContent","countTokens"]},
            {"name":"models/gemini-2.5-flash-preview-tts","displayName":"Gemini 2.5 Flash TTS","supportedGenerationMethods":["generateContent"]},
            {"name":"models/gemini-embedding-001","displayName":"Gemini Embedding 001","supportedGenerationMethods":["embedContent"]},
            {"name":"models/gemma-3-27b-it","displayName":"Gemma 3 27B","supportedGenerationMethods":["generateContent"]},
            {"name":"models/imagen-4.0-generate-001","displayName":"Imagen 4","supportedGenerationMethods":["predict"]},
            {"name":"models/veo-3.0-generate-001","displayName":"Veo 3","supportedGenerationMethods":["predictLongRunning"]}
        ]});
        let entries = classify_models(ProviderVendor::Gemini, &raw).unwrap();
        let models = group_models(&entries);
        let ids: Vec<_> = models.iter().map(|m| m.model_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "gemini-3-pro-preview",
                "gemini-2.5-flash-preview-tts",
                "gemini-embedding-001",
                "gemma-3-27b-it",
                "imagen-4.0-generate-001",
                "veo-3.0-generate-001"
            ],
            "all six listed models are kept, once each, in the provider's order"
        );
        let caps = |id: &str| {
            models
                .iter()
                .find(|m| m.model_id == id)
                .unwrap()
                .capabilities
                .clone()
        };
        assert_eq!(
            caps("gemini-3-pro-preview"),
            [ModelCapability::Llm, ModelCapability::Stt]
        );
        assert_eq!(caps("gemini-2.5-flash-preview-tts"), [ModelCapability::Tts]);
        for other in [
            "gemini-embedding-001",
            "gemma-3-27b-it",
            "imagen-4.0-generate-001",
            "veo-3.0-generate-001",
        ] {
            assert_eq!(caps(other), [ModelCapability::Other], "{other}");
        }
        assert_eq!(unclassified(&models), 4);
        // displayName, not the "models/..." resource path.
        assert_eq!(models[0].display_name, "Gemini 3 Pro Preview");
        // `other` survives the SQLite cache round trip.
        let db = Database::open_in_memory().unwrap();
        db.replace_vendor_models(ProviderVendor::Gemini, &entries)
            .unwrap();
        assert_eq!(
            group_models(&db.list_vendor_models(ProviderVendor::Gemini).unwrap()),
            models
        );
    }

    /// A real HTTP server on 127.0.0.1 that serves `pages` in order and records each request line.
    async fn page_server(
        pages: Vec<Value>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1beta/models", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            for page in pages {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                log.lock().unwrap().push(head);
                let body = page.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    #[tokio::test]
    async fn gemini_list_follows_next_page_token_until_done() {
        let (url, seen) = page_server(vec![
            json!({"models":[{"name":"models/gemini-2.5-flash","supportedGenerationMethods":["generateContent"]}],"nextPageToken":"tok-2"}),
            json!({"models":[{"name":"models/gemini-3-flash-preview","supportedGenerationMethods":["generateContent"]}],"nextPageToken":"tok-3"}),
            json!({"models":[{"name":"models/gemini-embedding-001","supportedGenerationMethods":["embedContent"]}]}),
        ])
        .await;
        let (entries, pages) =
            VendorCatalogRefresher::new(ProviderVendor::Gemini, "test-key-not-real")
                .with_base_url(url)
                .with_page_size(1)
                .fetch_live_catalog()
                .await
                .unwrap();
        assert_eq!(pages, 3);
        let ids: Vec<_> = group_models(&entries)
            .into_iter()
            .map(|m| m.model_id)
            .collect();
        assert_eq!(
            ids,
            [
                "gemini-2.5-flash",
                "gemini-3-flash-preview",
                "gemini-embedding-001"
            ]
        );
        let requests = seen.lock().unwrap().clone();
        assert!(
            requests[0].starts_with("GET /v1beta/models?pageSize=1 "),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].starts_with("GET /v1beta/models?pageSize=1&pageToken=tok-2 "),
            "{}",
            requests[1]
        );
        assert!(
            requests[2].starts_with("GET /v1beta/models?pageSize=1&pageToken=tok-3 "),
            "{}",
            requests[2]
        );
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("x-goog-api-key: test-key-not-real")
        );
    }

    #[tokio::test]
    async fn a_page_token_that_repeats_is_an_error_not_a_loop() {
        let page = json!({"models":[{"name":"models/gemini-2.5-flash"}],"nextPageToken":"same"});
        let (url, _) = page_server(vec![page.clone(), page]).await;
        let err = VendorCatalogRefresher::new(ProviderVendor::Gemini, "test-key-not-real")
            .with_base_url(url)
            .fetch_live_catalog()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("paging did not end"), "{err}");
    }

    #[tokio::test]
    async fn anthropic_list_follows_has_more_and_last_id() {
        let (url, seen) = page_server(vec![
            json!({"data":[{"id":"claude-opus-4-1","display_name":"Claude Opus 4.1","type":"model"}],"has_more":true,"last_id":"claude-opus-4-1"}),
            json!({"data":[{"id":"claude-sonnet-4-5","display_name":"Claude Sonnet 4.5","type":"model"}],"has_more":false,"last_id":"claude-sonnet-4-5"}),
        ])
        .await;
        let (entries, pages) =
            VendorCatalogRefresher::new(ProviderVendor::Anthropic, "test-key-not-real")
                .with_base_url(url)
                .with_page_size(1)
                .fetch_live_catalog()
                .await
                .unwrap();
        assert_eq!(pages, 2);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.capability == ModelCapability::Llm));
        let requests = seen.lock().unwrap().clone();
        assert!(
            requests[1].starts_with("GET /v1beta/models?limit=1&after_id=claude-opus-4-1 "),
            "{}",
            requests[1]
        );
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("anthropic-version: 2023-06-01")
        );
    }

    #[tokio::test]
    async fn no_key_or_a_failed_call_comes_back_as_an_error_with_the_cached_list() {
        let db = Database::open_in_memory().unwrap();
        let secrets = SecretStore::default().saved_keys_only();
        let manager = ProviderCatalogManager::new();
        // Nothing cached and no key: an error, never an empty list without one.
        let none = manager
            .provider_models(&db, &secrets, ProviderVendor::Gemini, true)
            .await
            .unwrap();
        assert_eq!(none.source, ModelListSource::None);
        assert!(none.models.is_empty());
        // Said in plain words (the Settings picker shows it): where to add the key, no variable names.
        let why = none.error.as_deref().unwrap();
        assert!(
            why.contains("key") && why.contains("AI providers") && !why.contains("GEMINI_API_KEY"),
            "{why}"
        );
        // A last good list on disk is shown, marked as cached with its time, beside the error.
        let entries = classify_models(
            ProviderVendor::Gemini,
            &json!({"models":[{"name":"models/gemini-2.5-pro","supportedGenerationMethods":["generateContent"]}]}),
        )
        .unwrap();
        db.replace_vendor_models(ProviderVendor::Gemini, &entries)
            .unwrap();
        let cached = manager
            .provider_models(&db, &secrets, ProviderVendor::Gemini, true)
            .await
            .unwrap();
        assert_eq!(cached.source, ModelListSource::Cache);
        assert_eq!(cached.fetched_at, Some(entries[0].fetched_at));
        assert_eq!(cached.models[0].model_id, "gemini-2.5-pro");
        assert!(cached.error.is_some());
        // A live call that fails (bad key, real endpoint) also falls back to the cache.
        let mut bad = SecretStore::default().saved_keys_only();
        bad.set_api_key("GEMINI_API_KEY", "AIza-not-a-real-key");
        let failed = manager
            .provider_models(&db, &bad, ProviderVendor::Gemini, true)
            .await
            .unwrap();
        assert_eq!(failed.source, ModelListSource::Cache);
        assert!(failed.error.is_some());
        // AssemblyAI says plainly that its list is from the docs, not live.
        let docs = manager
            .provider_models(&db, &secrets, ProviderVendor::AssemblyAi, true)
            .await
            .unwrap();
        assert_eq!(docs.source, ModelListSource::Documented);
        assert!(docs.note.as_deref().unwrap().contains("no API that lists its speech-to-text models"));
    }

    #[tokio::test]
    async fn live_gemini_list_is_the_same_in_small_pages_as_in_one() {
        let Ok(key) = common::api_key(ProviderVendor::Gemini) else {
            eprintln!("live Gemini model list skipped: GEMINI_API_KEY not configured");
            return;
        };
        let refresher = |size| {
            VendorCatalogRefresher::new(ProviderVendor::Gemini, key.clone()).with_page_size(size)
        };
        let (whole, one_page) = refresher(MAX_PAGE_SIZE).fetch_live_catalog().await.unwrap();
        let (paged, pages) = refresher(10).fetch_live_catalog().await.unwrap();
        let ids = |e: &[ModelCatalogEntry]| {
            group_models(e)
                .into_iter()
                .map(|m| m.model_id)
                .collect::<Vec<_>>()
        };
        eprintln!(
            "live gemini models={} pages(10)={pages} pages(1000)={one_page}",
            ids(&whole).len()
        );
        assert!(pages > 1, "a page size of 10 must need more than one page");
        assert_eq!(ids(&whole), ids(&paged));
    }

    #[tokio::test]
    async fn live_deepgram_and_openrouter_catalogs_refresh_latest_models() {
        for vendor in [ProviderVendor::Deepgram, ProviderVendor::OpenRouter] {
            let key = common::api_key(vendor).unwrap_or_default();
            let anonymous = key.is_empty();
            if anonymous && vendor != ProviderVendor::OpenRouter {
                eprintln!(
                    "live model refresh skipped for {}: key not configured",
                    vendor.as_str()
                );
                continue;
            }
            let models = VendorCatalogRefresher::new(vendor, key)
                .fetch_live_models()
                .await
                .unwrap();
            if anonymous {
                eprintln!(
                    "live {} catalog refreshed anonymously because no API key is configured",
                    vendor.as_str()
                );
            }
            assert!(
                !models.is_empty(),
                "{} returned an empty live model catalog",
                vendor.as_str()
            );
            for capability in [
                ModelCapability::Stt,
                ModelCapability::Tts,
                ModelCapability::Llm,
            ] {
                if let Some(entry) = models
                    .iter()
                    .find(|m| m.capability == capability && m.is_recommended_newest)
                {
                    eprintln!(
                        "live {} {} models={} recommended={}",
                        vendor.as_str(),
                        capability.as_str(),
                        models.iter().filter(|m| m.capability == capability).count(),
                        entry.model_id
                    );
                }
            }
        }
    }
}

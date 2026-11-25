use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use reqwest::Client;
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

const PROVIDERS: [ProviderVendor; 7] = [
    ProviderVendor::Deepgram,
    ProviderVendor::OpenRouter,
    ProviderVendor::OpenAi,
    ProviderVendor::Groq,
    ProviderVendor::Gemini,
    ProviderVendor::ElevenLabs,
    ProviderVendor::AssemblyAi,
];

#[derive(Debug, Clone)]
pub struct CatalogRefreshResult {
    pub models: Vec<ModelCatalogEntry>,
    pub reports: Vec<ModelRefreshReport>,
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
                    error: Some("provider returned no supported models".to_owned()),
                }),
                Ok(entries) => {
                    db.replace_vendor_models(vendor, &entries)?;
                    let selected_stt = selected(&entries, ModelCapability::Stt);
                    let selected_tts = selected(&entries, ModelCapability::Tts);
                    let selected_llm = selected(&entries, ModelCapability::Llm);
                    reports.push(ModelRefreshReport {
                        vendor,
                        models_discovered: entries.len(),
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
        }
    }

    async fn fetch_json(&self, url: &str) -> VxResult<Value> {
        let request = match self.vendor {
            ProviderVendor::Deepgram => self.client.get(url).header(
                reqwest::header::AUTHORIZATION,
                format!("Token {}", self.api_key),
            ),
            ProviderVendor::OpenRouter if self.api_key.trim().is_empty() => self.client.get(url),
            ProviderVendor::OpenRouter | ProviderVendor::OpenAi | ProviderVendor::Groq => {
                self.client.get(url).bearer_auth(&self.api_key)
            }
            ProviderVendor::Gemini => self.client.get(url).header("x-goog-api-key", &self.api_key),
            ProviderVendor::ElevenLabs => self.client.get(url).header("xi-api-key", &self.api_key),
            ProviderVendor::AssemblyAi => {
                self.client.get(url).header("authorization", &self.api_key)
            }
            ProviderVendor::Anthropic | ProviderVendor::LocalWhisper | ProviderVendor::LocalCli => {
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
}

#[async_trait]
impl ModelCatalogRefresher for VendorCatalogRefresher {
    fn vendor(&self) -> ProviderVendor {
        self.vendor
    }

    async fn fetch_live_models(&self) -> VxResult<Vec<ModelCatalogEntry>> {
        if self.api_key.trim().is_empty() && self.vendor != ProviderVendor::OpenRouter {
            return Err(VxError::MissingCredential {
                provider: self.vendor.as_str().to_owned(),
                detail: "API key is not configured".to_owned(),
            });
        }
        if self.vendor == ProviderVendor::AssemblyAi {
            let mut entries = assemblyai_models();
            mark_recommended(self.vendor, &mut entries);
            return Ok(entries);
        }
        let url = match self.vendor {
            ProviderVendor::Deepgram => DEEPGRAM_MODELS_URL,
            ProviderVendor::OpenRouter => OPENROUTER_MODELS_URL,
            ProviderVendor::OpenAi => OPENAI_MODELS_URL,
            ProviderVendor::Groq => GROQ_MODELS_URL,
            ProviderVendor::Gemini => GEMINI_MODELS_URL,
            ProviderVendor::ElevenLabs => ELEVENLABS_MODELS_URL,
            _ => {
                return Err(VxError::Config(format!(
                    "{} has no live model catalog",
                    self.vendor.as_str()
                )));
            }
        };
        let raw = self.fetch_json(url).await?;
        let mut entries = classify_models(self.vendor, &raw)?;
        mark_recommended(self.vendor, &mut entries);
        if entries.is_empty() {
            return Err(VxError::Provider {
                provider: self.vendor.as_str().to_owned(),
                detail: "live model catalog contained no supported models".to_owned(),
            });
        }
        Ok(entries)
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
        ProviderVendor::AssemblyAi => out = assemblyai_models_at(fetched_at),
        _ => {
            return Err(VxError::Config(format!(
                "{} has no catalog classifier",
                vendor.as_str()
            )));
        }
    }
    // Catalogs list one entry per version/language; the cache keeps one row per model id.
    let mut seen = std::collections::HashSet::new();
    out.retain(|m| seen.insert((m.model_id.clone(), m.capability)));
    Ok(out)
}

fn assemblyai_models() -> Vec<ModelCatalogEntry> {
    assemblyai_models_at(Utc::now())
}

fn assemblyai_models_at(fetched_at: DateTime<Utc>) -> Vec<ModelCatalogEntry> {
    ["universal-2", "slam-1", "nano"]
        .into_iter()
        .map(|id| ModelCatalogEntry {
            vendor: ProviderVendor::AssemblyAi,
            model_id: id.to_owned(),
            display_name: match id {
                "universal-2" => "Universal-2",
                "slam-1" => "SLAM-1",
                _ => "Nano",
            }
            .to_owned(),
            capability: ModelCapability::Stt,
            context_length: None,
            supports_diarization: true,
            supports_multichannel: true,
            is_recommended_newest: false,
            released_at: None,
            fetched_at,
            raw_metadata_json: Some(json!({"source":"AssemblyAI documented models"}).to_string()),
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
                ModelCapability::Llm => None,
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
    model
        .get("name")
        .or_else(|| model.get("display_name"))
        .or_else(|| model.get("displayName"))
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
        assert_eq!(openai.len(), 3);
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
        assert_eq!(assemblyai_models().len(), 3);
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

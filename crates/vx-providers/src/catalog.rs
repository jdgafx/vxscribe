use async_trait::async_trait;
use vx_core::{
    Database, ModelCatalogEntry, ModelCatalogRefresher, ModelRefreshReport, ProviderVendor,
    SecretStore, VxError, VxResult,
};

/// Live model catalog manager powering the "Refresh to Newest" button.
///
/// Worker 2 owns live `/models` discovery for:
/// - Deepgram: `GET https://api.deepgram.com/v1/models`
/// - OpenRouter: `GET https://openrouter.ai/api/v1/models`
/// - OpenAI: `GET https://api.openai.com/v1/models`
/// - Groq: `GET https://api.groq.com/openai/v1/models`
/// - Google Gemini: `GET https://generativelanguage.googleapis.com/v1beta/models`
///
/// Each refresh fetches live models, scores/tags the newest recommended STT, TTS, and LLM
/// models automatically, caches them into SQLite (`Database::replace_vendor_models`), and
/// returns per-vendor `ModelRefreshReport` results.
pub struct ProviderCatalogManager {
    _client: reqwest::Client,
}

impl ProviderCatalogManager {
    pub fn new() -> Self {
        Self {
            _client: reqwest::Client::new(),
        }
    }

    pub async fn refresh_all_configured(
        &self,
        _db: &Database,
        _secrets: &SecretStore,
    ) -> VxResult<Vec<ModelRefreshReport>> {
        Err(VxError::NotImplemented {
            subsystem: "vx-providers",
            feature: "ProviderCatalogManager::refresh_all_configured (Worker 2)",
        })
    }
}

impl Default for ProviderCatalogManager {
    fn default() -> Self {
        Self::new()
    }
}

pub struct VendorCatalogRefresher {
    vendor: ProviderVendor,
    _api_key: String,
    _client: reqwest::Client,
}

impl VendorCatalogRefresher {
    pub fn new(vendor: ProviderVendor, api_key: impl Into<String>) -> Self {
        Self {
            vendor,
            _api_key: api_key.into(),
            _client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl ModelCatalogRefresher for VendorCatalogRefresher {
    fn vendor(&self) -> ProviderVendor {
        self.vendor
    }

    async fn fetch_live_models(&self) -> VxResult<Vec<ModelCatalogEntry>> {
        Err(VxError::NotImplemented {
            subsystem: "vx-providers",
            feature: "VendorCatalogRefresher::fetch_live_models (Worker 2)",
        })
    }
}

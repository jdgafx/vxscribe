use async_trait::async_trait;
use vx_core::{ProviderVendor, TtsProvider, TtsRequest, TtsResponse, VxError, VxResult};

/// Pluggable Text-to-Speech router.
///
/// Worker 2 owns full implementations for:
/// - Deepgram Aura (default)
/// - OpenAI TTS (`/v1/audio/speech`)
/// - ElevenLabs (`/v1/text-to-speech/{voice_id}`)
/// - Google Gemini TTS
/// - OpenRouter audio-output models
pub struct TtsRouter {
    vendor: ProviderVendor,
    default_model: String,
    _client: reqwest::Client,
}

impl TtsRouter {
    pub fn new(vendor: ProviderVendor, default_model: impl Into<String>) -> Self {
        Self {
            vendor,
            default_model: default_model.into(),
            _client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl TtsProvider for TtsRouter {
    fn vendor(&self) -> ProviderVendor {
        self.vendor
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn synthesize(&self, _request: TtsRequest) -> VxResult<TtsResponse> {
        Err(VxError::NotImplemented {
            subsystem: "vx-providers",
            feature: "TtsRouter::synthesize (Worker 2)",
        })
    }
}

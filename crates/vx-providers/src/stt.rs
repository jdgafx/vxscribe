use async_trait::async_trait;
use vx_core::{ProviderVendor, SttProvider, SttRequest, Transcript, VxError, VxResult};

/// Pluggable Speech-to-Text router.
///
/// Worker 2 owns full implementations for:
/// - Deepgram (default: Nova-3, stereo multichannel + diarization + smart_format + keyterms)
/// - OpenAI (`/v1/audio/transcriptions`)
/// - Groq (`/openai/v1/audio/transcriptions`)
/// - AssemblyAI (`/v2/upload` + `/v2/transcript`)
/// - Google Gemini multimodal audio (`generateContent`)
/// - OpenRouter audio-capable models
/// - Optional local `whisper.cpp` sidecar when explicitly configured
pub struct SttRouter {
    vendor: ProviderVendor,
    default_model: String,
    _client: reqwest::Client,
}

impl SttRouter {
    pub fn new(vendor: ProviderVendor, default_model: impl Into<String>) -> Self {
        Self {
            vendor,
            default_model: default_model.into(),
            _client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl SttProvider for SttRouter {
    fn vendor(&self) -> ProviderVendor {
        self.vendor
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn transcribe(&self, _request: SttRequest) -> VxResult<Transcript> {
        Err(VxError::NotImplemented {
            subsystem: "vx-providers",
            feature: "SttRouter::transcribe (Worker 2)",
        })
    }
}

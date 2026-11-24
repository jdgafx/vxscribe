use async_trait::async_trait;
use vx_core::{
    CalendarEvent, LlmProvider, LlmRequest, LlmResponse, MeetingNotes, ProviderVendor, Transcript,
    VxError, VxResult,
};

/// Pluggable LLM completion router.
///
/// Worker 2 owns full implementations for:
/// - OpenRouter (default)
/// - OpenAI
/// - Anthropic
/// - Google Gemini
/// - Optional local CLI hook
pub struct LlmRouter {
    vendor: ProviderVendor,
    default_model: String,
    _client: reqwest::Client,
}

impl LlmRouter {
    pub fn new(vendor: ProviderVendor, default_model: impl Into<String>) -> Self {
        Self {
            vendor,
            default_model: default_model.into(),
            _client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl LlmProvider for LlmRouter {
    fn vendor(&self) -> ProviderVendor {
        self.vendor
    }

    fn default_model(&self) -> &str {
        &self.default_model
    }

    async fn complete(&self, _request: LlmRequest) -> VxResult<LlmResponse> {
        Err(VxError::NotImplemented {
            subsystem: "vx-providers",
            feature: "LlmRouter::complete (Worker 2)",
        })
    }

    async fn generate_meeting_notes(
        &self,
        _transcript: &Transcript,
        _calendar_event: Option<&CalendarEvent>,
        _model_override: Option<&str>,
    ) -> VxResult<MeetingNotes> {
        Err(VxError::NotImplemented {
            subsystem: "vx-providers",
            feature: "LlmRouter::generate_meeting_notes (Worker 2)",
        })
    }
}

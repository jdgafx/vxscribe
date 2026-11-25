use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::error::VxResult;
use crate::types::{
    AudioLevels, CalendarEvent, CaptureArtifact, CaptureConfig, ConnectedAccount, DetectedMeeting,
    DriveFolderStatus, LlmRequest, LlmResponse, MeetingNotes, ModelCatalogEntry, ProviderVendor,
    PublishBundle, PublishedMeetingLinks, SttRequest, Transcript,
};

/// Native in-process passive audio capture (L=Mic, R=Speaker Monitor) without virtual sinks.
/// Owned and implemented by `vx-audio`.
#[async_trait]
pub trait AudioCapturer: Send + Sync {
    /// Start capturing audio for `config.session_id`. Fails closed if audio server is unavailable.
    async fn start(&self, config: CaptureConfig) -> VxResult<()>;

    /// Stop the active recording session, finalize the encoded audio file, and return its artifact metadata.
    async fn stop(&self, session_id: Uuid) -> VxResult<CaptureArtifact>;

    /// Whether a capture session is currently active.
    async fn active_session(&self) -> Option<Uuid>;

    /// Subscribe to real-time L/R level meter telemetry for desktop & mobile UI.
    fn subscribe_levels(&self) -> broadcast::Receiver<AudioLevels>;
}

/// Platform-independent, botless OS meeting detector (PulseAudio active streams + passive window/tab titles).
/// Owned and implemented by `vx-audio`.
#[async_trait]
pub trait MeetingDetector: Send + Sync {
    /// Inspect currently active audio streams and passive window titles once.
    async fn poll_once(&self) -> VxResult<Option<DetectedMeeting>>;
}

/// Pluggable Speech-to-Text provider (Deepgram Nova-3 default, OpenAI, Groq, AssemblyAI, Gemini, OpenRouter, local whisper.cpp).
/// Owned and implemented by `vx-providers`.
#[async_trait]
pub trait SttProvider: Send + Sync {
    fn vendor(&self) -> ProviderVendor;
    fn default_model(&self) -> &str;
    async fn transcribe(&self, request: SttRequest) -> VxResult<Transcript>;
}

/// Pluggable LLM provider for smart creative folder naming, speaker mapping, and structured notes.
/// Owned and implemented by `vx-providers`.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn vendor(&self) -> ProviderVendor;
    fn default_model(&self) -> &str;
    async fn complete(&self, request: LlmRequest) -> VxResult<LlmResponse>;

    /// Generate smart folder name, speaker mappings, and structured meeting notes from a transcript and optional calendar context.
    async fn generate_meeting_notes(
        &self,
        transcript: &Transcript,
        calendar_event: Option<&CalendarEvent>,
        model_override: Option<&str>,
        // The person recording, as named in Settings; `None` names nobody.
        host_name: Option<&str>,
    ) -> VxResult<MeetingNotes>;
}

/// Live model catalog fetcher powering the "Refresh to Newest" button.
/// Queries each provider's live `/models` endpoint, classifies STT/TTS/LLM models,
/// and selects the newest recommended model automatically.
/// Owned and implemented by `vx-providers`.
#[async_trait]
pub trait ModelCatalogRefresher: Send + Sync {
    fn vendor(&self) -> ProviderVendor;
    async fn fetch_live_models(&self) -> VxResult<Vec<ModelCatalogEntry>>;
}

/// Native calendar + invite context provider (Google Calendar + Gmail, Microsoft Graph, Apple iCloud CalDAV, ICS feed).
/// Owned and implemented by `vx-cloud`.
#[async_trait]
pub trait CalendarProvider: Send + Sync {
    /// Fetch events in `[window_start, window_end]` for the given connected account.
    async fn list_events(
        &self,
        account: &ConnectedAccount,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
    ) -> VxResult<Vec<CalendarEvent>>;
}

/// Native Google Drive REST API v3 publisher (zero `rclone` / `gws` dependency).
/// Owned and implemented by `vx-cloud`.
#[async_trait]
pub trait DrivePublisher: Send + Sync {
    /// Create per-meeting smart folder, upload `01_Summary_and_Notes.md`, `02_Transcript.md`,
    /// `03_Transcript.json`, `04_Recording.<ext>`, and update root `INDEX.md`.
    async fn publish_meeting(
        &self,
        account: &ConnectedAccount,
        bundle: &PublishBundle,
    ) -> VxResult<PublishedMeetingLinks>;

    /// The meeting folder as this sign-in sees it; `None` when Drive does not show it (gone, or
    /// not created by this sign-in under the narrow `drive.file` permission).
    async fn meeting_folder_status(
        &self,
        _account: &ConnectedAccount,
        _folder_id: &str,
    ) -> VxResult<Option<DriveFolderStatus>> {
        Err(crate::VxError::NotImplemented {
            subsystem: "drive",
            feature: "folder status",
        })
    }

    /// Move the meeting folder to Drive's trash and drop its line from the root `INDEX.md`.
    async fn trash_meeting_folder(
        &self,
        _account: &ConnectedAccount,
        _folder_id: &str,
        _folder_url: &str,
    ) -> VxResult<()> {
        Err(crate::VxError::NotImplemented {
            subsystem: "drive",
            feature: "trash",
        })
    }
}

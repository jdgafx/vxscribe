use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Audio container / codec produced by in-process encoders (`vx-audio`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    /// Lossless pure-Rust FLAC (`flacenc`) — default compressed archival & STT upload format.
    Flac,
    /// Lossless pure-Rust 16-bit PCM WAV (`hound`).
    Wav,
    /// Compact Ogg/Opus (`ogg` container + runtime `libopus.so.0` when available).
    OggOpus,
    /// AAC in an MP4 container, as recorded by Android `MediaRecorder` (upload-only: sent to
    /// STT as-is, never produced by our encoders).
    M4a,
    /// Opus in WebM, as recorded by a browser's `MediaRecorder` (the phone web app; upload-only:
    /// sent to STT as-is, never produced by our encoders).
    #[serde(rename = "webm")]
    WebM,
}

impl AudioFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::OggOpus => "ogg",
            Self::M4a => "m4a",
            Self::WebM => "webm",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Flac => "audio/flac",
            Self::Wav => "audio/wav",
            Self::OggOpus => "audio/ogg",
            Self::M4a => "audio/mp4",
            Self::WebM => "audio/webm",
        }
    }
}

/// Recording channel topology captured passively without virtual sinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelLayout {
    /// Dual-channel stereo: Left = Microphone (local speaker), Right = Speaker Monitor (remote participants).
    StereoMicLeftMonitorRight,
    /// Automatic fallback when acoustic speakerphone bleed / mono capture is detected.
    MonoSpeakerphone,
    /// Single-channel uploaded file (e.g., Android Call Recorder / Voice Recorder / Import a file).
    MonoExternal,
}

/// Real-time audio level telemetry streamed over WebSocket to desktop & mobile UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioLevels {
    /// RMS level [0.0, 1.0] for Left (Mic) channel.
    pub left_mic_rms: f32,
    /// Peak level [0.0, 1.0] for Left (Mic) channel.
    pub left_mic_peak: f32,
    /// RMS level [0.0, 1.0] for Right (Speaker Monitor) channel.
    pub right_monitor_rms: f32,
    /// Peak level [0.0, 1.0] for Right (Speaker Monitor) channel.
    pub right_monitor_peak: f32,
    /// Active layout (switches cleanly if speakerphone bleed or single-source detected).
    pub layout: ChannelLayout,
    /// Current PulseAudio/PipeWire mic source name (read-only observation).
    pub mic_source: String,
    /// Current PulseAudio/PipeWire monitor source name (read-only observation).
    pub monitor_source: Option<String>,
    /// Elapsed recording duration in milliseconds.
    pub elapsed_ms: u64,
    pub timestamp: DateTime<Utc>,
    /// The mic carries speech but too quietly to transcribe well (raise the mic input level).
    #[serde(default)]
    pub mic_too_quiet: bool,
}

/// Parameters to start an in-process passive capture session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureConfig {
    pub session_id: Uuid,
    pub output_dir: PathBuf,
    pub sample_rate: u32,
    pub format: AudioFormat,
    /// Optional explicit PulseAudio source name; `None` resolves default source passively.
    pub mic_source_override: Option<String>,
    /// Optional explicit monitor source name; `None` resolves `<default_sink>.monitor` passively.
    pub monitor_source_override: Option<String>,
    /// Enable automatic speakerphone bleed / mono auto-detection.
    pub auto_detect_speakerphone: bool,
    /// Keep only the microphone ("Think out loud"): the file is mono, the speaker monitor is
    /// dropped at encode so music or a video playing is never transcribed.
    #[serde(default)]
    pub mic_only: bool,
}

/// Completed local audio capture artifact returned when recording stops.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureArtifact {
    pub session_id: Uuid,
    pub audio_path: PathBuf,
    pub format: AudioFormat,
    pub sample_rate: u32,
    pub channels: u16,
    pub layout: ChannelLayout,
    pub duration_ms: u64,
    pub byte_size: u64,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub device_switches: u32,
}

/// Platform-independent, botless meeting signal observed from OS audio streams + passive window titles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedMeeting {
    pub app_name: String,
    pub window_title: Option<String>,
    pub chrome_tab_title: Option<String>,
    pub active_mic_clients: Vec<String>,
    pub active_playback_clients: Vec<String>,
    pub confidence: f32,
    pub detected_at: DateTime<Utc>,
}

/// Pluggable AI provider vendors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderVendor {
    Deepgram,
    OpenRouter,
    OpenAi,
    Anthropic,
    Groq,
    AssemblyAi,
    Gemini,
    ElevenLabs,
    LocalWhisper,
    LocalCli,
}

impl ProviderVendor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deepgram => "deepgram",
            Self::OpenRouter => "openrouter",
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Groq => "groq",
            Self::AssemblyAi => "assemblyai",
            Self::Gemini => "gemini",
            Self::ElevenLabs => "elevenlabs",
            Self::LocalWhisper => "local_whisper",
            Self::LocalCli => "local_cli",
        }
    }
}

/// Functional modality of a model in the live catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapability {
    Stt,
    Tts,
    Llm,
    /// Listed by the provider but not sortable into speech, notes or voice (embeddings, image,
    /// video, moderation, realtime-only, ...). Kept so the picker hides nothing.
    Other,
}

impl ModelCapability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stt => "stt",
            Self::Tts => "tts",
            Self::Llm => "llm",
            Self::Other => "other",
        }
    }
}

/// Model metadata fetched live from a provider's `/models` API and cached in SQLite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCatalogEntry {
    pub vendor: ProviderVendor,
    pub model_id: String,
    pub display_name: String,
    pub capability: ModelCapability,
    pub context_length: Option<u64>,
    pub supports_diarization: bool,
    pub supports_multichannel: bool,
    pub is_recommended_newest: bool,
    pub released_at: Option<DateTime<Utc>>,
    pub fetched_at: DateTime<Utc>,
    pub raw_metadata_json: Option<String>,
}

/// Result of running "Refresh to Newest" across one or all configured providers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRefreshReport {
    pub vendor: ProviderVendor,
    pub models_discovered: usize,
    pub selected_stt: Option<String>,
    pub selected_tts: Option<String>,
    pub selected_llm: Option<String>,
    pub refreshed_at: DateTime<Utc>,
    pub error: Option<String>,
}

/// Request sent to an `SttProvider`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttRequest {
    pub audio_path: PathBuf,
    pub format: AudioFormat,
    pub layout: ChannelLayout,
    pub model_id: Option<String>,
    pub language: Option<String>,
    pub enable_diarization: bool,
    pub enable_multichannel: bool,
    pub keyterms: Vec<String>,
}

/// Single speaker-attributed utterance in a transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub index: usize,
    pub start_sec: f64,
    pub end_sec: f64,
    /// Channel index (`0` = Left/Mic/Local, `1` = Right/Monitor/Remote) when multichannel.
    pub channel: Option<u8>,
    /// Raw diarization label (e.g., `"Speaker 0"`, `"Local"`, `"Remote 1"`).
    pub speaker_id: String,
    /// Resolved human name mapped via calendar/LLM context if known.
    pub speaker_name: Option<String>,
    pub text: String,
    pub confidence: Option<f32>,
}

/// Structured transcript returned by any `SttProvider`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transcript {
    pub provider: ProviderVendor,
    pub model_id: String,
    pub language: Option<String>,
    pub duration_sec: f64,
    pub segments: Vec<TranscriptSegment>,
    pub full_text: String,
    pub created_at: DateTime<Utc>,
}

/// Chat message for `LlmProvider`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmMessage {
    pub role: String,
    pub content: String,
}

/// Request to an `LlmProvider`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmRequest {
    pub model_id: Option<String>,
    pub messages: Vec<LlmMessage>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub expect_json: bool,
}

/// Completion response from an `LlmProvider`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmResponse {
    pub provider: ProviderVendor,
    pub model_id: String,
    pub content: String,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
}

/// Smart creative folder name, speaker map, and structured meeting notes generated by LLM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingNotes {
    /// Human-friendly smart folder slug, e.g. `2026-11-24_14-00_Website-Launch-Review`.
    pub folder_name: String,
    pub title: String,
    pub executive_summary: String,
    pub key_decisions: Vec<String>,
    pub action_items: Vec<ActionItem>,
    pub speaker_map: Vec<SpeakerMapping>,
    pub markdown_body: String,
    pub model_id: String,
    pub provider: ProviderVendor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionItem {
    pub owner: String,
    pub task: String,
    pub due: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerMapping {
    pub raw_speaker_id: String,
    pub resolved_name: String,
    pub role_or_org: Option<String>,
}

/// Cloud account types supported natively with zero CLI wrappers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudAccountKind {
    GoogleWorkspace,
    GooglePersonal,
    Microsoft365,
    Zoom,
    AppleIcloudCaldav,
    GenericIcsFeed,
}

impl CloudAccountKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GoogleWorkspace => "google_workspace",
            Self::GooglePersonal => "google_personal",
            Self::Microsoft365 => "microsoft_365",
            Self::Zoom => "zoom",
            Self::AppleIcloudCaldav => "apple_icloud_caldav",
            Self::GenericIcsFeed => "generic_ics_feed",
        }
    }
}

/// Routing profile used to choose target Google Drive destination (Work vs Personal, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountProfile {
    /// Read as `work_pme` too: the name older builds saved in config, DB rows and job payloads.
    #[serde(alias = "work_pme")]
    Work,
    Personal,
    Custom,
}

impl AccountProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Personal => "personal",
            Self::Custom => "custom",
        }
    }
}

/// Connected cloud account metadata (OAuth tokens stored separately in chmod-600 secret store).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectedAccount {
    pub id: Uuid,
    pub label: String,
    pub email: String,
    pub kind: CloudAccountKind,
    pub profile: AccountProfile,
    pub drive_root_folder_id: Option<String>,
    pub drive_root_folder_name: Option<String>,
    pub calendar_enabled: bool,
    pub drive_enabled: bool,
    pub mail_invite_lookup_enabled: bool,
    pub connected_at: DateTime<Utc>,
}

/// Unified calendar event normalized across Google Calendar, Microsoft Graph, CalDAV, and ICS.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub external_id: String,
    pub account_id: Uuid,
    pub profile: AccountProfile,
    pub title: String,
    pub start_time: DateTime<Utc>,
    pub end_time: DateTime<Utc>,
    pub organizer_email: Option<String>,
    pub organizer_name: Option<String>,
    pub attendees: Vec<Attendee>,
    pub meeting_url: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attendee {
    pub email: String,
    pub display_name: Option<String>,
    pub response_status: Option<String>,
}

/// Bundle of artifacts published into a per-meeting Google Drive folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishBundle {
    pub meeting_id: Uuid,
    pub account_id: Uuid,
    pub folder_name: String,
    pub summary_md: String,
    pub transcript_md: String,
    pub transcript_json: String,
    pub recording_path: PathBuf,
    pub recording_format: AudioFormat,
}

/// What Drive says about a meeting's folder to this sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveFolderStatus {
    pub trashed: bool,
    pub can_trash: bool,
}

/// Result returned by `DrivePublisher::publish_meeting`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishedMeetingLinks {
    pub account_id: Uuid,
    pub folder_id: String,
    pub folder_url: String,
    pub summary_file_id: String,
    pub transcript_md_file_id: String,
    pub transcript_json_file_id: String,
    pub recording_file_id: String,
    pub index_file_id: Option<String>,
    pub published_at: DateTime<Utc>,
}

/// Lifecycle state of a meeting record in SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingStatus {
    Recording,
    Captured,
    Transcribing,
    Summarizing,
    Publishing,
    Completed,
    Failed,
    /// Transcribed, and no words were heard: nothing to act on, not a failure.
    NoSpeech,
}

impl MeetingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Captured => "captured",
            Self::Transcribing => "transcribing",
            Self::Summarizing => "summarizing",
            Self::Publishing => "publishing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::NoSpeech => "no_speech",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "recording" => Self::Recording,
            "captured" => Self::Captured,
            "transcribing" => Self::Transcribing,
            "summarizing" => Self::Summarizing,
            "publishing" => Self::Publishing,
            "completed" => Self::Completed,
            "no_speech" => Self::NoSpeech,
            _ => Self::Failed,
        }
    }
}

/// Persistent meeting record stored in SQLite (`meetings` table).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingRecord {
    pub id: Uuid,
    pub title: String,
    pub folder_name: Option<String>,
    pub status: MeetingStatus,
    pub source: String,
    pub profile: AccountProfile,
    pub target_account_id: Option<Uuid>,
    pub audio_path: Option<PathBuf>,
    pub audio_format: Option<AudioFormat>,
    pub duration_ms: Option<u64>,
    pub calendar_event_id: Option<String>,
    pub drive_folder_id: Option<String>,
    pub drive_folder_url: Option<String>,
    pub summary_md: Option<String>,
    pub transcript_json: Option<String>,
    pub error_message: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

/// Crash-safe background pipeline job persisted in SQLite (`jobs` table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Transcribe,
    Summarize,
    PublishDrive,
    RefreshModels,
    SyncCalendars,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transcribe => "transcribe",
            Self::Summarize => "summarize",
            Self::PublishDrive => "publish_drive",
            Self::RefreshModels => "refresh_models",
            Self::SyncCalendars => "sync_calendars",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    /// Parked until a key or account is saved (or the app starts); never claimed meanwhile.
    Waiting,
    Running,
    Succeeded,
    Failed,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineJob {
    pub id: Uuid,
    pub meeting_id: Option<Uuid>,
    pub kind: JobKind,
    pub status: JobStatus,
    pub attempts: u32,
    pub max_attempts: u32,
    pub payload_json: String,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Paired companion device (e.g., Android APK or mobile PWA) using a permanent 256-bit token hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedDevice {
    pub id: Uuid,
    pub device_name: String,
    pub platform: String,
    /// Hex-encoded SHA-256 hash of the 256-bit bearer token (plaintext token is shown ONCE at QR pairing).
    pub token_sha256: String,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

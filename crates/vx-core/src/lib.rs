//! Shared domain types, fail-closed error definitions, XDG configuration & chmod-600
//! secret store, embedded SQLite database + crash-safe job queue, `Ctrl+G` Deepgram key
//! auto-discovery, and async trait contracts for Universal VXScribe.

pub mod config;
pub mod db;
pub mod error;
pub mod traits;
pub mod types;

pub use config::{AppConfig, SecretKeySource, SecretStore, XdgPaths, discover_deepgram_api_key};
pub use db::Database;
pub use error::{VxError, VxResult};
pub use traits::{
    AudioCapturer, CalendarProvider, DrivePublisher, LlmProvider, MeetingDetector,
    ModelCatalogRefresher, SttProvider, TtsProvider,
};
pub use types::*;

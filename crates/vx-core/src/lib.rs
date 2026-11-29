//! Shared domain types, fail-closed error definitions, XDG configuration & chmod-600
//! secret store, embedded SQLite database + crash-safe job queue, `Ctrl+G` Deepgram key
//! auto-discovery, and async trait contracts for Universal VXScribe.

pub mod bleed;
pub mod gaps;
pub mod config;
pub mod db;
pub mod error;
pub mod traits;
pub mod types;

pub use bleed::dedupe_mic_bleed;
pub use gaps::fill_from_live;
pub use config::{
    AppConfig, SecretKeySource, SecretStore, XdgPaths, discover_api_key, discover_deepgram_api_key,
    provider_key_name,
};
pub use db::Database;
pub use error::{VxError, VxResult};
pub use traits::{
    AudioCapturer, CalendarProvider, DrivePublisher, LlmProvider, MeetingDetector,
    ModelCatalogRefresher, SttProvider,
};
pub use types::*;

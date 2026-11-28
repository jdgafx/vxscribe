//! Pluggable STT and LLM providers, live "Refresh to Newest" model catalog
//! refreshers, and smart creative meeting naming + structured notes generation.
//!
//! Default stack:
//! - STT: Deepgram (`nova-3` default, auto-discovering an existing `DEEPGRAM_API_KEY`).
//! - LLM: OpenRouter (with OpenAI, Anthropic, Gemini, and optional local CLI hook).

pub mod catalog;
pub mod keycheck;
mod common;
pub mod live;
pub mod llm;
pub mod notes;
pub mod stt;
pub mod transcript_doc;

pub use catalog::ProviderCatalogManager;
pub use common::NETWORK_REQUEST_FAILED;
pub use llm::LlmRouter;
pub use notes::MeetingNotesGenerator;
pub use stt::SttRouter;

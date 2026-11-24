//! Pluggable STT, TTS, and LLM providers, live "Refresh to Newest" model catalog
//! refreshers, and smart creative meeting naming + structured notes generation.
//!
//! Default stack:
//! - STT: Deepgram (`nova-3` default, auto-discovering Chris's `DEEPGRAM_API_KEY`).
//! - TTS: Deepgram Aura (with OpenAI, ElevenLabs, Gemini, OpenRouter pluggable adapters).
//! - LLM: OpenRouter (with OpenAI, Anthropic, Gemini, and optional local CLI hook).

pub mod catalog;
mod common;
pub mod llm;
pub mod notes;
pub mod stt;
pub mod tts;

pub use catalog::ProviderCatalogManager;
pub use llm::LlmRouter;
pub use notes::MeetingNotesGenerator;
pub use stt::SttRouter;
pub use tts::TtsRouter;

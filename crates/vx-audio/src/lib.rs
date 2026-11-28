//! Native in-process passive audio capture (`L=Mic`, `R=Speaker Monitor`),
//! pure-Rust WAV/FLAC & Ogg-Opus encoding, and botless OS meeting detection.
//!
//! Architectural invariants:
//! - Zero external process spawning (`parec`, `pactl`, `ffmpeg` are NEVER required).
//! - Zero `-dev` headers required at build time (`libpulse-simple.so.0` and `libpulse.so.0`
//!   are dynamically loaded at runtime via `libloading`).
//! - Strictly read-only passive `PA_STREAM_RECORD` capture: NEVER creates virtual sinks,
//!   NEVER loads PulseAudio/PipeWire modules, NEVER modifies card profiles or defaults
//!   (100% compatible with `audio-guard.service`).

pub mod capture;
pub mod detector;
pub mod encoder;
pub mod pulse_ffi;

pub use capture::NativeAudioCapturer;
pub use detector::BotlessMeetingDetector;
pub use encoder::{
    AudioEncoder, create_audio_encoder, encode_interleaved_i16, mp4_is_cut_off,
    verify_encoded_channels, verify_encoded_file,
};
pub use pulse_ffi::{PulseAudioClient, PulseRuntimeProbe, PulseSink, PulseSnapshot, PulseSource};

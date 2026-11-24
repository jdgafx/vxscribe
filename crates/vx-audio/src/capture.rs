use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;
use vx_core::{AudioCapturer, AudioLevels, CaptureArtifact, CaptureConfig, VxError, VxResult};

/// Passive dual-channel (`L=Mic`, `R=Speaker Monitor`) native in-process audio capturer.
///
/// Worker 1 owns full implementation of:
/// - Resolving default source & `<default_sink>.monitor` via `libpulse.so.0` introspection (read-only).
/// - Synchronized dual-stream `PA_STREAM_RECORD` capture with zero virtual sinks (`audio-guard` safe).
/// - Speakerphone bleed correlation / mono auto-detection.
/// - Mid-call device switch resilience via PulseAudio server/sink/source change events.
/// - Live RMS/peak telemetry broadcast on `levels_tx`.
pub struct NativeAudioCapturer {
    active_session: Arc<Mutex<Option<Uuid>>>,
    levels_tx: broadcast::Sender<AudioLevels>,
}

impl NativeAudioCapturer {
    pub fn new() -> Self {
        let (levels_tx, _) = broadcast::channel(128);
        Self {
            active_session: Arc::new(Mutex::new(None)),
            levels_tx,
        }
    }
}

impl Default for NativeAudioCapturer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AudioCapturer for NativeAudioCapturer {
    async fn start(&self, _config: CaptureConfig) -> VxResult<()> {
        Err(VxError::NotImplemented {
            subsystem: "vx-audio",
            feature: "NativeAudioCapturer::start (Worker 1)",
        })
    }

    async fn stop(&self, _session_id: Uuid) -> VxResult<CaptureArtifact> {
        Err(VxError::NotImplemented {
            subsystem: "vx-audio",
            feature: "NativeAudioCapturer::stop (Worker 1)",
        })
    }

    async fn active_session(&self) -> Option<Uuid> {
        *self.active_session.lock().await
    }

    fn subscribe_levels(&self) -> broadcast::Receiver<AudioLevels> {
        self.levels_tx.subscribe()
    }
}

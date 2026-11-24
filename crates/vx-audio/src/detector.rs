use async_trait::async_trait;
use vx_core::{DetectedMeeting, MeetingDetector, VxError, VxResult};

/// Platform-independent, botless OS meeting detector.
///
/// Worker 1 owns implementation:
/// - Read-only PulseAudio/PipeWire stream introspection (`source_outputs` & `sink_inputs`).
/// - Passive desktop window / Chrome tab title observation (KWin / Wayland / X11) without joining any call.
/// - Confidence scoring across Chrome (Meet/Zoom/Teams/Webex), Zoom, Teams, Discord, Slack, and Bluetooth phone calls.
pub struct BotlessMeetingDetector;

impl BotlessMeetingDetector {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BotlessMeetingDetector {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MeetingDetector for BotlessMeetingDetector {
    async fn poll_once(&self) -> VxResult<Option<DetectedMeeting>> {
        Err(VxError::NotImplemented {
            subsystem: "vx-audio",
            feature: "BotlessMeetingDetector::poll_once (Worker 1)",
        })
    }
}

//! Test doubles: a capturer that never touches the real microphone.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;
use vx_core::{
    AppConfig, AudioCapturer, AudioLevels, CaptureArtifact, CaptureConfig, ChannelLayout, Database,
    SecretStore, VxError, VxResult, XdgPaths,
};

use crate::server::AppState;

#[derive(Default)]
pub struct FakeCapturer {
    active: Mutex<Option<CaptureConfig>>,
}

#[async_trait]
impl AudioCapturer for FakeCapturer {
    async fn start(&self, config: CaptureConfig) -> VxResult<()> {
        *self.active.lock().await = Some(config);
        Ok(())
    }

    async fn stop(&self, session_id: Uuid) -> VxResult<CaptureArtifact> {
        let config = self
            .active
            .lock()
            .await
            .take()
            .filter(|c| c.session_id == session_id)
            .ok_or_else(|| VxError::InvalidInput("not recording".into()))?;
        std::fs::create_dir_all(&config.output_dir)?;
        let audio_path = config
            .output_dir
            .join(format!("{session_id}.{}", config.format.extension()));
        // One second of a generated 440 Hz tone (mic left, monitor right); never a real device.
        let tone: Vec<i16> = (0..16_000)
            .flat_map(|i| {
                let v =
                    ((i as f32 * 440.0 * std::f32::consts::TAU / 16_000.0).sin() * 8000.0) as i16;
                [v, v / 2]
            })
            .collect();
        // Microphone only ("Think out loud"): the left channel alone, as the real capturer does.
        let (channels, layout, tone) = if config.mic_only {
            let mono = tone.chunks(2).map(|f| f[0]).collect::<Vec<_>>();
            (1, ChannelLayout::MonoSpeakerphone, mono)
        } else {
            (2, ChannelLayout::StereoMicLeftMonitorRight, tone)
        };
        let byte_size =
            vx_audio::encode_interleaved_i16(&audio_path, config.format, 16_000, channels, &tone)?;
        let now = Utc::now();
        Ok(CaptureArtifact {
            session_id,
            audio_path,
            format: config.format,
            sample_rate: config.sample_rate,
            channels,
            layout,
            duration_ms: 1000,
            byte_size,
            started_at: now,
            ended_at: now,
            device_switches: 0,
        })
    }

    async fn active_session(&self) -> Option<Uuid> {
        self.active.lock().await.as_ref().map(|c| c.session_id)
    }

    fn subscribe_levels(&self) -> broadcast::Receiver<AudioLevels> {
        broadcast::channel(1).1
    }
}

/// The owner token every test state uses (see `server::tests::LOCAL`).
pub const OWNER_TOKEN: &str = "test-owner-token-0123456789abcdefghijklmnopqrstuvwxyz";

/// The test build's sign-in apps: Google built in, Microsoft not (as in a build made before the
/// Microsoft app is registered).
pub const TEST_BUILTIN: crate::accounts::BuiltinClients = crate::accounts::BuiltinClients {
    google_client_id: Some("builtin-id.apps.googleusercontent.com"),
    google_client_secret: Some("builtin-secret"),
    microsoft_client_id: None,
};

pub fn test_state() -> (Arc<AppState>, PathBuf) {
    let root = std::env::temp_dir().join(format!("vx-app-test-{}", Uuid::new_v4()));
    let paths = XdgPaths {
        config_dir: root.join("config"),
        data_dir: root.join("data"),
        state_dir: root.join("state"),
        recordings_dir: root.join("data/recordings"),
        config_file: root.join("config/config.json"),
        secrets_file: root.join("config/secrets.json"),
        db_file: root.join("data/vxscribe.db"),
    };
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(paths.config_dir.join("owner_token"), OWNER_TOKEN).unwrap();
    let mut state = AppState::new(
        paths,
        AppConfig::default(),
        SecretStore::default(),
        Database::open_in_memory().unwrap(),
        Arc::new(FakeCapturer::default()),
    );
    state.oauth_builtin = TEST_BUILTIN;
    (Arc::new(state), root)
}

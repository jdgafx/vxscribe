//! Meeting auto-detection (opt-in, off by default): when turned on, a meeting that starts is
//! recorded without a press and stops when it ends. Polling only reads the audio server's stream list (`MeetingDetector`); it never opens a
//! capture stream. Only a detected meeting starts capture.

use std::sync::Arc;
use std::time::{Duration, Instant};

use uuid::Uuid;
use vx_core::{DetectedMeeting, MeetingDetector};

use crate::recording;
use crate::server::AppState;

pub const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Start only on strong evidence: a live microphone and playback, or a meeting tab.
pub const START_CONFIDENCE: f32 = 0.8;
/// Immediate start threshold (confirmed meeting tab + active mic/playback, or >= 0.95).
pub const IMMEDIATE_CONFIDENCE: f32 = 0.95;
/// Consecutive polls needed for moderate confidence (0.80..0.95) so transient blips do not trigger.
pub const START_CONFIRM_POLLS: u32 = 2;
/// Polls in a row without a meeting before an auto-started recording stops (muting a call
/// corks its microphone for a while).
pub const END_AFTER_MISSES: u32 = 3;
/// Cooldown after an auto-stop so ending a call never immediately flaps into a second recording.
pub const COOLDOWN_AFTER_STOP: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct AutoDetect {
    /// The recording this loop started (it never stops one it did not start).
    session: Option<Uuid>,
    /// Title of the auto-started recording (used in auto-stop notification).
    session_title: Option<String>,
    misses: u32,
    confirm_hits: u32,
    /// A recording was stopped by hand during this meeting: wait until it ends.
    suppressed: bool,
    last_active: Option<Uuid>,
    cooldown_until: Option<Instant>,
}

fn active_browser_hint(state: &AppState) -> Option<DetectedMeeting> {
    let hint = state
        .browser_meeting_hint
        .lock()
        .ok()
        .and_then(|g| g.clone())?;
    if hint.updated_at.elapsed() > Duration::from_secs(45) {
        return None;
    }
    Some(DetectedMeeting {
        app_name: hint.app_name,
        window_title: Some(hint.tab_title.clone()),
        chrome_tab_title: Some(hint.tab_title),
        active_mic_clients: Vec::new(),
        active_playback_clients: Vec::new(),
        confidence: if hint.audible { 0.92 } else { 0.82 },
        detected_at: chrono::Utc::now(),
    })
}

impl AutoDetect {
    pub async fn tick(&mut self, state: &Arc<AppState>, detector: &dyn MeetingDetector) {
        let active = state.capturer.active_session().await;
        // A recording that ended without us (Stop pressed, tray, failure): leave this meeting be.
        if self.last_active.is_some() && active.is_none() {
            self.suppressed = true;
            self.session = None;
            self.session_title = None;
            self.confirm_hits = 0;
        }
        self.last_active = active;
        // Off: nothing is inspected; a recording it started is the user's to stop now.
        if !state.config.read().is_ok_and(|c| c.auto_detect_meetings) {
            self.session = None;
            self.session_title = None;
            self.confirm_hits = 0;
            return;
        }
        let detector_seen = match detector.poll_once().await {
            Ok(seen) => seen,
            Err(err) => {
                tracing::debug!(error = %err, "meeting detection unavailable this poll");
                None
            }
        };
        let hint_seen = active_browser_hint(state);
        // Combine audio-server detection with browser extension meeting-tab hints when available.
        let seen = match (detector_seen, hint_seen) {
            (Some(mut audio), Some(hint)) => {
                if audio.chrome_tab_title.is_none() {
                    audio.chrome_tab_title = hint.chrome_tab_title;
                    audio.window_title = audio.window_title.or(hint.window_title);
                }
                if audio.app_name.eq_ignore_ascii_case("Google Chrome")
                    || audio.app_name.eq_ignore_ascii_case("Chromium")
                {
                    audio.app_name = hint.app_name;
                }
                audio.confidence = audio.confidence.max(0.96);
                Some(audio)
            }
            (Some(audio), None) => Some(audio),
            (None, Some(hint)) => Some(hint),
            (None, None) => None,
        };
        let extension_recording = !state.live.recording_elsewhere().is_empty();
        match (self.session, seen) {
            (Some(_), Some(_)) => self.misses = 0,
            (Some(id), None) => {
                self.misses += 1;
                if self.misses >= END_AFTER_MISSES {
                    self.session = None;
                    let stopped_title = self.session_title.take().unwrap_or_else(|| "Meeting".into());
                    self.misses = 0;
                    self.cooldown_until = Some(Instant::now() + COOLDOWN_AFTER_STOP);
                    match recording::stop_recording(state).await {
                        Ok(m) => {
                            tracing::info!(%id, "meeting ended; recording stopped");
                            let meetings_dir = state.paths.data_dir.join("meetings");
                            crate::notify::notify_auto_stopped(&m.title, &meetings_dir);
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, %id, title = %stopped_title, "could not stop the auto-started recording")
                        }
                    }
                    self.last_active = state.capturer.active_session().await;
                }
            }
            (None, None) => {
                self.suppressed = false;
                self.confirm_hits = 0;
            }
            (None, Some(m)) => {
                if self.suppressed
                    || active.is_some()
                    || extension_recording
                    || m.confidence < START_CONFIDENCE
                    || self.cooldown_until.is_some_and(|until| Instant::now() < until)
                {
                    self.confirm_hits = 0;
                    return;
                }
                self.confirm_hits += 1;
                if m.confidence < IMMEDIATE_CONFIDENCE && self.confirm_hits < START_CONFIRM_POLLS {
                    return;
                }
                self.confirm_hits = 0;
                let tab_detail = m
                    .chrome_tab_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let title = match tab_detail {
                    Some(tab) => format!(
                        "{} ({}) {}",
                        tab.chars().take(80).collect::<String>(),
                        m.app_name,
                        chrono::Utc::now().format("%Y-%m-%d %H:%M UTC")
                    ),
                    None => format!(
                        "{} meeting {}",
                        m.app_name,
                        chrono::Utc::now().format("%Y-%m-%d %H:%M UTC")
                    ),
                };
                match recording::start_recording_autodetect(state, Some(title.clone()), &m.app_name).await {
                    Ok(id) => {
                        tracing::info!(%id, app = %m.app_name, confidence = m.confidence, "meeting detected; recording");
                        self.session = Some(id);
                        self.session_title = Some(title);
                        self.misses = 0;
                        self.last_active = Some(id);
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "meeting detected but recording could not start")
                    }
                }
            }
        }
    }
}

/// Runs for the life of the daemon; the setting is read on every poll.
pub fn spawn(state: Arc<AppState>, detector: Arc<dyn MeetingDetector>) {
    tokio::spawn(async move {
        let mut auto = AutoDetect::default();
        loop {
            auto.tick(&state, detector.as_ref()).await;
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use chrono::Utc;
    use vx_core::{DetectedMeeting, JobKind, MeetingStatus, VxResult};

    use super::*;
    use crate::test_support::test_state;

    /// A scripted meeting source: each poll returns the next confidence (`None` = no meeting).
    #[derive(Default)]
    struct Script {
        polls: Mutex<VecDeque<Option<f32>>>,
        count: AtomicUsize,
    }

    impl Script {
        fn push(&self, seen: &[Option<f32>]) {
            self.polls.lock().unwrap().extend(seen);
        }
    }

    #[async_trait]
    impl MeetingDetector for Script {
        async fn poll_once(&self) -> VxResult<Option<DetectedMeeting>> {
            self.count.fetch_add(1, Ordering::SeqCst);
            let next = self.polls.lock().unwrap().pop_front().flatten();
            Ok(next.map(|confidence| DetectedMeeting {
                app_name: "Zoom".into(),
                window_title: None,
                chrome_tab_title: None,
                active_mic_clients: vec!["zoom".into()],
                active_playback_clients: vec!["zoom".into()],
                confidence,
                detected_at: Utc::now(),
            }))
        }
    }

    async fn run(auto: &mut AutoDetect, state: &Arc<AppState>, script: &Script, ticks: usize) {
        for _ in 0..ticks {
            auto.tick(state, script).await;
        }
    }

    #[tokio::test]
    async fn a_detected_meeting_is_recorded_and_stops_when_it_ends() {
        let (state, root) = test_state();
        state.config.write().unwrap().auto_detect_meetings = true;
        let script = Script::default();
        let mut auto = AutoDetect::default();

        // No meeting: polls only, capture never opens.
        script.push(&[None, None]);
        run(&mut auto, &state, &script, 2).await;
        assert!(state.capturer.active_session().await.is_none());
        assert!(state.db.list_meetings(10).unwrap().is_empty());

        // A call starts: recorded without a press.
        script.push(&[Some(0.98)]);
        run(&mut auto, &state, &script, 1).await;
        let id = state.capturer.active_session().await.expect("recording");
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert!(m.title.starts_with("Zoom meeting"), "{}", m.title);

        // Muted for a while (weak evidence), then gone for fewer polls than the end needs.
        script.push(&[Some(0.58), None, None, Some(0.82)]);
        run(&mut auto, &state, &script, 4).await;
        assert_eq!(state.capturer.active_session().await, Some(id));

        // The call ends: the recording stops by itself and is queued for transcription.
        script.push(&[None, None, None]);
        run(&mut auto, &state, &script, 3).await;
        assert!(state.capturer.active_session().await.is_none());
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.status, MeetingStatus::Captured);
        let (channels, _) = vx_audio::verify_encoded_channels(
            &m.audio_path.unwrap(),
            m.audio_format.unwrap(),
            None,
            None,
        )
        .expect("the generated tone was saved as a playable file");
        assert_eq!(channels, 2);
        let job = state
            .db
            .claim_next_job()
            .unwrap()
            .expect("transcription queued");
        assert_eq!(job.kind, JobKind::Transcribe);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn the_setting_off_means_no_polling_and_no_recording() {
        // Off out of the box: the microphone opens only when Record is pressed.
        assert!(!vx_core::AppConfig::default().auto_detect_meetings);
        let (state, root) = test_state();
        assert!(!state.config.read().unwrap().auto_detect_meetings);
        let script = Script::default();
        script.push(&[Some(0.98), Some(0.98)]);
        let mut auto = AutoDetect::default();
        run(&mut auto, &state, &script, 2).await;
        assert!(state.capturer.active_session().await.is_none());
        assert_eq!(script.count.load(Ordering::SeqCst), 0, "not even inspected");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_manual_stop_is_respected_until_the_meeting_ends() {
        let (state, root) = test_state();
        state.config.write().unwrap().auto_detect_meetings = true;
        let script = Script::default();
        let mut auto = AutoDetect::default();
        script.push(&[Some(0.98)]);
        run(&mut auto, &state, &script, 1).await;
        assert!(state.capturer.active_session().await.is_some());
        recording::stop_recording(&state).await.unwrap();

        script.push(&[Some(0.98), Some(0.98)]);
        run(&mut auto, &state, &script, 2).await;
        assert!(
            state.capturer.active_session().await.is_none(),
            "no restart"
        );

        // A manual recording during a meeting is never stopped by detection.
        let manual = recording::start_recording(&state).await.unwrap();
        script.push(&[None, None, None, None]);
        run(&mut auto, &state, &script, 4).await;
        assert_eq!(state.capturer.active_session().await, Some(manual));
        recording::stop_recording(&state).await.unwrap();

        // The next meeting is recorded again.
        script.push(&[None, Some(0.98)]);
        run(&mut auto, &state, &script, 2).await;
        assert!(state.capturer.active_session().await.is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn browser_meeting_hint_auto_records_and_queues_free_local_whisper() {
        let (state, root) = test_state();
        state.config.write().unwrap().auto_detect_meetings = true;
        *state.browser_meeting_hint.lock().unwrap() = Some(crate::server::BrowserMeetingHint {
            app_name: "NHEP".into(),
            tab_title: "NHEP Weekly Call".into(),
            audible: true,
            updated_at: Instant::now(),
        });
        let script = Script::default();
        // Moderate confidence (0.92) confirms on 2 polls, avoiding 1-poll false triggers.
        script.push(&[None, None, None, None, None]);
        let mut auto = AutoDetect::default();
        run(&mut auto, &state, &script, 1).await;
        assert!(state.capturer.active_session().await.is_none(), "waits for 2-poll debounce");
        run(&mut auto, &state, &script, 1).await;
        let id = state.capturer.active_session().await.expect("auto-started via browser hint");
        let m = state.db.get_meeting(id).unwrap().unwrap();
        assert!(m.title.contains("NHEP Weekly Call"), "{}", m.title);

        // Tab closes -> hint clears -> auto-stops after END_AFTER_MISSES and respects cooldown.
        *state.browser_meeting_hint.lock().unwrap() = None;
        run(&mut auto, &state, &script, 3).await;
        assert!(state.capturer.active_session().await.is_none());
        let job = state.db.claim_next_job().unwrap().expect("transcribe job queued");
        assert_eq!(job.kind, JobKind::Transcribe);
        if vx_providers::local_whisper::available() {
            assert!(job.payload_json.contains("local_whisper"), "{}", job.payload_json);
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
